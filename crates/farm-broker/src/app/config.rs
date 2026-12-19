//! Broker configuration, read from the environment.
//!
//! Everything that describes a real installation (addresses, tokens, which
//! templates to run) comes from here at runtime; the code carries no such
//! defaults. Secrets can be given inline (`FARM_AGENT_TOKEN`) or as a file
//! path (`FARM_AGENT_TOKEN_FILE`), the usual way to mount Docker secrets.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use reqwest::Url;

use crate::app::duration::parse_duration;
use crate::app::schedule::Schedule;

/// Shortest token the broker accepts.
const MIN_TOKEN_LEN: usize = 24;

/// A configuration problem, reported at startup.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct ConfigError(String);

/// Broker settings.
#[derive(Clone)]
pub struct Config {
    /// Address the HTTP server binds.
    pub listen: SocketAddr,
    /// Nomad's HTTP API address.
    pub nomad_addr: Url,
    /// Nomad ACL token for the broker.
    pub nomad_token: Option<String>,
    /// Nomad namespace for device jobs and broker variables.
    pub nomad_namespace: String,
    /// Bearer token agents present: leasing and reading.
    pub agent_token: String,
    /// Bearer token of the farm owner: node control.
    pub owner_token: String,
    /// Directory with `*.nomad.hcl` device templates.
    pub templates_dir: PathBuf,
    /// Directory with `<template>.vars.hcl` variable files, if any.
    pub template_vars_dir: Option<PathBuf>,
    /// Lease term when the request names none.
    pub lease_default: Duration,
    /// Longest term one request or renewal may ask for.
    pub lease_max: Duration,
    /// Cap on a lease's total time from readiness, renewals included.
    pub lease_max_total: Duration,
    /// How long a lease waits for a node when the request names no limit.
    pub queue_wait_default: Duration,
    /// Longest wait a request may ask for.
    pub queue_wait_max: Duration,
    /// How long leases keep running after the owner closes their node,
    /// unless the close says otherwise.
    pub close_grace: Duration,
    /// How often the broker reconciles leases with Nomad.
    pub reconcile_interval: Duration,
    /// Host names accepted in the `Host` header of MCP requests. Empty
    /// accepts any host; the bearer token is the access control.
    pub allowed_hosts: Vec<String>,
    /// The node schedule file, if any. Without one every node is open.
    pub schedule_file: Option<PathBuf>,
    /// The schedule read from `schedule_file` at startup.
    schedule: Option<Schedule>,
}

impl std::fmt::Debug for Config {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Config")
            .field("listen", &self.listen)
            .field("nomad_addr", &self.nomad_addr.as_str())
            .field(
                "nomad_token",
                &self.nomad_token.as_ref().map(|_| "<redacted>"),
            )
            .field("nomad_namespace", &self.nomad_namespace)
            .field("agent_token", &"<redacted>")
            .field("owner_token", &"<redacted>")
            .field("templates_dir", &self.templates_dir)
            .field("template_vars_dir", &self.template_vars_dir)
            .field("lease_default", &self.lease_default)
            .field("lease_max", &self.lease_max)
            .field("lease_max_total", &self.lease_max_total)
            .field("queue_wait_default", &self.queue_wait_default)
            .field("queue_wait_max", &self.queue_wait_max)
            .field("close_grace", &self.close_grace)
            .field("reconcile_interval", &self.reconcile_interval)
            .field("allowed_hosts", &self.allowed_hosts)
            .field("schedule_file", &self.schedule_file)
            .field("schedule_loaded", &self.schedule.is_some())
            .finish()
    }
}

impl Config {
    /// The node schedule, if a schedule file is configured.
    pub(super) const fn schedule(&self) -> Option<&Schedule> {
        self.schedule.as_ref()
    }

    /// Reads the configuration from the process environment.
    ///
    /// # Errors
    ///
    /// Fails when a required setting is missing or a value is invalid.
    pub fn from_env() -> Result<Self, ConfigError> {
        Self::from_lookup(|key| std::env::var(key).ok())
    }

    /// Reads the configuration through `lookup`, which maps a variable name
    /// to its value.
    ///
    /// # Errors
    ///
    /// Fails when a required setting is missing or a value is invalid.
    pub fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Result<Self, ConfigError> {
        let get = |key: &str| {
            lookup(key)
                .map(|v| v.trim().to_owned())
                .filter(|v| !v.is_empty())
        };
        let secret = |key: &str| -> Result<Option<String>, ConfigError> {
            if let Some(value) = get(key) {
                return Ok(Some(value));
            }
            let file_key = format!("{key}_FILE");
            get(&file_key).map_or(Ok(None), |path| {
                std::fs::read_to_string(&path)
                    .map(|value| Some(value.trim().to_owned()))
                    .map_err(|error| {
                        ConfigError(format!("{file_key}: cannot read {path}: {error}"))
                    })
            })
        };
        let required =
            |key: &str| get(key).ok_or_else(|| ConfigError(format!("{key} is required")));
        let duration = |key: &str, default: Duration| -> Result<Duration, ConfigError> {
            get(key).map_or(Ok(default), |raw| {
                parse_duration(&raw).map_err(|error| ConfigError(format!("{key}: {error}")))
            })
        };
        let token = |key: &str| -> Result<String, ConfigError> {
            let value = secret(key)?
                .ok_or_else(|| ConfigError(format!("{key} or {key}_FILE is required")))?;
            if value.len() < MIN_TOKEN_LEN {
                return Err(ConfigError(format!(
                    "{key} must be at least {MIN_TOKEN_LEN} characters"
                )));
            }
            Ok(value)
        };

        let listen = get("FARM_LISTEN")
            .unwrap_or_else(|| "0.0.0.0:8080".to_owned())
            .parse()
            .map_err(|error| ConfigError(format!("FARM_LISTEN: {error}")))?;
        let nomad_addr = Url::parse(&required("NOMAD_ADDR")?)
            .map_err(|error| ConfigError(format!("NOMAD_ADDR: {error}")))?;
        let agent_token = token("FARM_AGENT_TOKEN")?;
        let owner_token = token("FARM_OWNER_TOKEN")?;
        if agent_token == owner_token {
            return Err(ConfigError(
                "FARM_AGENT_TOKEN and FARM_OWNER_TOKEN must differ".to_owned(),
            ));
        }

        let schedule_file = get("FARM_SCHEDULE_FILE").map(PathBuf::from);
        let schedule = schedule_file
            .as_deref()
            .map(Schedule::load)
            .transpose()
            .map_err(|error| ConfigError(format!("FARM_SCHEDULE_FILE: {error}")))?;

        let config = Self {
            listen,
            nomad_addr,
            nomad_token: secret("NOMAD_TOKEN")?,
            nomad_namespace: get("NOMAD_NAMESPACE").unwrap_or_else(|| "default".to_owned()),
            agent_token,
            owner_token,
            templates_dir: PathBuf::from(required("FARM_TEMPLATES_DIR")?),
            template_vars_dir: get("FARM_TEMPLATE_VARS_DIR").map(PathBuf::from),
            lease_default: duration("FARM_LEASE_DEFAULT", Duration::from_mins(30))?,
            lease_max: duration("FARM_LEASE_MAX", Duration::from_hours(1))?,
            lease_max_total: duration("FARM_LEASE_MAX_TOTAL", Duration::from_hours(2))?,
            queue_wait_default: duration("FARM_QUEUE_WAIT_DEFAULT", Duration::from_mins(15))?,
            queue_wait_max: duration("FARM_QUEUE_WAIT_MAX", Duration::from_hours(2))?,
            close_grace: duration("FARM_CLOSE_GRACE", Duration::from_mins(10))?,
            reconcile_interval: duration("FARM_RECONCILE_INTERVAL", Duration::from_secs(2))?,
            allowed_hosts: get("FARM_ALLOWED_HOSTS")
                .map(|raw| {
                    raw.split(',')
                        .map(str::trim)
                        .filter(|host| !host.is_empty())
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default(),
            schedule_file,
            schedule,
        };
        if config.lease_default > config.lease_max || config.lease_max > config.lease_max_total {
            return Err(ConfigError(
                "durations must satisfy FARM_LEASE_DEFAULT <= FARM_LEASE_MAX <= FARM_LEASE_MAX_TOTAL"
                    .to_owned(),
            ));
        }
        if config.queue_wait_default > config.queue_wait_max {
            return Err(ConfigError(
                "FARM_QUEUE_WAIT_DEFAULT must not exceed FARM_QUEUE_WAIT_MAX".to_owned(),
            ));
        }
        if config.reconcile_interval.is_zero() {
            return Err(ConfigError(
                "FARM_RECONCILE_INTERVAL must be positive".to_owned(),
            ));
        }
        Ok(config)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        move |key| map.get(key).cloned()
    }

    const BASE: [(&str, &str); 4] = [
        ("NOMAD_ADDR", "http://192.0.2.10:4646"),
        ("FARM_AGENT_TOKEN", "agent-token-0123456789abcdef"),
        ("FARM_OWNER_TOKEN", "owner-token-0123456789abcdef"),
        ("FARM_TEMPLATES_DIR", "/usr/share/farm-broker/jobs"),
    ];

    #[test]
    fn reads_minimal_config_with_defaults() {
        let config = Config::from_lookup(env(&BASE)).unwrap();
        assert_eq!(config.listen.port(), 8080);
        assert_eq!(config.nomad_namespace, "default");
        assert_eq!(config.lease_default, Duration::from_mins(30));
        assert_eq!(config.lease_max_total, Duration::from_hours(2));
        assert_eq!(config.allowed_hosts, Vec::<String>::new());
        let debug = format!("{config:?}");
        assert!(!debug.contains("agent-token"), "tokens stay out of logs");
    }

    #[test]
    fn requires_distinct_long_tokens() {
        let mut same = BASE.to_vec();
        same[2] = ("FARM_OWNER_TOKEN", "agent-token-0123456789abcdef");
        Config::from_lookup(env(&same)).unwrap_err();
        let mut short = BASE.to_vec();
        short[1] = ("FARM_AGENT_TOKEN", "short");
        Config::from_lookup(env(&short)).unwrap_err();
        Config::from_lookup(env(&BASE[1..])).expect_err("NOMAD_ADDR is missing");
    }

    #[test]
    fn reads_overrides() {
        let mut pairs = BASE.to_vec();
        pairs.extend([
            ("FARM_LEASE_DEFAULT", "10m"),
            (
                "FARM_ALLOWED_HOSTS",
                "farm.example.com, farm.example.com:8443",
            ),
            ("FARM_RECONCILE_INTERVAL", "500ms"),
        ]);
        let config = Config::from_lookup(env(&pairs)).unwrap();
        assert_eq!(config.lease_default, Duration::from_mins(10));
        assert_eq!(config.reconcile_interval, Duration::from_millis(500));
        assert_eq!(
            config.allowed_hosts,
            ["farm.example.com", "farm.example.com:8443"]
        );
    }

    #[test]
    fn reads_the_schedule_file_or_refuses_to_start() {
        let config = Config::from_lookup(env(&BASE)).unwrap();
        assert!(config.schedule().is_none(), "no file: every node is open");

        let dir = std::env::temp_dir().join(format!("farm-config-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let good = dir.join("schedule.yaml");
        std::fs::write(
            &good,
            "timezone: UTC\nclose_margin: 15m\ngrace: 10m\nnodes:\n  node-a:\n    windows:\n      - { days: mon-fri, from: \"09:00\", to: \"17:00\" }\n",
        )
        .unwrap();
        let bad = dir.join("broken.yaml");
        std::fs::write(&bad, "timezone: UTC\nclose_margin: 15m\ngrace: 10m\nnodes:\n  node-a:\n    windows:\n      - { days: someday, from: \"09:00\", to: \"17:00\" }\n").unwrap();
        let missing = dir.join("missing.yaml");

        let with = |path: &std::path::Path| {
            let path = path.display().to_string();
            let mut pairs: Vec<(&str, String)> =
                BASE.iter().map(|(k, v)| (*k, (*v).to_owned())).collect();
            pairs.push(("FARM_SCHEDULE_FILE", path));
            Config::from_lookup(move |key| {
                pairs
                    .iter()
                    .find(|(name, _)| *name == key)
                    .map(|(_, value)| value.clone())
            })
        };
        let config = with(&good).unwrap();
        assert_eq!(
            config.schedule().map(|s| s.close_margin),
            Some(Duration::from_mins(15))
        );
        let error = with(&bad).unwrap_err().to_string();
        assert!(
            error.contains("FARM_SCHEDULE_FILE") && error.contains("someday"),
            "{error}"
        );
        let error = with(&missing).unwrap_err().to_string();
        assert!(error.contains("cannot read"), "{error}");
        std::fs::remove_dir_all(&dir).unwrap_or_default();
    }

    #[test]
    fn rejects_inconsistent_durations() {
        let mut pairs = BASE.to_vec();
        pairs.push(("FARM_LEASE_MAX", "3h"));
        Config::from_lookup(env(&pairs)).unwrap_err();
    }
}
