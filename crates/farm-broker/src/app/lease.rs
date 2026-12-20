//! What a lease is, derived from Nomad's state.
//!
//! A lease is a dispatched template job. Its fixed terms (holder, duration,
//! how long it may wait for a node) are dispatch metadata on the job. What
//! changes later (readiness, renewals, why it ended) is kept in a Nomad
//! variable at `farm/leases/<lease id>`. [`derive()`] turns those facts, plus
//! the job's allocations, its last placement failure and the nodes, into the
//! [`LeaseView`] agents see, and [`due`] says what the broker has to do about
//! it. Both are pure, so the whole state machine is unit-tested here.

use std::collections::BTreeMap;
use std::time::Duration;

use jiff::Timestamp;
use serde::Serialize;

use crate::app::duration::{add, from_nanos, seconds_until};
use crate::app::nodes::NodeView;
use crate::app::nomad::{AllocStub, JobStub, PlacementFailure};
use crate::app::template::{
    META_DURATION, META_HOLDER, META_MAX_TOTAL, META_WAIT_UNTIL, ReadyCheck, Template,
};

/// Variable path prefix for lease records.
pub(super) const RECORD_PREFIX: &str = "farm/leases/";

/// The life of a lease.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum LeaseState {
    /// Waiting for a node with room; see the reason.
    Queued,
    /// Placed on a node, the device is booting.
    Starting,
    /// The device answers; the endpoints are usable.
    Ready,
    /// Over; the device is gone or going.
    Ended,
}

/// Why a lease waits, or why it ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Reason {
    /// Just requested; Nomad has not finished placing it.
    Scheduling,
    /// Matching nodes are up and open but full.
    NoCapacity,
    /// Matching nodes are switched off or unreachable.
    NodeDown,
    /// Matching nodes are closed (queued), or the node closed under a
    /// running lease (ended).
    NodeClosed,
    /// No node in the farm can run this device.
    NoMatchingNode,
    /// The device is booting.
    Booting,
    /// The holder released it.
    Released,
    /// Its term ran out.
    Expired,
    /// No node had room within the wait the request allowed.
    QueueTimeout,
    /// The device did not become ready within the template's boot timeout.
    BootTimeout,
    /// The device failed before becoming ready.
    BootFailed,
    /// Its node stopped responding; the device is lost with it.
    Lost,
    /// The device stopped on its own after it was ready.
    Exited,
    /// The farm owner stopped it.
    StoppedByOwner,
    /// The job was stopped outside the broker.
    Stopped,
}

/// The mutable part of a lease, stored in its Nomad variable.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct LeaseRecord {
    pub(crate) ready_at: Option<Timestamp>,
    /// The allocation that passed the readiness check.
    pub(crate) ready_alloc: Option<String>,
    pub(crate) expires_at: Option<Timestamp>,
    pub(crate) max_until: Option<Timestamp>,
    pub(crate) end_reason: Option<Reason>,
    pub(crate) end_message: Option<String>,
    pub(crate) ended_at: Option<Timestamp>,
}

impl Reason {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Scheduling => "scheduling",
            Self::NoCapacity => "no_capacity",
            Self::NodeDown => "node_down",
            Self::NodeClosed => "node_closed",
            Self::NoMatchingNode => "no_matching_node",
            Self::Booting => "booting",
            Self::Released => "released",
            Self::Expired => "expired",
            Self::QueueTimeout => "queue_timeout",
            Self::BootTimeout => "boot_timeout",
            Self::BootFailed => "boot_failed",
            Self::Lost => "lost",
            Self::Exited => "exited",
            Self::StoppedByOwner => "stopped_by_owner",
            Self::Stopped => "stopped",
        }
    }

    fn parse(raw: &str) -> Option<Self> {
        [
            Self::Scheduling,
            Self::NoCapacity,
            Self::NodeDown,
            Self::NodeClosed,
            Self::NoMatchingNode,
            Self::Booting,
            Self::Released,
            Self::Expired,
            Self::QueueTimeout,
            Self::BootTimeout,
            Self::BootFailed,
            Self::Lost,
            Self::Exited,
            Self::StoppedByOwner,
            Self::Stopped,
        ]
        .into_iter()
        .find(|reason| reason.as_str() == raw)
    }
}

impl LeaseRecord {
    pub(crate) fn from_items(items: &BTreeMap<String, String>) -> Self {
        let time = |key: &str| items.get(key).and_then(|value| value.parse().ok());
        Self {
            ready_at: time("ready_at"),
            ready_alloc: items.get("ready_alloc").cloned(),
            expires_at: time("expires_at"),
            max_until: time("max_until"),
            end_reason: items.get("end_reason").and_then(|raw| Reason::parse(raw)),
            end_message: items.get("end_message").cloned(),
            ended_at: time("ended_at"),
        }
    }

    pub(crate) fn to_items(&self) -> BTreeMap<String, String> {
        let mut items = BTreeMap::new();
        let mut put = |key: &str, value: Option<String>| {
            if let Some(value) = value {
                items.insert(key.to_owned(), value);
            }
        };
        put("ready_at", self.ready_at.map(|t| t.to_string()));
        put("ready_alloc", self.ready_alloc.clone());
        put("expires_at", self.expires_at.map(|t| t.to_string()));
        put("max_until", self.max_until.map(|t| t.to_string()));
        put("end_reason", self.end_reason.map(|r| r.as_str().to_owned()));
        put("end_message", self.end_message.clone());
        put("ended_at", self.ended_at.map(|t| t.to_string()));
        items
    }
}

/// One address of a ready device.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(super) struct Endpoint {
    /// Port label from the template, such as `adb` or `ssh`.
    pub(crate) name: String,
    pub(crate) host: String,
    pub(crate) port: u16,
    /// `host:port`, with brackets around IPv6 hosts.
    pub(crate) address: String,
    /// How to connect, when the template says.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) connect: Option<String>,
}

/// A lease as agents see it.
#[derive(Clone, Debug, Serialize)]
pub(super) struct LeaseView {
    pub(crate) lease_id: String,
    pub(crate) device: String,
    pub(crate) template: String,
    pub(crate) holder: String,
    pub(crate) state: LeaseState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) reason: Option<Reason>,
    /// A sentence explaining the state.
    pub(crate) message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) node: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) endpoints: Vec<Endpoint>,
    pub(crate) requested_at: Timestamp,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) ready_at: Option<Timestamp>,
    /// The current term's end, while ready.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) expires_at: Option<Timestamp>,
    /// The latest end renewals can reach.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) renewable_until: Option<Timestamp>,
    /// When the lease ends (or the wait or boot is given up) unless
    /// something changes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) ends_at: Option<Timestamp>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) ends_in_seconds: Option<u64>,
    /// For leases waiting on a closed node: when it is expected to reopen.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) next_open_at: Option<Timestamp>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) ended_at: Option<Timestamp>,
    /// The allocation backing the lease, for the broker's own use.
    #[serde(skip)]
    pub(crate) alloc_id: Option<String>,
}

/// What listings show in place of a lease secret.
pub(super) const SECRET_PLACEHOLDER: &str = "<secret: get_lease shows it>";

impl LeaseView {
    /// Whether the lease still holds or waits for a device.
    pub(crate) fn is_active(&self) -> bool {
        self.state != LeaseState::Ended
    }

    /// The view with the lease secret (`{alloc_id}` in hints) blanked out of
    /// the connect hints. Listings show every lease, so they carry no
    /// secrets; only a caller who names the lease sees its secret.
    pub(crate) fn without_secrets(mut self) -> Self {
        if let Some(alloc_id) = &self.alloc_id {
            for connect in self
                .endpoints
                .iter_mut()
                .filter_map(|endpoint| endpoint.connect.as_mut())
            {
                *connect = connect.replace(alloc_id.as_str(), SECRET_PLACEHOLDER);
            }
        }
        self
    }
}

/// Everything the broker knows about one lease at one moment.
#[derive(Debug)]
pub(super) struct LeaseFacts<'a> {
    pub(crate) job: &'a JobStub,
    pub(crate) template: Option<&'a Template>,
    /// Allocations of this job.
    pub(crate) allocs: &'a [&'a AllocStub],
    /// Why the last placement attempt failed, if it did.
    pub(crate) placement: Option<&'a PlacementFailure>,
    pub(crate) record: &'a LeaseRecord,
    pub(crate) nodes: &'a [NodeView],
    pub(crate) now: Timestamp,
}

impl LeaseFacts<'_> {
    fn wait_until(&self) -> Option<Timestamp> {
        self.job.meta(META_WAIT_UNTIL)?.parse().ok()
    }

    /// The live allocation, if any: wanted running and not finished.
    fn live_alloc(&self) -> Option<&AllocStub> {
        self.allocs
            .iter()
            .copied()
            .filter(|alloc| alloc.desired_status == "run" && !alloc.is_terminal())
            .max_by_key(|alloc| alloc.create_time)
    }

    fn node(&self, name: &str) -> Option<&NodeView> {
        self.nodes.iter().find(|node| node.name == name)
    }

    fn boot_deadline(&self, alloc: &AllocStub) -> Option<Timestamp> {
        let timeout = self.template?.boot_timeout;
        Some(add(from_nanos(alloc.create_time), timeout))
    }
}

/// Builds the endpoints of a ready allocation.
fn endpoints(template: &Template, alloc: &AllocStub, node: Option<&NodeView>) -> Vec<Endpoint> {
    template
        .endpoints
        .iter()
        .filter_map(|spec| {
            let port = alloc.ports().iter().find(|port| port.label == spec.label)?;
            let host = node
                .and_then(|node| node.public_host.clone())
                .unwrap_or_else(|| port.host_ip.clone());
            let address = if host.contains(':') {
                format!("[{host}]:{}", port.value)
            } else {
                format!("{host}:{}", port.value)
            };
            let connect = spec
                .hint
                .as_ref()
                .map(|hint| fill_hint(hint, &host, port.value, &address, &alloc.id));
            Some(Endpoint {
                name: spec.label.clone(),
                host,
                port: port.value,
                address,
                connect,
            })
        })
        .collect()
}

/// Fills the `{host}`, `{port}`, `{address}` and `{alloc_id}` placeholders of a
/// hint. The allocation id is a random UUID Nomad makes for each lease, which
/// the task also sees (`NOMAD_ALLOC_ID`): templates use it as the lease
/// secret, the password for whoever reaches the device's ports.
/// [`LeaseView::without_secrets`] keeps it out of listings.
#[expect(
    clippy::literal_string_with_formatting_args,
    reason = "template hint placeholders, not format arguments"
)]
fn fill_hint(hint: &str, host: &str, port: u16, address: &str, alloc_id: &str) -> String {
    hint.replace("{address}", address)
        .replace("{alloc_id}", alloc_id)
        .replace("{host}", host)
        .replace("{port}", &port.to_string())
}

/// Why a lease that has no allocation yet is waiting.
fn queue_reason(facts: &LeaseFacts<'_>) -> (Reason, String, Option<Timestamp>) {
    // Only nodes that can run this device matter; a node without a full
    // record from Nomad counts as one that can.
    let candidates: Vec<&NodeView> = facts
        .nodes
        .iter()
        .filter(|node| {
            facts.template.is_none_or(|template| {
                node.details
                    .as_ref()
                    .is_none_or(|details| template.placement.allows(details, node.up))
            })
        })
        .collect();
    let closed: Vec<&NodeView> = candidates
        .iter()
        .copied()
        .filter(|n| n.up && !n.open)
        .collect();
    let down: Vec<&NodeView> = candidates.iter().copied().filter(|n| !n.up).collect();
    let next_open_at = closed.iter().filter_map(|n| n.next_open_at()).min();
    let closed_list = || {
        closed
            .iter()
            .map(|n| n.describe_closed())
            .collect::<Vec<_>>()
            .join("; ")
    };
    let down_list = || {
        down.iter()
            .map(|n| n.name.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    };

    match facts.placement {
        Some(failure) if failure.nodes_exhausted > 0 => {
            let dimensions = failure
                .dimension_exhausted
                .as_ref()
                .map(|d| d.keys().cloned().collect::<Vec<_>>().join(", "))
                .filter(|d| !d.is_empty())
                .unwrap_or_else(|| "resources".to_owned());
            let mut message = format!(
                "Every node that can run this device is full ({dimensions}); \
                 the lease starts when another lease ends."
            );
            if !closed.is_empty() {
                message = format!("{message} Closed nodes: {}.", closed_list());
            }
            (Reason::NoCapacity, message, next_open_at)
        }
        Some(_) if !closed.is_empty() => (
            Reason::NodeClosed,
            format!(
                "No open node can run this device. Closed: {}.",
                closed_list()
            ),
            next_open_at,
        ),
        Some(_) if !down.is_empty() => (
            Reason::NodeDown,
            format!(
                "No running node can run this device; switched off or unreachable: {}.",
                down_list()
            ),
            None,
        ),
        Some(_) => (
            Reason::NoMatchingNode,
            "No node in the farm can run this device right now.".to_owned(),
            None,
        ),
        None => (
            Reason::Scheduling,
            "Nomad is placing the device.".to_owned(),
            None,
        ),
    }
}

/// Fills in a lease whose allocation is placed and not finished: ready
/// once its check passed, booting until then.
fn describe_live(view: &mut LeaseView, facts: &LeaseFacts<'_>, alloc: &AllocStub) {
    let record = facts.record;
    view.alloc_id = Some(alloc.id.clone());
    let node = facts.node(&alloc.node_name);
    let is_ready = alloc.client_status == "running"
        && record.ready_alloc.as_deref() == Some(alloc.id.as_str());
    if !is_ready {
        view.state = LeaseState::Starting;
        view.reason = Some(Reason::Booting);
        view.ends_at = facts.boot_deadline(alloc);
        view.message = format!("The device is booting on node {}.", alloc.node_name);
        return;
    }
    view.state = LeaseState::Ready;
    if let Some(template) = facts.template {
        view.endpoints = endpoints(template, alloc, node);
    }
    view.expires_at = record.expires_at;
    view.renewable_until = record.max_until;
    let evict_at = node.and_then(|node| node.leases_end_at);
    view.ends_at = match (record.expires_at, evict_at) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    };
    view.message = match (node, evict_at) {
        (Some(node), Some(at)) => {
            // The node closed under the lease: say so even when the term
            // ends first, so the agent knows it cannot renew past `at`.
            view.reason = Some(Reason::NodeClosed);
            view.next_open_at = node.next_open_at();
            format!(
                "The device is ready, but node {} is {}; the lease ends at {} at the latest.{}",
                node.name,
                node.closed_reason.as_deref().unwrap_or("closed"),
                view.ends_at.unwrap_or(at),
                reopens(node),
            )
        }
        _ => "The device is ready.".to_owned(),
    };
}

/// ` The node reopens at …`, or nothing when that is not known.
fn reopens(node: &NodeView) -> String {
    node.next_open_at()
        .map(|at| format!(" The node reopens at {at}."))
        .unwrap_or_default()
}

/// A queued lease with nothing known yet beyond its job.
fn blank_view(facts: &LeaseFacts<'_>) -> LeaseView {
    let job = facts.job;
    LeaseView {
        lease_id: job.id.clone(),
        device: facts.template.map(|t| t.device.clone()).unwrap_or_default(),
        template: job.parent_id.clone(),
        holder: job.meta(META_HOLDER).unwrap_or_default().to_owned(),
        state: LeaseState::Queued,
        reason: None,
        message: String::new(),
        node: None,
        endpoints: Vec::new(),
        requested_at: from_nanos(job.submit_time),
        ready_at: facts.record.ready_at,
        expires_at: None,
        renewable_until: None,
        ends_at: None,
        ends_in_seconds: None,
        next_open_at: None,
        ended_at: None,
        alloc_id: None,
    }
}

/// Derives the lease's state from the facts.
pub(super) fn derive(facts: &LeaseFacts<'_>) -> LeaseView {
    let job = facts.job;
    let record = facts.record;
    let mut view = blank_view(facts);
    let lost = facts
        .allocs
        .iter()
        .find(|alloc| alloc.client_status == "lost" || alloc.client_status == "unknown");
    let live = facts.live_alloc();
    let newest = facts.allocs.iter().max_by_key(|alloc| alloc.create_time);
    view.node = live
        .or_else(|| lost.copied())
        .or_else(|| newest.copied())
        .map(|alloc| alloc.node_name.clone());

    let ended = |view: &mut LeaseView, reason: Reason, message: String, at: Option<Timestamp>| {
        view.state = LeaseState::Ended;
        view.reason = Some(reason);
        view.message = message;
        view.ended_at = at;
    };

    if let Some(reason) = record.end_reason {
        let message = record
            .end_message
            .clone()
            .unwrap_or_else(|| default_end_message(reason));
        ended(&mut view, reason, message, record.ended_at);
        if reason == Reason::NodeClosed {
            view.next_open_at = view
                .node
                .as_deref()
                .and_then(|name| facts.node(name))
                .and_then(NodeView::next_open_at);
        }
    } else if let Some(alloc) = lost {
        ended(
            &mut view,
            Reason::Lost,
            format!(
                "Node {} stopped responding and the device was lost with it. \
                 Lease a new device if you still need one.",
                alloc.node_name
            ),
            Some(from_nanos(alloc.modify_time)),
        );
    } else if job.stop {
        ended(
            &mut view,
            Reason::Stopped,
            default_end_message(Reason::Stopped),
            None,
        );
    } else if let Some(alloc) = live {
        describe_live(&mut view, facts, alloc);
    } else if let Some(alloc) = newest {
        // Every allocation finished without the broker stopping the job.
        let details = alloc.failure_message().unwrap_or_default();
        let (reason, summary) = if record.ready_at.is_some() {
            (Reason::Exited, "The device stopped on its own.")
        } else {
            (Reason::BootFailed, "The device failed to start.")
        };
        ended(
            &mut view,
            reason,
            format!("{summary} {details}").trim().to_owned(),
            Some(from_nanos(alloc.modify_time)),
        );
    } else if job.status == "dead" {
        ended(
            &mut view,
            Reason::Stopped,
            default_end_message(Reason::Stopped),
            None,
        );
    } else {
        let (reason, message, next_open_at) = queue_reason(facts);
        view.reason = Some(reason);
        view.message = message;
        view.next_open_at = next_open_at;
        view.ends_at = facts.wait_until();
    }

    view.ends_in_seconds = view
        .ends_at
        .filter(|_| view.is_active())
        .map(|at| seconds_until(facts.now, at));
    view
}

fn default_end_message(reason: Reason) -> String {
    match reason {
        Reason::Released => "Released by its holder.",
        Reason::Expired => "The lease term ran out and the device was stopped.",
        Reason::QueueTimeout => {
            "No node had room for the device within the wait the request allowed."
        }
        Reason::BootTimeout => "The device did not finish booting in time and was stopped.",
        Reason::BootFailed => "The device failed to start.",
        Reason::Lost => "The device's node stopped responding; the device is lost.",
        Reason::NodeClosed => "The device's node was closed and the device was stopped.",
        Reason::Exited => "The device stopped on its own.",
        Reason::StoppedByOwner => "The farm owner stopped the device.",
        Reason::Stopped
        | Reason::Scheduling
        | Reason::NoCapacity
        | Reason::NodeDown
        | Reason::NoMatchingNode
        | Reason::Booting => "The device job was stopped outside the broker.",
    }
    .to_owned()
}

/// Why a device on a closed node was stopped, and when the node reopens.
fn closed_message(node: &NodeView, device: &str) -> String {
    format!(
        "Node {} is {}; {device} was stopped.{}",
        node.name,
        node.closed_reason.as_deref().unwrap_or("closed"),
        reopens(node),
    )
}

/// Something the broker must do about a lease.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Action {
    /// Record why the lease ends (unless already recorded) and stop its job.
    End { reason: Reason, message: String },
    /// The lease already ended but its job is still running: stop it.
    StopJob,
    /// Run the template's readiness check against this allocation.
    CheckReady { alloc_id: String },
}

/// Decides what the broker must do about a lease now.
pub(super) fn due(view: &LeaseView, facts: &LeaseFacts<'_>) -> Option<Action> {
    let now = facts.now;
    let job_running = !facts.job.stop && facts.job.status != "dead";
    match view.state {
        // Record a derived end before stopping the job: once the job is
        // stopped, `derive` could only call it `stopped`. A lost device
        // is recorded even if its job looks finished.
        LeaseState::Ended
            if facts.record.end_reason.is_none()
                && (job_running || view.reason == Some(Reason::Lost)) =>
        {
            view.reason.map(|reason| Action::End {
                reason,
                message: view.message.clone(),
            })
        }
        LeaseState::Ended => job_running.then_some(Action::StopJob),
        LeaseState::Queued => {
            let wait_until = facts.wait_until()?;
            (now >= wait_until).then(|| Action::End {
                reason: Reason::QueueTimeout,
                message: format!(
                    "No node had room for the device before {wait_until}. Last known reason: {}",
                    view.message
                ),
            })
        }
        LeaseState::Starting => {
            let alloc = facts.live_alloc()?;
            if let Some(node) = facts
                .node(&alloc.node_name)
                .filter(|node| node.leases_end_at.is_some_and(|at| now >= at))
            {
                return Some(Action::End {
                    reason: Reason::NodeClosed,
                    message: closed_message(node, "the booting device"),
                });
            }
            if facts
                .boot_deadline(alloc)
                .is_some_and(|deadline| now >= deadline)
            {
                return Some(Action::End {
                    reason: Reason::BootTimeout,
                    message: format!(
                        "The device on node {} did not become ready within {}s and was stopped.",
                        alloc.node_name,
                        facts.template.map_or(0, |t| t.boot_timeout.as_secs())
                    ),
                });
            }
            (alloc.client_status == "running").then(|| Action::CheckReady {
                alloc_id: alloc.id.clone(),
            })
        }
        LeaseState::Ready => {
            if let Some(node) = view
                .node
                .as_deref()
                .and_then(|name| facts.node(name))
                .filter(|node| node.leases_end_at.is_some_and(|at| now >= at))
            {
                return Some(Action::End {
                    reason: Reason::NodeClosed,
                    message: closed_message(node, "the device"),
                });
            }
            view.expires_at
                .is_some_and(|at| now >= at)
                .then(|| Action::End {
                    reason: Reason::Expired,
                    message: default_end_message(Reason::Expired),
                })
        }
    }
}

/// The record after the readiness check passed for `alloc_id`.
pub(super) fn mark_ready(
    record: &LeaseRecord,
    job: &JobStub,
    alloc_id: &str,
    now: Timestamp,
) -> LeaseRecord {
    let seconds =
        |key: &str| Duration::from_secs(job.meta(key).and_then(|v| v.parse().ok()).unwrap_or(0));
    let max_until = add(now, seconds(META_MAX_TOTAL));
    LeaseRecord {
        ready_at: Some(now),
        ready_alloc: Some(alloc_id.to_owned()),
        expires_at: Some(add(now, seconds(META_DURATION)).min(max_until)),
        max_until: Some(max_until),
        ..record.clone()
    }
}

/// The record after a renewal asking for `extend` more time from now. The
/// term never shrinks and never passes `max_until`.
pub(super) fn renew(record: &LeaseRecord, extend: Duration, now: Timestamp) -> LeaseRecord {
    let wanted = add(now, extend);
    let capped = record.max_until.map_or(wanted, |max| wanted.min(max));
    let expires_at = record
        .expires_at
        .map_or(capped, |current| current.max(capped));
    LeaseRecord {
        expires_at: Some(expires_at),
        ..record.clone()
    }
}

/// The record when the lease ends for `reason`.
pub(super) fn mark_ended(
    record: &LeaseRecord,
    reason: Reason,
    message: String,
    now: Timestamp,
) -> LeaseRecord {
    LeaseRecord {
        end_reason: Some(reason),
        end_message: Some(message),
        ended_at: Some(now),
        ..record.clone()
    }
}

/// Template meta lookups that only matter for checking readiness.
pub(super) fn ready_port<'a>(
    template: &'a Template,
    alloc: &'a AllocStub,
) -> Option<(String, u16)> {
    let ReadyCheck::Tcp { port } = &template.ready else {
        return None;
    };
    let port = alloc.ports().iter().find(|p| &p.label == port)?;
    Some((port.host_ip.clone(), port.value))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::app::nodes::{Control, NodeState};
    use crate::app::nomad::{AllocatedPort, AllocatedResources, AllocatedShared, DriverInfo, Node};
    use crate::app::placement::{Placement, attributes};
    use crate::app::template::tests::job as template_job;

    fn now() -> Timestamp {
        "2026-01-01T10:00:00Z".parse().unwrap()
    }

    fn at(minutes: i64) -> Timestamp {
        now() + jiff::SignedDuration::from_mins(minutes)
    }

    fn template() -> Template {
        Template::from_job(&template_job()).unwrap()
    }

    fn job() -> JobStub {
        let mut meta = BTreeMap::new();
        meta.insert(META_HOLDER.to_owned(), "agent-1".to_owned());
        meta.insert(META_DURATION.to_owned(), "1800".to_owned());
        meta.insert(META_MAX_TOTAL.to_owned(), "7200".to_owned());
        meta.insert(META_WAIT_UNTIL.to_owned(), at(15).to_string());
        JobStub {
            id: "android-docker/dispatch-1-abc".to_owned(),
            parent_id: "android-docker".to_owned(),
            status: "pending".to_owned(),
            stop: false,
            meta: Some(meta),
            submit_time: i64::try_from(at(-1).as_nanosecond()).unwrap(),
        }
    }

    fn alloc(status: &str) -> AllocStub {
        AllocStub {
            id: "alloc-1".to_owned(),
            job_id: job().id,
            node_id: "n1".to_owned(),
            node_name: "node-a".to_owned(),
            desired_status: "run".to_owned(),
            client_status: status.to_owned(),
            allocated_resources: Some(AllocatedResources {
                shared: AllocatedShared {
                    ports: Some(vec![
                        AllocatedPort {
                            label: "adb".to_owned(),
                            value: 25555,
                            host_ip: "192.0.2.10".to_owned(),
                        },
                        AllocatedPort {
                            label: "vnc".to_owned(),
                            value: 25900,
                            host_ip: "192.0.2.10".to_owned(),
                        },
                    ]),
                },
                ..AllocatedResources::default()
            }),
            create_time: i64::try_from(at(-1).as_nanosecond()).unwrap(),
            modify_time: i64::try_from(now().as_nanosecond()).unwrap(),
            ..AllocStub::default()
        }
    }

    fn node(name: &str, up: bool, open: bool) -> NodeView {
        NodeView {
            name: name.to_owned(),
            status: if up { "ready" } else { "down" }.to_owned(),
            up,
            open,
            state: if open {
                NodeState::Open
            } else {
                NodeState::Closed
            },
            control: if open {
                Control::Default
            } else {
                Control::Manual
            },
            closed_reason: (!open).then(|| "closed by the owner".to_owned()),
            next_change_at: (!open).then(|| at(60)),
            closes_at: None,
            opens_at: (!open).then(|| at(60)),
            leases_end_at: None,
            memory_total_mb: 8000,
            memory_free_mb: 8000,
            devices: 0,
            public_host: None,
            details: None,
        }
    }

    /// A node record of class `class` that can run the test template.
    fn details(name: &str, class: &str) -> Node {
        let mut drivers = BTreeMap::new();
        drivers.insert(
            "docker".to_owned(),
            DriverInfo {
                detected: true,
                healthy: true,
            },
        );
        Node {
            name: name.to_owned(),
            datacenter: "dc1".to_owned(),
            class: class.to_owned(),
            attributes: attributes(&[("kernel.name", "linux"), ("cpu.arch", "amd64")]),
            drivers,
            ..Node::default()
        }
    }

    struct Case {
        job: JobStub,
        template: Template,
        allocs: Vec<AllocStub>,
        placement: Option<PlacementFailure>,
        record: LeaseRecord,
        nodes: Vec<NodeView>,
        now: Timestamp,
    }

    impl Case {
        fn new() -> Self {
            Self {
                job: job(),
                template: template(),
                allocs: Vec::new(),
                placement: None,
                record: LeaseRecord::default(),
                nodes: vec![node("node-a", true, true)],
                now: now(),
            }
        }

        fn run(&self) -> (LeaseView, Option<Action>) {
            let allocs: Vec<&AllocStub> = self.allocs.iter().collect();
            let facts = LeaseFacts {
                job: &self.job,
                template: Some(&self.template),
                allocs: &allocs,
                placement: self.placement.as_ref(),
                record: &self.record,
                nodes: &self.nodes,
                now: self.now,
            };
            let view = derive(&facts);
            let action = due(&view, &facts);
            (view, action)
        }
    }

    fn exhausted() -> PlacementFailure {
        let mut dims = BTreeMap::new();
        dims.insert("memory".to_owned(), 1);
        PlacementFailure {
            nodes_evaluated: 1,
            nodes_exhausted: 1,
            dimension_exhausted: Some(dims),
            ..PlacementFailure::default()
        }
    }

    fn nothing_evaluated() -> PlacementFailure {
        PlacementFailure::default()
    }

    #[test]
    fn new_lease_is_scheduling() {
        let (view, action) = Case::new().run();
        assert_eq!(view.state, LeaseState::Queued);
        assert_eq!(view.reason, Some(Reason::Scheduling));
        assert_eq!(view.ends_at, Some(at(15)));
        assert_eq!(view.ends_in_seconds, Some(15 * 60));
        assert_eq!(view.holder, "agent-1");
        assert_eq!(action, None);
    }

    #[test]
    fn full_nodes_mean_no_capacity() {
        let mut case = Case::new();
        case.placement = Some(exhausted());
        let (view, _) = case.run();
        assert_eq!(view.reason, Some(Reason::NoCapacity));
        assert!(view.message.contains("memory"), "{}", view.message);
    }

    #[test]
    fn closed_node_is_reported_with_reopening_time() {
        let mut case = Case::new();
        case.placement = Some(nothing_evaluated());
        case.nodes = vec![node("node-a", true, false), node("node-b", false, true)];
        let (view, _) = case.run();
        assert_eq!(view.reason, Some(Reason::NodeClosed));
        assert_eq!(view.next_open_at, Some(at(60)));
        assert!(view.message.contains("node-a"), "{}", view.message);
    }

    #[test]
    fn down_node_is_reported() {
        let mut case = Case::new();
        case.placement = Some(nothing_evaluated());
        case.nodes = vec![node("node-a", false, true)];
        let (view, _) = case.run();
        assert_eq!(view.reason, Some(Reason::NodeDown));
        assert!(view.message.contains("node-a"));
    }

    #[test]
    fn no_node_matches() {
        let mut case = Case::new();
        case.placement = Some(nothing_evaluated());
        let (view, _) = case.run();
        assert_eq!(view.reason, Some(Reason::NoMatchingNode));
    }

    #[test]
    fn queue_wait_runs_out() {
        let mut case = Case::new();
        case.placement = Some(exhausted());
        case.now = at(16);
        let (view, action) = case.run();
        assert_eq!(view.state, LeaseState::Queued);
        assert!(matches!(
            action,
            Some(Action::End {
                reason: Reason::QueueTimeout,
                ..
            })
        ));
    }

    #[test]
    fn placed_allocation_boots_and_gets_checked() {
        let mut case = Case::new();
        case.allocs = vec![alloc("pending")];
        let (view, action) = case.run();
        assert_eq!(view.state, LeaseState::Starting);
        assert_eq!(view.reason, Some(Reason::Booting));
        assert_eq!(
            view.ends_at,
            Some(at(14)),
            "boot timeout of 15m from placement"
        );
        assert_eq!(action, None, "nothing to check before the task runs");

        case.allocs = vec![alloc("running")];
        let (view, action) = case.run();
        assert_eq!(view.state, LeaseState::Starting);
        assert_eq!(
            action,
            Some(Action::CheckReady {
                alloc_id: "alloc-1".to_owned()
            })
        );
    }

    #[test]
    fn boot_timeout_ends_the_lease() {
        let mut case = Case::new();
        case.allocs = vec![alloc("running")];
        case.now = at(15);
        let (_, action) = case.run();
        assert!(matches!(
            action,
            Some(Action::End {
                reason: Reason::BootTimeout,
                ..
            })
        ));
    }

    #[test]
    fn ready_lease_has_endpoints_and_a_term() {
        let mut case = Case::new();
        case.allocs = vec![alloc("running")];
        case.record = mark_ready(&LeaseRecord::default(), &case.job, "alloc-1", now());
        let (view, action) = case.run();
        assert_eq!(view.state, LeaseState::Ready);
        assert_eq!(view.reason, None);
        assert_eq!(view.expires_at, Some(at(30)));
        assert_eq!(view.renewable_until, Some(at(120)));
        assert_eq!(view.ends_in_seconds, Some(30 * 60));
        assert_eq!(
            view.endpoints[0],
            Endpoint {
                name: "adb".to_owned(),
                host: "192.0.2.10".to_owned(),
                port: 25555,
                address: "192.0.2.10:25555".to_owned(),
                connect: Some("adb connect 192.0.2.10:25555".to_owned()),
            }
        );
        assert_eq!(view.endpoints[1].connect, None);
        assert_eq!(action, None);
    }

    #[test]
    fn ready_lease_uses_public_host_and_brackets_ipv6() {
        let mut case = Case::new();
        let mut placed = alloc("running");
        if let Some(resources) = placed.allocated_resources.as_mut() {
            for port in resources.shared.ports.iter_mut().flatten() {
                "::1".clone_into(&mut port.host_ip);
            }
        }
        case.allocs = vec![placed];
        case.record = mark_ready(&LeaseRecord::default(), &case.job, "alloc-1", now());
        let (view, _) = case.run();
        assert_eq!(view.endpoints[0].address, "[::1]:25555");

        case.nodes[0].public_host = Some("device-host.example.com".to_owned());
        let (view, _) = case.run();
        assert_eq!(view.endpoints[0].address, "device-host.example.com:25555");
    }

    #[test]
    fn hints_carry_the_allocation_id() {
        let mut case = Case::new();
        case.template.endpoints[1].hint =
            Some("ssh -p {port} farm@{host}, password {alloc_id}".to_owned());
        case.allocs = vec![alloc("running")];
        case.record = mark_ready(&LeaseRecord::default(), &case.job, "alloc-1", now());
        let (view, _) = case.run();
        assert_eq!(
            view.endpoints[1].connect.as_deref(),
            Some("ssh -p 25900 farm@192.0.2.10, password alloc-1")
        );

        let listed = view.without_secrets();
        assert_eq!(
            listed.endpoints[1].connect.as_deref(),
            Some("ssh -p 25900 farm@192.0.2.10, password <secret: get_lease shows it>")
        );
        assert_eq!(
            listed.endpoints[0].connect.as_deref(),
            Some("adb connect 192.0.2.10:25555")
        );
    }

    #[test]
    fn ready_lease_expires() {
        let mut case = Case::new();
        case.allocs = vec![alloc("running")];
        case.record = mark_ready(&LeaseRecord::default(), &case.job, "alloc-1", now());
        case.now = at(30);
        let (_, action) = case.run();
        assert!(matches!(
            action,
            Some(Action::End {
                reason: Reason::Expired,
                ..
            })
        ));
    }

    #[test]
    fn closing_node_shortens_the_lease() {
        let mut case = Case::new();
        case.allocs = vec![alloc("running")];
        case.record = mark_ready(&LeaseRecord::default(), &case.job, "alloc-1", now());
        case.nodes[0].open = false;
        case.nodes[0].opens_at = Some(at(60));
        case.nodes[0].leases_end_at = Some(at(10));
        let (view, action) = case.run();
        assert_eq!(view.state, LeaseState::Ready);
        assert_eq!(view.reason, Some(Reason::NodeClosed));
        assert_eq!(view.ends_at, Some(at(10)));
        assert_eq!(view.next_open_at, Some(at(60)));
        assert!(view.message.contains("node-a"), "{}", view.message);
        assert!(view.message.contains("reopens"), "{}", view.message);
        assert_eq!(action, None);

        case.now = at(10);
        let (_, action) = case.run();
        assert!(matches!(
            action,
            Some(Action::End {
                reason: Reason::NodeClosed,
                ..
            })
        ));
    }

    #[test]
    fn schedule_close_ends_the_lease_and_names_the_reopening() {
        let mut case = Case::new();
        case.allocs = vec![alloc("running")];
        case.record = mark_ready(&LeaseRecord::default(), &case.job, "alloc-1", now());
        case.nodes[0].open = false;
        case.nodes[0].state = NodeState::Closed;
        case.nodes[0].control = Control::Schedule;
        case.nodes[0].closed_reason = Some("closed by its schedule".to_owned());
        case.nodes[0].opens_at = Some(at(600));
        case.nodes[0].leases_end_at = Some(at(10));
        case.now = at(10);
        let (_, action) = case.run();
        let Some(Action::End { reason, message }) = action else {
            panic!("{action:?}");
        };
        assert_eq!(reason, Reason::NodeClosed);
        assert!(message.contains("closed by its schedule"), "{message}");
        assert!(message.contains(&at(600).to_string()), "{message}");

        case.record = mark_ended(&case.record, reason, message, at(10));
        let (view, _) = case.run();
        assert_eq!(view.state, LeaseState::Ended);
        assert_eq!(view.next_open_at, Some(at(600)));
    }

    #[test]
    fn queued_lease_names_the_next_window_of_a_node_that_can_run_it() {
        let mut case = Case::new();
        case.template.placement = Placement::from_job(&serde_json::json!({
            "TaskGroups": [{
                "Constraints": [{ "LTarget": "${node.class}", "RTarget": "small", "Operand": "=" }],
                "Tasks": [{ "Driver": "docker" }],
            }],
        }));
        case.placement = Some(nothing_evaluated());
        let mut small = node("node-small", true, false);
        small.details = Some(details("node-small", "small"));
        small.opens_at = Some(at(300));
        let mut big = node("node-big", true, false);
        big.details = Some(details("node-big", "big"));
        big.opens_at = Some(at(30));
        case.nodes = vec![small, big];
        let (view, _) = case.run();
        assert_eq!(view.reason, Some(Reason::NodeClosed));
        assert_eq!(view.next_open_at, Some(at(300)), "node-big cannot run it");
        assert!(view.message.contains("node-small"), "{}", view.message);
        assert!(!view.message.contains("node-big"), "{}", view.message);

        // With no node able to run it, the lease says so.
        case.nodes.remove(0);
        let (view, _) = case.run();
        assert_eq!(view.reason, Some(Reason::NoMatchingNode));
        assert_eq!(view.next_open_at, None);
    }

    #[test]
    fn a_down_node_with_a_stale_unhealthy_driver_is_still_down() {
        let mut case = Case::new();
        case.template.placement = Placement::from_job(&serde_json::json!({
            "TaskGroups": [{ "Tasks": [{ "Driver": "docker" }] }],
        }));
        case.placement = Some(nothing_evaluated());
        let mut down = node("node-a", false, true);
        let mut record = details("node-a", "small");
        if let Some(docker) = record.drivers.get_mut("docker") {
            docker.healthy = false;
        }
        down.details = Some(record);
        case.nodes = vec![down];
        let (view, _) = case.run();
        assert_eq!(view.reason, Some(Reason::NodeDown), "{}", view.message);

        // Up with an unhealthy driver, it cannot run the device.
        case.nodes[0].up = true;
        let (view, _) = case.run();
        assert_eq!(
            view.reason,
            Some(Reason::NoMatchingNode),
            "{}",
            view.message
        );
    }

    #[test]
    fn renewal_extends_up_to_the_cap() {
        let job = job();
        let ready = mark_ready(&LeaseRecord::default(), &job, "alloc-1", now());
        let renewed = renew(&ready, Duration::from_hours(1), at(20));
        assert_eq!(renewed.expires_at, Some(at(80)));
        let capped = renew(&renewed, Duration::from_hours(1), at(100));
        assert_eq!(capped.expires_at, Some(at(120)));
        let not_shorter = renew(&renewed, Duration::from_mins(1), at(21));
        assert_eq!(not_shorter.expires_at, Some(at(80)));
    }

    #[test]
    fn lost_allocation_ends_the_lease_and_is_recorded() {
        let mut case = Case::new();
        case.record = mark_ready(&LeaseRecord::default(), &case.job, "alloc-1", now());
        let mut lost = alloc("lost");
        "stop".clone_into(&mut lost.desired_status);
        let mut replacement = alloc("pending");
        "alloc-2".clone_into(&mut replacement.id);
        replacement.create_time += 1;
        case.allocs = vec![lost, replacement];
        let (view, action) = case.run();
        assert_eq!(view.state, LeaseState::Ended);
        assert_eq!(view.reason, Some(Reason::Lost));
        assert!(matches!(
            action,
            Some(Action::End {
                reason: Reason::Lost,
                ..
            })
        ));

        case.record = mark_ended(&case.record, Reason::Lost, view.message, now());
        let (view, action) = case.run();
        assert_eq!(view.reason, Some(Reason::Lost));
        assert_eq!(action, Some(Action::StopJob), "the replacement must go");
    }

    #[test]
    fn recorded_end_wins_and_stops_the_job_once() {
        let mut case = Case::new();
        case.allocs = vec![alloc("running")];
        case.record = mark_ended(
            &LeaseRecord::default(),
            Reason::Released,
            "Released by its holder.".to_owned(),
            now(),
        );
        let (view, action) = case.run();
        assert_eq!(view.state, LeaseState::Ended);
        assert_eq!(view.reason, Some(Reason::Released));
        assert_eq!(view.ends_in_seconds, None);
        assert_eq!(action, Some(Action::StopJob));

        case.job.stop = true;
        let (_, action) = case.run();
        assert_eq!(action, None);
    }

    #[test]
    fn device_that_dies_before_ready_failed_to_boot() {
        let mut case = Case::new();
        let mut failed = alloc("failed");
        "stop".clone_into(&mut failed.desired_status);
        case.allocs = vec![failed];
        case.job.status = "dead".to_owned();
        let (view, action) = case.run();
        assert_eq!(view.reason, Some(Reason::BootFailed));
        assert_eq!(action, None);
    }

    #[test]
    fn failure_is_recorded_before_the_job_is_stopped() {
        let mut case = Case::new();
        case.allocs = vec![alloc("failed")];
        let (view, action) = case.run();
        assert_eq!(view.reason, Some(Reason::BootFailed));
        assert!(
            matches!(
                action,
                Some(Action::End {
                    reason: Reason::BootFailed,
                    ..
                })
            ),
            "{action:?}"
        );
    }

    #[test]
    fn closing_node_stops_booting_devices() {
        let mut case = Case::new();
        case.allocs = vec![alloc("running")];
        case.nodes[0].open = false;
        case.nodes[0].leases_end_at = Some(at(5));
        case.now = at(5);
        let (_, action) = case.run();
        assert!(
            matches!(
                action,
                Some(Action::End {
                    reason: Reason::NodeClosed,
                    ..
                })
            ),
            "{action:?}"
        );
    }

    #[test]
    fn device_that_exits_after_ready_exited() {
        let mut case = Case::new();
        case.record = mark_ready(&LeaseRecord::default(), &case.job, "alloc-1", now());
        case.allocs = vec![alloc("complete")];
        case.job.status = "dead".to_owned();
        let (view, _) = case.run();
        assert_eq!(view.reason, Some(Reason::Exited));
    }

    #[test]
    fn stopped_outside_the_broker() {
        let mut case = Case::new();
        case.job.stop = true;
        let (view, action) = case.run();
        assert_eq!(view.reason, Some(Reason::Stopped));
        assert_eq!(action, None);
    }

    #[test]
    fn record_round_trips_through_variable_items() {
        let record = mark_ended(
            &mark_ready(&LeaseRecord::default(), &job(), "alloc-1", now()),
            Reason::QueueTimeout,
            "gave up".to_owned(),
            at(5),
        );
        assert_eq!(LeaseRecord::from_items(&record.to_items()), record);
    }

    #[test]
    fn readiness_port_comes_from_the_allocation() {
        let mut tcp = template();
        tcp.ready = ReadyCheck::Tcp {
            port: "vnc".to_owned(),
        };
        assert_eq!(
            ready_port(&tcp, &alloc("running")),
            Some(("192.0.2.10".to_owned(), 25900))
        );
        assert_eq!(ready_port(&template(), &alloc("running")), None);
    }
}
