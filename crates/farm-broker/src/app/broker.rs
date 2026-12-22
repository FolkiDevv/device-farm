//! The broker: lease operations and the loop that keeps leases honest.
//!
//! Every operation reads Nomad (the only source of truth) and acts on it.
//! A background loop reconciles all leases every few seconds: it ends
//! leases whose term, wait or boot time ran out, ends leases lost with
//! their node, checks whether booting devices are ready, applies node
//! schedules and overrides, and keeps a snapshot for listings and status.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::time::{Duration, Instant};

use jiff::Timestamp;
use serde::Serialize;
use tokio::sync::{Notify, watch};

use crate::app::config::Config;
use crate::app::duration::{add, parse_duration};
use crate::app::lease::{
    self, Action, LeaseFacts, LeaseRecord, LeaseState, LeaseView, RECORD_PREFIX, Reason,
};
use crate::app::nodes::{
    self, Hours, NodeFix, NodeView, Override, Resume, Rules, node_fix, override_path,
};
use crate::app::nomad::{
    AllocStub, JobStub, NodeStub, Nomad, NomadConfig, NomadError, PlacementFailure, VariableStub,
};
use crate::app::schedule::{OpenTimes, Schedule, is_node_name};
use crate::app::template::{
    self, META_DURATION, META_HOLDER, META_MAX_TOTAL, META_WAIT_UNTIL, ReadyCheck, Template,
};

/// Longest a single `get_lease` call may wait.
pub(super) const MAX_WAIT: Duration = Duration::from_secs(60);

/// Shortest wait for a node an agent may ask for: Nomad needs a moment to
/// place even when there is room.
const MIN_QUEUE_WAIT: Duration = Duration::from_secs(60);

/// How long one readiness check may take.
const CHECK_TIMEOUT: Duration = Duration::from_secs(20);

/// Longest holder label kept.
const MAX_HOLDER_LEN: usize = 80;

/// Errors from broker operations, written for the caller.
#[derive(Debug, thiserror::Error)]
pub(super) enum BrokerError {
    /// The caller asked for something invalid; the message says what.
    #[error("{0}")]
    Invalid(String),
    /// The lease or node does not exist.
    #[error("{0}")]
    NotFound(String),
    #[error("the broker cannot reach Nomad right now: {0}")]
    Nomad(#[from] NomadError),
}

/// What an agent asks for.
#[derive(Clone, Debug, Default)]
pub(super) struct LeaseRequest {
    pub(crate) device: String,
    pub(crate) arch: Option<String>,
    pub(crate) gpu: Option<bool>,
    pub(crate) duration: Option<Duration>,
    pub(crate) max_wait: Option<Duration>,
    pub(crate) holder: Option<String>,
}

/// A device type agents can lease.
#[derive(Clone, Debug, Serialize)]
pub(super) struct DeviceType {
    pub(crate) device: String,
    pub(crate) template: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) arch: Option<String>,
    /// Only a lease that names `arch` gets this variant.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub(crate) arch_required: bool,
    pub(crate) gpu: bool,
    pub(crate) description: String,
    pub(crate) memory_mb: u64,
}

/// Lease counts by state.
#[derive(Clone, Debug, Default, Serialize)]
pub(super) struct LeaseCounts {
    pub(crate) queued: usize,
    pub(crate) starting: usize,
    pub(crate) ready: usize,
}

/// The farm at a glance.
#[derive(Clone, Debug, Serialize)]
pub(super) struct FarmStatus {
    /// When the broker last read Nomad successfully.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) updated_at: Option<Timestamp>,
    pub(crate) nomad_reachable: bool,
    pub(crate) nodes: Vec<NodeView>,
    pub(crate) device_types: Vec<DeviceType>,
    pub(crate) leases: LeaseCounts,
    /// Mismatches between the schedule file and Nomad's nodes.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) warnings: Vec<String>,
}

/// How the owner closes a node.
#[derive(Clone, Debug, Default)]
pub(super) struct CloseRequest {
    /// When the node reopens by itself; `None` keeps it closed until opened.
    pub(crate) until: Option<Timestamp>,
    pub(crate) reason: String,
    /// How long running leases may continue; `None` uses the configured
    /// grace. Leases are never cut short by less than zero.
    pub(crate) grace: Option<Duration>,
    /// Leave running leases alone (only stop new ones).
    pub(crate) keep_leases: bool,
}

#[derive(Debug, Default)]
struct Snapshot {
    leases: Vec<LeaseView>,
    nodes: Vec<NodeView>,
    updated_at: Option<Timestamp>,
    reachable: bool,
}

/// Settings the broker uses after startup.
#[derive(Clone, Debug)]
pub(super) struct Settings {
    pub(crate) lease_default: Duration,
    pub(crate) lease_max: Duration,
    pub(crate) lease_max_total: Duration,
    pub(crate) queue_wait_default: Duration,
    pub(crate) queue_wait_max: Duration,
    pub(crate) close_grace: Duration,
    pub(crate) reconcile_interval: Duration,
}

#[derive(Debug)]
struct Inner {
    nomad: Nomad,
    settings: Settings,
    templates: Vec<Template>,
    /// Node hours; `None` keeps every node open.
    schedule: Option<Schedule>,
    /// When this broker started serving: deadlines that passed before it
    /// count from here (see [`Rules::started_at`]).
    started_at: Timestamp,
    /// Schedule warnings already logged, so each is logged once.
    logged_warnings: Mutex<Vec<String>>,
    snapshot: RwLock<Snapshot>,
    /// Bumped after every reconcile pass; waiters watch it.
    changed: watch::Sender<u64>,
    /// Asks the loop for an early pass.
    wake: Notify,
    /// Leases with a readiness check in flight.
    checking: Mutex<HashSet<String>>,
    /// When the loop last finished a pass, successful or not.
    last_pass: Mutex<Option<Instant>>,
    /// Held by each reconcile pass and by owner changes to node overrides,
    /// so a pass never acts on overrides that changed under it.
    pass_lock: tokio::sync::Mutex<()>,
}

/// The device farm broker. Cheap to clone.
#[derive(Clone, Debug)]
pub(super) struct Broker {
    inner: Arc<Inner>,
}

/// What a broker needs to start: Nomad access and its templates, read from
/// disk.
#[derive(Debug)]
pub(super) struct Setup {
    pub(crate) nomad: Nomad,
    pub(crate) templates: Vec<template::Source>,
    pub(crate) schedule: Option<Schedule>,
    pub(crate) settings: Settings,
}

impl Setup {
    /// Reads the templates and their values.
    ///
    /// # Errors
    ///
    /// [`StartError::Template`] when a template or values file cannot be read,
    /// or the Nomad client cannot be built.
    pub(crate) fn from_config(config: &Config) -> Result<Self, StartError> {
        let templates =
            template::read_sources(&config.templates_dir, config.template_vars_dir.as_deref())
                .map_err(|error| StartError::Template(error.to_string()))?;
        let nomad = Nomad::new(NomadConfig {
            address: config.nomad_addr.clone(),
            token: config.nomad_token.clone(),
            namespace: config.nomad_namespace.clone(),
        })
        .map_err(|error| {
            StartError::Template(format!("cannot set up the Nomad client: {error}"))
        })?;
        Ok(Self {
            nomad,
            templates,
            schedule: config.schedule().cloned(),
            settings: Settings {
                lease_default: config.lease_default,
                lease_max: config.lease_max,
                lease_max_total: config.lease_max_total,
                queue_wait_default: config.queue_wait_default,
                queue_wait_max: config.queue_wait_max,
                close_grace: config.close_grace,
                reconcile_interval: config.reconcile_interval,
            },
        })
    }
}

/// Why the broker could not start or stopped.
#[derive(Clone, Debug, thiserror::Error)]
pub enum StartError {
    /// A template or its values are invalid: fix the file, retrying will
    /// not help.
    #[error("{0}")]
    Template(String),
    /// Nomad could not be reached. The broker retries by itself, so this
    /// only shows in its log.
    #[error("{0}")]
    Nomad(String),
    /// The listen address cannot be bound: fix the configuration.
    #[error("{0}")]
    Listen(String),
    /// The HTTP server failed while serving.
    #[error("the HTTP server failed: {0}")]
    Serve(String),
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A holder label as stored: without control characters, trimmed, at most
/// [`MAX_HOLDER_LEN`] characters. `None` when nothing is left.
pub(super) fn holder_label(raw: &str) -> Option<String> {
    let printable: String = raw.chars().filter(|c| !c.is_control()).collect();
    let label: String = printable.trim().chars().take(MAX_HOLDER_LEN).collect();
    let label = label.trim_end();
    (!label.is_empty()).then(|| label.to_owned())
}

fn lease_record_path(lease_id: &str) -> String {
    format!("{RECORD_PREFIX}{lease_id}")
}

impl Broker {
    /// Connects to Nomad, registers the templates and returns a broker whose
    /// reconcile loop is not started yet (see [`Broker::run`]). A
    /// [`StartError::Nomad`] is worth retrying; other errors are final.
    pub(crate) async fn start(setup: &Setup) -> Result<Self, StartError> {
        let nomad = setup.nomad.clone();
        let templates = template::register(&nomad, &setup.templates)
            .await
            .map_err(|error| match error {
                template::TemplateError::Nomad { file, source } if source.is_retryable() => {
                    StartError::Nomad(format!("template {file}: {source}"))
                }
                other => StartError::Template(other.to_string()),
            })?;
        let (changed, _) = watch::channel(0);
        let broker = Self {
            inner: Arc::new(Inner {
                nomad,
                settings: setup.settings.clone(),
                templates,
                schedule: setup.schedule.clone(),
                started_at: Timestamp::now(),
                logged_warnings: Mutex::new(Vec::new()),
                snapshot: RwLock::new(Snapshot::default()),
                changed,
                wake: Notify::new(),
                checking: Mutex::new(HashSet::new()),
                last_pass: Mutex::new(None),
                pass_lock: tokio::sync::Mutex::new(()),
            }),
        };
        // One pass before serving, so the first answers already know the
        // nodes and the leases that survived a restart.
        broker.pass().await;
        Ok(broker)
    }

    /// Mismatches between the schedule file and Nomad's nodes: names the file
    /// gives that Nomad does not know (a typo leaves the real node closed),
    /// and nodes the file leaves out (they stay closed). Empty while the
    /// broker knows no nodes.
    fn schedule_warnings(&self, nodes: &[NodeView]) -> Vec<String> {
        let Some(schedule) = &self.inner.schedule else {
            return Vec::new();
        };
        if nodes.is_empty() {
            return Vec::new(); // Nomad was not reachable; nothing to compare with.
        }
        let mut warnings: Vec<String> = schedule
            .node_names()
            .filter(|name| !nodes.iter().any(|node| node.name == *name))
            .map(|name| format!("the schedule file names node {name:?}, which Nomad does not know"))
            .collect();
        warnings.extend(
            nodes
                .iter()
                .filter(|node| schedule.open_times(&node.name, Timestamp::now()).is_none())
                .map(|node| {
                    format!(
                        "node {:?} is not in the schedule file, so it stays closed",
                        node.name
                    )
                }),
        );
        warnings
    }

    /// Logs schedule warnings that are new since the last pass.
    fn log_schedule_warnings(&self) {
        let warnings = self.schedule_warnings(&self.nodes());
        let mut logged = lock(&self.inner.logged_warnings);
        for warning in &warnings {
            if !logged.contains(warning) {
                tracing::warn!("{warning}");
            }
        }
        *logged = warnings;
    }

    /// Timing settings for node state: the schedule's, or without one no
    /// margin and the configured grace for manual closes.
    fn rules(&self) -> Rules {
        self.inner.schedule.as_ref().map_or(
            Rules {
                close_margin: Duration::ZERO,
                grace: self.inner.settings.close_grace,
                started_at: self.inner.started_at,
            },
            |schedule| Rules {
                close_margin: schedule.close_margin,
                grace: schedule.grace,
                started_at: self.inner.started_at,
            },
        )
    }

    /// Where a node's hours come from and what they are around `now`.
    fn hours(&self, node: &str, now: Timestamp) -> (Hours, OpenTimes) {
        self.inner.schedule.as_ref().map_or_else(
            || (Hours::Unscheduled, OpenTimes::always(now)),
            |schedule| {
                schedule.open_times(node, now).map_or_else(
                    || (Hours::Unlisted, OpenTimes::never(now)),
                    |times| (Hours::Scheduled, times),
                )
            },
        )
    }

    /// Runs the reconcile loop until the task is dropped.
    pub(crate) async fn run(self) {
        let interval = self.inner.settings.reconcile_interval;
        loop {
            tokio::select! {
                () = tokio::time::sleep(interval) => {}
                () = self.inner.wake.notified() => {}
            }
            self.pass().await;
        }
    }

    /// One reconcile pass; failures are logged and mark Nomad unreachable.
    async fn pass(&self) {
        if let Err(error) = self.reconcile().await {
            tracing::warn!(%error, "reconcile pass failed");
            self.inner
                .snapshot
                .write()
                .unwrap_or_else(PoisonError::into_inner)
                .reachable = false;
        }
        self.log_schedule_warnings();
        *lock(&self.inner.last_pass) = Some(Instant::now());
        self.inner.changed.send_modify(|n| *n = n.wrapping_add(1));
    }

    /// Whether the reconcile loop is alive (it finished a pass recently).
    pub(crate) fn is_alive(&self) -> bool {
        let limit = self.inner.settings.reconcile_interval * 5 + Duration::from_secs(60);
        lock(&self.inner.last_pass).is_some_and(|at| at.elapsed() < limit)
    }

    fn template(&self, id: &str) -> Option<&Template> {
        self.inner
            .templates
            .iter()
            .find(|template| template.id == id)
    }

    pub(crate) async fn metrics(&self) -> serde_json::Value {
        crate::app::metrics::collect(&self.inner.nomad, self.nodes()).await
    }

    fn nodes(&self) -> Vec<NodeView> {
        self.inner
            .snapshot
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .nodes
            .clone()
    }

    fn device_names(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .inner
            .templates
            .iter()
            .map(|template| template.device.clone())
            .collect();
        names.sort();
        names.dedup();
        names
    }

    // ---- agent operations -------------------------------------------------

    /// Starts a lease: dispatches the best matching template and returns at
    /// once, before the device is placed or booted.
    pub(crate) async fn lease(&self, request: LeaseRequest) -> Result<LeaseView, BrokerError> {
        let settings = &self.inner.settings;
        let device = request.device.trim().to_lowercase();
        if !self.device_names().contains(&device) {
            return Err(BrokerError::Invalid(format!(
                "Unknown device type {:?}. Available: {}.",
                request.device,
                self.device_names().join(", ")
            )));
        }
        let arch = request
            .arch
            .as_deref()
            .map(template::normalize_arch)
            .filter(|a| !a.is_empty());
        let candidates =
            template::candidates(&self.inner.templates, &device, arch.as_deref(), request.gpu);
        let chosen = {
            // As of the last reconcile pass. The write lock and the memory
            // taken below keep back-to-back requests from all counting on the
            // same free memory before the next pass.
            let mut snapshot = self
                .inner
                .snapshot
                .write()
                .unwrap_or_else(PoisonError::into_inner);
            let chosen = template::choose(
                &candidates,
                |template| snapshot.nodes.iter().any(|node| node.starts_now(template)),
                |template| {
                    snapshot.nodes.iter().any(|node| {
                        node.details
                            .as_ref()
                            .is_some_and(|details| template.placement.allows(details, node.up))
                    })
                },
            );
            if let Some(template) = chosen
                && let Some(node) = snapshot
                    .nodes
                    .iter_mut()
                    .find(|node| node.starts_now(template))
            {
                node.memory_free_mb = node.memory_free_mb.saturating_sub(template.memory_mb);
            }
            drop(snapshot);
            chosen
        };
        let Some(chosen) = chosen else {
            let variants: Vec<String> = self
                .inner
                .templates
                .iter()
                .filter(|t| t.device == device)
                .map(|t| {
                    format!(
                        "arch {} gpu {}{}",
                        t.arch.as_deref().unwrap_or("any"),
                        t.gpu,
                        if t.arch_required {
                            " (only when arch names it)"
                        } else {
                            ""
                        }
                    )
                })
                .collect();
            return Err(BrokerError::Invalid(format!(
                "No {device} device matches that architecture/GPU request. Available variants: {}.",
                variants.join("; ")
            )));
        };

        let duration = request.duration.unwrap_or(settings.lease_default);
        if duration.is_zero() || duration > settings.lease_max {
            return Err(BrokerError::Invalid(format!(
                "duration must be between 1 and {} minutes; renew the lease for more time",
                settings.lease_max.as_secs() / 60
            )));
        }
        // The floor applies to what agents ask for; the configured default is
        // trusted as is. `min` last, so a small configured maximum wins.
        let max_wait = request
            .max_wait
            .map_or(settings.queue_wait_default, |wait| wait.max(MIN_QUEUE_WAIT))
            .min(settings.queue_wait_max);
        let holder = request
            .holder
            .as_deref()
            .and_then(holder_label)
            .unwrap_or_else(|| "unnamed".to_owned());

        let now = Timestamp::now();
        let mut meta = BTreeMap::new();
        meta.insert(META_HOLDER.to_owned(), holder);
        meta.insert(META_DURATION.to_owned(), duration.as_secs().to_string());
        meta.insert(
            META_MAX_TOTAL.to_owned(),
            settings.lease_max_total.as_secs().to_string(),
        );
        meta.insert(META_WAIT_UNTIL.to_owned(), add(now, max_wait).to_string());
        let dispatched = self.inner.nomad.dispatch(&chosen.id, &meta).await?;
        tracing::info!(lease = %dispatched.dispatched_job_id, template = %chosen.id, "lease requested");
        self.inner.wake.notify_one();
        self.get(&dispatched.dispatched_job_id).await
    }

    /// Reads the job behind a lease id, refusing anything that is not a
    /// lease (agents must never reach other Nomad jobs).
    async fn lease_job(&self, lease_id: &str) -> Result<JobStub, BrokerError> {
        let unknown = || {
            BrokerError::NotFound(format!(
                "Unknown lease {lease_id:?}. Leases disappear a few hours after they end; \
                 call list_leases to see current ones."
            ))
        };
        // Only ids shaped like a dispatched job, `<template>/dispatch-<id>`,
        // reach Nomad: anything else could name another endpoint under
        // `/v1/job/<template>/`.
        let well_formed = lease_id.split_once('/').is_some_and(|(template, suffix)| {
            self.template(template).is_some()
                && suffix.strip_prefix("dispatch-").is_some_and(|rest| {
                    !rest.is_empty()
                        && rest
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
                })
        });
        if !well_formed {
            return Err(unknown());
        }
        let job = self.inner.nomad.job(lease_id).await?.ok_or_else(unknown)?;
        if self.template(&job.parent_id).is_none() {
            return Err(unknown());
        }
        Ok(job)
    }

    async fn record(&self, lease_id: &str) -> Result<(LeaseRecord, u64), NomadError> {
        Ok(self
            .inner
            .nomad
            .variable(&lease_record_path(lease_id))
            .await?
            .map_or_else(
                || (LeaseRecord::default(), 0),
                |var| (LeaseRecord::from_items(&var.items), var.modify_index),
            ))
    }

    async fn placement(&self, job: &JobStub) -> Result<Option<PlacementFailure>, NomadError> {
        let evals = self.inner.nomad.job_evaluations(&job.id).await?;
        Ok(evals
            .into_iter()
            .find_map(|eval| eval.failed_tg_allocs?.into_values().next()))
    }

    /// The lease as it is right now, read fresh from Nomad.
    pub(crate) async fn get(&self, lease_id: &str) -> Result<LeaseView, BrokerError> {
        let job = self.lease_job(lease_id).await?;
        let allocs = self.inner.nomad.job_allocations(&job.id).await?;
        let (record, _) = self.record(&job.id).await?;
        let placement = if allocs.is_empty() && !job.stop && record.end_reason.is_none() {
            self.placement(&job).await?
        } else {
            None
        };
        let alloc_refs: Vec<&AllocStub> = allocs.iter().collect();
        let nodes = self.nodes();
        let facts = LeaseFacts {
            job: &job,
            template: self.template(&job.parent_id),
            allocs: &alloc_refs,
            placement: placement.as_ref(),
            record: &record,
            nodes: &nodes,
            now: Timestamp::now(),
        };
        Ok(lease::derive(&facts))
    }

    /// Returns the lease once it is ready or ended, or after `wait` at most
    /// (capped at [`MAX_WAIT`]), whichever comes first.
    pub(crate) async fn wait(
        &self,
        lease_id: &str,
        wait: Duration,
    ) -> Result<LeaseView, BrokerError> {
        let deadline = tokio::time::Instant::now() + wait.min(MAX_WAIT);
        let mut changed = self.inner.changed.subscribe();
        loop {
            let view = self.get(lease_id).await?;
            let settled = matches!(view.state, LeaseState::Ready | LeaseState::Ended);
            if settled || tokio::time::Instant::now() >= deadline {
                return Ok(view);
            }
            // Wake on the next reconcile pass, or poll at least every few
            // seconds in case the loop is slow.
            let tick = tokio::time::Instant::now() + Duration::from_secs(3);
            tokio::select! {
                _ = changed.changed() => {}
                () = tokio::time::sleep_until(tick.min(deadline)) => {}
            }
        }
    }

    /// Writes a lease record with check-and-set, retrying on conflicts.
    /// `change` returns the new record, or `None` to leave it alone.
    async fn update_record(
        &self,
        lease_id: &str,
        change: impl Fn(&LeaseRecord) -> Result<Option<LeaseRecord>, BrokerError>,
    ) -> Result<LeaseRecord, BrokerError> {
        let path = lease_record_path(lease_id);
        let mut attempts = 0;
        loop {
            let (current, index) = self.record(lease_id).await?;
            let Some(next) = change(&current)? else {
                return Ok(current);
            };
            match self
                .inner
                .nomad
                .put_variable(&path, &next.to_items(), index)
                .await
            {
                Ok(()) => return Ok(next),
                Err(NomadError::Conflict(_)) if attempts < 5 => attempts += 1,
                Err(error) => return Err(error.into()),
            }
        }
    }

    /// Extends a ready lease to `extend` from now, within its cap.
    pub(crate) async fn renew(
        &self,
        lease_id: &str,
        extend: Duration,
    ) -> Result<LeaseView, BrokerError> {
        let settings = &self.inner.settings;
        if extend.is_zero() || extend > settings.lease_max {
            return Err(BrokerError::Invalid(format!(
                "minutes must be between 1 and {}",
                settings.lease_max.as_secs() / 60
            )));
        }
        let view = self.get(lease_id).await?;
        match view.state {
            LeaseState::Ready => {}
            LeaseState::Ended => {
                return Err(BrokerError::Invalid(format!(
                    "Lease {lease_id} has ended ({}); lease a new device.",
                    view.message
                )));
            }
            LeaseState::Queued | LeaseState::Starting => {
                return Err(BrokerError::Invalid(
                    "The lease is not ready yet; its term starts when the device is ready, \
                     so there is nothing to renew."
                        .to_owned(),
                ));
            }
        }
        let now = Timestamp::now();
        self.update_record(lease_id, |record| {
            if record.end_reason.is_some() {
                return Err(BrokerError::Invalid(format!("Lease {lease_id} has ended.")));
            }
            Ok(Some(lease::renew(record, extend, now)))
        })
        .await?;
        self.get(lease_id).await
    }

    /// Ends a lease and stops its device.
    pub(crate) async fn release(
        &self,
        lease_id: &str,
        reason: Reason,
    ) -> Result<LeaseView, BrokerError> {
        let job = self.lease_job(lease_id).await?;
        let view = self.get(lease_id).await?;
        if view.state != LeaseState::Ended {
            let message = match reason {
                Reason::StoppedByOwner => "The farm owner stopped the device.",
                _ => "Released by its holder.",
            };
            self.end(&job.id, reason, message.to_owned()).await?;
        }
        self.inner.wake.notify_one();
        self.get(lease_id).await
    }

    /// Records why a lease ends (first reason wins) and stops its job.
    async fn end(
        &self,
        lease_id: &str,
        reason: Reason,
        message: String,
    ) -> Result<(), BrokerError> {
        let now = Timestamp::now();
        self.update_record(lease_id, |record| {
            Ok(record
                .end_reason
                .is_none()
                .then(|| lease::mark_ended(record, reason, message.clone(), now)))
        })
        .await?;
        self.inner.nomad.stop_job(lease_id).await?;
        tracing::info!(lease = %lease_id, ?reason, "lease ended");
        Ok(())
    }

    /// Leases from the last reconcile pass, newest first, without lease
    /// secrets.
    pub(crate) fn list(&self, holder: Option<&str>, include_ended: bool) -> Vec<LeaseView> {
        // Normalized like the stored label, so the label given to `lease`
        // finds the lease again.
        let holder = holder.and_then(holder_label);
        let mut leases: Vec<LeaseView> = self
            .inner
            .snapshot
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .leases
            .iter()
            .filter(|lease| include_ended || lease.is_active())
            .filter(|lease| holder.as_ref().is_none_or(|holder| lease.holder == *holder))
            .cloned()
            .map(LeaseView::without_secrets)
            .collect();
        leases.sort_by_key(|lease| std::cmp::Reverse(lease.requested_at));
        leases
    }

    /// The farm at a glance.
    pub(crate) fn status(&self) -> FarmStatus {
        let snapshot = self
            .inner
            .snapshot
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        let mut leases = LeaseCounts::default();
        for lease in &snapshot.leases {
            match lease.state {
                LeaseState::Queued => leases.queued += 1,
                LeaseState::Starting => leases.starting += 1,
                LeaseState::Ready => leases.ready += 1,
                LeaseState::Ended => {}
            }
        }
        FarmStatus {
            updated_at: snapshot.updated_at,
            nomad_reachable: snapshot.reachable,
            warnings: self.schedule_warnings(&snapshot.nodes),
            nodes: snapshot.nodes.clone(),
            device_types: self
                .inner
                .templates
                .iter()
                .map(|template| DeviceType {
                    device: template.device.clone(),
                    template: template.id.clone(),
                    arch: template.arch.clone(),
                    arch_required: template.arch_required,
                    gpu: template.gpu,
                    description: template.description.clone(),
                    memory_mb: template.memory_mb,
                })
                .collect(),
            leases,
        }
    }

    // ---- owner operations -------------------------------------------------

    async fn node_id(&self, name: &str) -> Result<String, BrokerError> {
        self.inner
            .nomad
            .nodes()
            .await?
            .into_iter()
            .filter(|node| node.name == name)
            // A recreated client keeps its name; its old, down entry lingers.
            .max_by_key(|node| node.status == "ready")
            .map(|node| node.id)
            .ok_or_else(|| BrokerError::NotFound(format!("Unknown node {name:?}.")))
    }

    async fn put_override(&self, name: &str, override_: &Override) -> Result<(), BrokerError> {
        let path = override_path(name);
        let index = self
            .inner
            .nomad
            .variable(&path)
            .await?
            .map_or(0, |var| var.modify_index);
        self.inner
            .nomad
            .put_variable(&path, &override_.to_items(), index)
            .await?;
        Ok(())
    }

    /// Closes a node: no new devices start there, and running leases end
    /// after a grace period unless `keep_leases` is set.
    pub(crate) async fn close_node(
        &self,
        name: &str,
        request: CloseRequest,
    ) -> Result<FarmStatus, BrokerError> {
        if !is_node_name(name) {
            return Err(BrokerError::Invalid(format!("Invalid node name {name:?}.")));
        }
        let node_id = self.node_id(name).await?;
        let now = Timestamp::now();
        if request.until.is_some_and(|until| until <= now) {
            return Err(BrokerError::Invalid("`until` is in the past.".to_owned()));
        }
        let grace = request.grace.unwrap_or(self.inner.settings.close_grace);
        let pass = self.inner.pass_lock.lock().await;
        // The close replaces whatever the node's record holds; an owner's
        // opening it interrupts is kept in it, so devices keep that
        // opening's grace and the opening resumes after the close.
        let path = override_path(name);
        let stored = self.inner.nomad.variable(&path).await?;
        let index = stored.as_ref().map_or(0, |var| var.modify_index);
        let previous = stored.and_then(|var| Override::from_items(&var.items));
        let override_ = Override {
            open: false,
            until: request.until,
            reason: request.reason,
            evict_at: (!request.keep_leases).then(|| add(now, grace)),
            set_at: now,
            opened_until: nodes::interrupted_opening(previous.as_ref(), self.rules().grace, now),
        };
        self.inner
            .nomad
            .put_variable(&path, &override_.to_items(), index)
            .await?;
        self.inner.nomad.set_eligibility(&node_id, false).await?;
        drop(pass);
        tracing::info!(node = %name, until = ?override_.until, "node closed");
        self.refresh().await;
        Ok(self.status())
    }

    /// Opens a node, optionally only until a given time. With a schedule the
    /// time is required: the node returns to its schedule when it comes.
    pub(crate) async fn open_node(
        &self,
        name: &str,
        until: Option<Timestamp>,
    ) -> Result<FarmStatus, BrokerError> {
        if !is_node_name(name) {
            return Err(BrokerError::Invalid(format!("Invalid node name {name:?}.")));
        }
        if until.is_none() && self.inner.schedule.is_some() {
            return Err(BrokerError::Invalid(
                "Nodes follow a schedule: give `for` or `until` to open a node outside it, \
                 or resume the node to return it to its schedule."
                    .to_owned(),
            ));
        }
        let node_id = self.node_id(name).await?;
        let now = Timestamp::now();
        if until.is_some_and(|until| until <= now) {
            return Err(BrokerError::Invalid("`until` is in the past.".to_owned()));
        }
        let pass = self.inner.pass_lock.lock().await;
        if let Some(until) = until {
            // Open with an end: keep an override so it lapses back later.
            // The next pass sets eligibility, minding the close margin.
            let override_ = Override {
                open: true,
                until: Some(until),
                reason: String::new(),
                evict_at: None,
                set_at: now,
                opened_until: None,
            };
            self.put_override(name, &override_).await?;
        } else {
            // Open for good (no schedule): drop the override, the default
            // is open, and the broker leaves eligibility alone from now on.
            self.inner
                .nomad
                .delete_variable(&override_path(name))
                .await?;
            self.inner.nomad.set_eligibility(&node_id, true).await?;
        }
        drop(pass);
        tracing::info!(node = %name, ?until, "node opened");
        self.refresh().await;
        Ok(self.status())
    }

    /// Drops a node's override: it follows its schedule again (without a
    /// schedule, it opens). Ending an opening this way gives the leases on
    /// the node the grace from now.
    pub(crate) async fn resume_node(&self, name: &str) -> Result<FarmStatus, BrokerError> {
        if !is_node_name(name) {
            return Err(BrokerError::Invalid(format!("Invalid node name {name:?}.")));
        }
        let node_id = self.node_id(name).await?;
        let now = Timestamp::now();
        let pass = self.inner.pass_lock.lock().await;
        let path = override_path(name);
        let stored = self
            .inner
            .nomad
            .variable(&path)
            .await?
            .and_then(|var| Override::from_items(&var.items).map(|o| (o, var.modify_index)));
        let index = stored.as_ref().map_or(0, |(_, index)| *index);
        match nodes::resume(stored.as_ref().map(|(o, _)| o), now) {
            Resume::Keep => {}
            Resume::Replace(ended) => {
                self.inner
                    .nomad
                    .put_variable(&path, &ended.to_items(), index)
                    .await?;
            }
            Resume::Delete => self.inner.nomad.delete_variable(&path).await?,
        }
        if self.inner.schedule.is_none() {
            self.inner.nomad.set_eligibility(&node_id, true).await?;
        }
        drop(pass);
        tracing::info!(node = %name, "node override dropped");
        self.refresh().await;
        Ok(self.status())
    }

    /// Runs a reconcile pass now so the snapshot reflects a change.
    async fn refresh(&self) {
        if let Err(error) = self.reconcile().await {
            tracing::warn!(%error, "reconcile after owner change failed");
        }
        self.inner.changed.send_modify(|n| *n = n.wrapping_add(1));
    }

    // ---- reconcile ----------------------------------------------------------

    /// One pass over the whole farm.
    async fn reconcile(&self) -> Result<(), NomadError> {
        let _pass = self.inner.pass_lock.lock().await;
        let nomad = &self.inner.nomad;
        let now = Timestamp::now();

        // Variables first, jobs after: a record listed here always has its
        // job in the later job listing, unless the job is really gone.
        let variables = nomad.variables("farm/").await?;
        let allocs = nomad.allocations().await?;
        // Leases are dispatched jobs of a loaded template. A running lease of
        // a template that is no longer loaded has nobody to end it: stop it.
        let mut jobs: Vec<JobStub> = Vec::new();
        let mut strays: Vec<String> = Vec::new();
        for job in nomad.jobs("").await? {
            if self.template(&job.parent_id).is_some() {
                jobs.push(job);
            } else if !job.parent_id.is_empty()
                && job.meta(META_HOLDER).is_some()
                && !job.stop
                && job.status != "dead"
            {
                strays.push(job.id);
            }
        }

        let nodes = self.load_nodes(&variables, &allocs, now).await?;
        let mut records = self.load_records(&variables, &jobs).await?;

        // Leases.
        let mut views = Vec::new();
        let mut actions = Vec::new();
        for job in &jobs {
            let job_allocs: Vec<&AllocStub> = allocs
                .iter()
                .filter(|alloc| alloc.job_id == job.id)
                .collect();
            let record = records.remove(&job.id).unwrap_or_default();
            let placement = if job_allocs.is_empty() && !job.stop && job.status != "dead" {
                self.placement(job).await?
            } else {
                None
            };
            let facts = LeaseFacts {
                job,
                template: self.template(&job.parent_id),
                allocs: &job_allocs,
                placement: placement.as_ref(),
                record: &record,
                nodes: &nodes,
                now,
            };
            let view = lease::derive(&facts);
            if let Some(action) = lease::due(&view, &facts) {
                let alloc = view
                    .alloc_id
                    .as_ref()
                    .and_then(|id| job_allocs.iter().find(|a| &a.id == id))
                    .map(|a| (*a).clone());
                actions.push((job.clone(), alloc, action));
            }
            views.push(view);
        }

        {
            let mut snapshot = self
                .inner
                .snapshot
                .write()
                .unwrap_or_else(PoisonError::into_inner);
            snapshot.leases = views;
            snapshot.nodes = nodes;
            snapshot.updated_at = Some(now);
            snapshot.reachable = true;
        }

        for (job, alloc, action) in actions {
            if let Err(error) = self.act(&job, alloc, action).await {
                tracing::warn!(lease = %job.id, %error, "lease action failed");
            }
        }
        for lease_id in strays {
            tracing::warn!(lease = %lease_id, "stopping a lease of a template that is no longer loaded");
            if let Err(error) = nomad.stop_job(&lease_id).await {
                tracing::warn!(lease = %lease_id, %error, "cannot stop the lease");
            }
        }
        Ok(())
    }

    /// Reads the nodes, applies their overrides to Nomad eligibility and
    /// builds their views.
    async fn load_nodes(
        &self,
        variables: &[VariableStub],
        allocs: &[AllocStub],
        now: Timestamp,
    ) -> Result<Vec<NodeView>, NomadError> {
        let nomad = &self.inner.nomad;
        let known: HashSet<&str> = variables.iter().map(|v| v.path.as_str()).collect();
        let mut nodes = Vec::new();
        // A recreated client keeps its name; while its old, down entry is
        // still listed, only the ready one stands for the name.
        let stubs = nomad.nodes().await?;
        let ready: HashSet<&str> = stubs
            .iter()
            .filter(|stub| stub.status == "ready")
            .map(|stub| stub.name.as_str())
            .collect();
        for stub in stubs
            .iter()
            .filter(|stub| stub.status == "ready" || !ready.contains(stub.name.as_str()))
        {
            let path = override_path(&stub.name);
            let stored = if known.contains(path.as_str()) {
                nomad
                    .variable(&path)
                    .await?
                    .and_then(|var| Override::from_items(&var.items))
            } else {
                None
            };
            let (hours, times) = self.hours(&stub.name, now);
            let rules = self.rules();
            let timing = nodes::timing(hours, times, stored.as_ref(), rules, now);
            let fix = node_fix(stub, &timing, stored.as_ref(), rules.grace, now);
            if let Err(error) = self.apply_node_fix(stub, fix, &timing).await {
                tracing::warn!(node = %stub.name, %error, "cannot update the node in Nomad");
            }
            let details = match nomad.node(&stub.id).await {
                Ok(details) => Some(details),
                // Collected between the listing and now.
                Err(error) if error.is_not_found() => None,
                Err(error) => return Err(error),
            };
            nodes.push(NodeView::from_parts(stub, details, timing, allocs));
        }
        nodes.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(nodes)
    }

    async fn apply_node_fix(
        &self,
        stub: &NodeStub,
        fix: NodeFix,
        timing: &nodes::Timing,
    ) -> Result<(), NomadError> {
        let nomad = &self.inner.nomad;
        if let Some(eligible) = fix.eligible {
            nomad.set_eligibility(&stub.id, eligible).await?;
            tracing::info!(
                node = %stub.name,
                state = ?timing.state,
                control = ?timing.control,
                next_change_at = ?timing.next_change_at,
                "node {}",
                if eligible { "opened" } else { "closed to new devices" },
            );
        }
        if fix.delete_override {
            nomad.delete_variable(&override_path(&stub.name)).await?;
            tracing::info!(node = %stub.name, "node override lapsed");
        }
        Ok(())
    }

    /// Reads the lease records, deleting those whose job Nomad has
    /// collected.
    async fn load_records(
        &self,
        variables: &[VariableStub],
        jobs: &[JobStub],
    ) -> Result<HashMap<String, LeaseRecord>, NomadError> {
        let nomad = &self.inner.nomad;
        let job_ids: HashSet<&str> = jobs.iter().map(|job| job.id.as_str()).collect();
        let mut records = HashMap::new();
        for var in variables
            .iter()
            .filter(|v| v.path.starts_with(RECORD_PREFIX))
        {
            let lease_id = var.path.trim_start_matches(RECORD_PREFIX);
            if !job_ids.contains(lease_id) {
                if let Err(error) = nomad.delete_variable(&var.path).await {
                    tracing::warn!(path = %var.path, %error, "cannot delete stale lease record");
                }
                continue;
            }
            if let Some(full) = nomad.variable(&var.path).await? {
                records.insert(lease_id.to_owned(), LeaseRecord::from_items(&full.items));
            }
        }
        Ok(records)
    }

    async fn act(
        &self,
        job: &JobStub,
        alloc: Option<AllocStub>,
        action: Action,
    ) -> Result<(), BrokerError> {
        match action {
            Action::End { reason, message } => self.end(&job.id, reason, message).await,
            Action::StopJob => {
                self.inner.nomad.stop_job(&job.id).await?;
                Ok(())
            }
            Action::CheckReady { alloc_id } => {
                let Some(alloc) = alloc else { return Ok(()) };
                let Some(template) = self.template(&job.parent_id).cloned() else {
                    return Ok(());
                };
                if !lock(&self.inner.checking).insert(job.id.clone()) {
                    return Ok(()); // a check is already running
                }
                let broker = self.clone();
                let job = job.clone();
                tokio::spawn(async move {
                    let ready = broker.check_ready(&template, &alloc).await;
                    if ready {
                        let now = Timestamp::now();
                        let result = broker
                            .update_record(&job.id, |record| {
                                let stale = record.end_reason.is_some()
                                    || record.ready_alloc.as_deref() == Some(alloc_id.as_str());
                                Ok((!stale)
                                    .then(|| lease::mark_ready(record, &job, &alloc_id, now)))
                            })
                            .await;
                        match result {
                            Ok(_) => {
                                tracing::info!(lease = %job.id, "device ready");
                                broker.inner.wake.notify_one();
                            }
                            Err(error) => {
                                tracing::warn!(lease = %job.id, %error, "cannot record readiness");
                            }
                        }
                    }
                    lock(&broker.inner.checking).remove(&job.id);
                });
                Ok(())
            }
        }
    }

    /// Runs the template's readiness check once.
    async fn check_ready(&self, template: &Template, alloc: &AllocStub) -> bool {
        match &template.ready {
            ReadyCheck::Tcp { .. } => {
                let Some((host, port)) = lease::ready_port(template, alloc) else {
                    return false;
                };
                let host = host
                    .trim_start_matches('[')
                    .trim_end_matches(']')
                    .to_owned();
                let connect = tokio::net::TcpStream::connect((host.as_str(), port));
                matches!(
                    tokio::time::timeout(Duration::from_secs(3), connect).await,
                    Ok(Ok(_))
                )
            }
            ReadyCheck::Exec {
                task,
                command,
                output,
            } => match self
                .inner
                .nomad
                .exec(&alloc.id, task, command, CHECK_TIMEOUT)
                .await
            {
                Ok(result) => {
                    result.exit_code == 0
                        && output
                            .as_deref()
                            .is_none_or(|expected| result.stdout.trim() == expected)
                }
                Err(error) => {
                    tracing::debug!(alloc = %alloc.id, %error, "readiness exec failed");
                    false
                }
            },
        }
    }
}

/// Parses an owner-supplied `for` duration or `until` time into an end time.
pub(super) fn parse_until(
    for_: Option<&str>,
    until: Option<&str>,
    now: Timestamp,
) -> Result<Option<Timestamp>, BrokerError> {
    match (for_, until) {
        (Some(_), Some(_)) => Err(BrokerError::Invalid(
            "give either `for` or `until`, not both".to_owned(),
        )),
        (Some(raw), None) => parse_duration(raw)
            .map(|duration| Some(add(now, duration)))
            .map_err(BrokerError::Invalid),
        (None, Some(raw)) => raw
            .parse()
            .map(Some)
            .map_err(|error| BrokerError::Invalid(format!("`until` {raw:?}: {error}"))),
        (None, None) => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn holder_labels_match_between_lease_and_list() {
        let long = format!("  {}  ", "x".repeat(100));
        let stored = holder_label(&long).unwrap();
        assert_eq!(stored.chars().count(), MAX_HOLDER_LEN);
        assert_eq!(holder_label(&stored).as_deref(), Some(stored.as_str()));
        assert_eq!(
            holder_label("task\n7\u{1b}[0m").as_deref(),
            Some("task7[0m")
        );
        assert_eq!(holder_label(" \t\n"), None);
    }

    #[test]
    fn parses_owner_end_times() {
        let now: Timestamp = "2026-01-01T10:00:00Z".parse().unwrap();
        assert_eq!(
            parse_until(Some("2h"), None, now).unwrap(),
            Some("2026-01-01T12:00:00Z".parse().unwrap())
        );
        assert_eq!(
            parse_until(None, Some("2026-01-01T23:00:00Z"), now).unwrap(),
            Some("2026-01-01T23:00:00Z".parse().unwrap())
        );
        assert_eq!(parse_until(None, None, now).unwrap(), None);
        parse_until(Some("2h"), Some("2026-01-01T23:00:00Z"), now).unwrap_err();
        parse_until(None, Some("later"), now).unwrap_err();
    }

    #[test]
    fn node_names_are_restricted() {
        assert!(is_node_name("node-a_1.example.com"));
        assert!(!is_node_name("two words"));
        assert!(!is_node_name(""));
    }
}
