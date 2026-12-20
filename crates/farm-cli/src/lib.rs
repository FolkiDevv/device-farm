//! The owner's side of the device farm: a client for the broker's owner API
//! (`/api`) and the pieces of the `farm` command built on it.
//!
//! The binary lives in `main.rs`; this library holds what tests reuse: the
//! HTTP client, time parsing and the node table.

use std::fmt::Write as _;
use std::time::Duration;

use jiff::civil::{DateTime, Time};
use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp, Unit};
use reqwest::{StatusCode, Url};
use serde::Deserialize;
use serde_json::{Value, json};

/// How long one request to the broker may take.
const TIMEOUT: Duration = Duration::from_secs(30);

/// A failed request to the broker.
#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    /// The broker answered 401: no token or a wrong one.
    #[error("the broker rejected the token (401): check FARM_OWNER_TOKEN")]
    Unauthorized,
    /// The broker answered 403: a valid token that is not the owner's.
    #[error("the broker refused (403): {0}; FARM_OWNER_TOKEN must hold the owner token")]
    Forbidden(String),
    /// Any other error answer, with the broker's message.
    #[error("the broker answered {status}: {message}")]
    Api {
        /// HTTP status.
        status: u16,
        /// The broker's error message.
        message: String,
    },
    /// The broker could not be reached or answered something unreadable.
    #[error("cannot talk to the broker: {0}")]
    Http(#[from] reqwest::Error),
    /// A request could not be built.
    #[error("{0}")]
    Invalid(String),
}

/// How to pause a node.
#[derive(Clone, Debug, Default)]
pub struct Pause {
    /// Pause for this long, such as `2h` (the broker parses it).
    pub for_: Option<String>,
    /// Pause until this moment.
    pub until: Option<Timestamp>,
    /// Why, shown to agents.
    pub reason: Option<String>,
    /// How long running devices may continue, such as `10m`.
    pub grace: Option<String>,
    /// Leave running devices alone.
    pub keep_leases: bool,
}

/// When an opening outside the schedule ends.
#[derive(Clone, Debug)]
pub enum OpenUntil {
    /// For this long from now, such as `3h`.
    For(String),
    /// Until this moment.
    Until(Timestamp),
}

/// A client for the broker's owner API.
#[derive(Clone, Debug)]
pub struct Client {
    base: Url,
    token: String,
    http: reqwest::Client,
}

#[derive(Deserialize)]
struct ErrorBody {
    error: String,
}

impl Client {
    /// A client for the broker at `base` (such as
    /// `https://farm.example.com`) using `token`.
    ///
    /// # Errors
    ///
    /// When `base` is not an http(s) URL or the HTTP client cannot be built.
    pub fn new(base: &str, token: &str) -> Result<Self, ClientError> {
        Self::with_roots(base, token, None)
    }

    /// Like [`Client::new`], and also trusts the CA certificates in
    /// `ca_pem` (PEM), on top of the system's: for a broker whose
    /// certificate comes from a private CA.
    ///
    /// # Errors
    ///
    /// When `base` is not an http(s) URL, `ca_pem` holds no readable
    /// certificate, or the HTTP client cannot be built.
    pub fn with_roots(base: &str, token: &str, ca_pem: Option<&[u8]>) -> Result<Self, ClientError> {
        let mut base = Url::parse(base.trim())
            .map_err(|error| ClientError::Invalid(format!("broker URL {base:?}: {error}")))?;
        if !matches!(base.scheme(), "http" | "https") {
            return Err(ClientError::Invalid(format!(
                "broker URL {base} must start with http:// or https://"
            )));
        }
        if !base.path().ends_with('/') {
            let path = format!("{}/", base.path());
            base.set_path(&path);
        }
        let mut builder = reqwest::Client::builder().timeout(TIMEOUT);
        if let Some(pem) = ca_pem {
            let certs = reqwest::Certificate::from_pem_bundle(pem)
                .map_err(|error| ClientError::Invalid(format!("CA certificates: {error}")))?;
            if certs.is_empty() {
                return Err(ClientError::Invalid(
                    "CA certificates: no PEM certificate found".to_owned(),
                ));
            }
            builder = builder.tls_certs_merge(certs);
        }
        let http = builder.build()?;
        Ok(Self {
            base,
            token: token.trim().to_owned(),
            http,
        })
    }

    fn url(&self, path: &str) -> Result<Url, ClientError> {
        self.base
            .join(path)
            .map_err(|error| ClientError::Invalid(format!("{path}: {error}")))
    }

    fn node_url(&self, node: &str, action: &str) -> Result<Url, ClientError> {
        let mut url = self.url("api/nodes/")?;
        url.path_segments_mut()
            .map_err(|()| ClientError::Invalid("the broker URL cannot hold a path".to_owned()))?
            .pop_if_empty()
            .push(node)
            .push(action);
        Ok(url)
    }

    async fn send(&self, request: reqwest::RequestBuilder) -> Result<Value, ClientError> {
        let response = request.bearer_auth(&self.token).send().await?;
        let status = response.status();
        if status.is_success() {
            return Ok(response.json().await?);
        }
        let message = response
            .json::<ErrorBody>()
            .await
            .map_or_else(|_| status.to_string(), |body| body.error);
        Err(match status {
            StatusCode::UNAUTHORIZED => ClientError::Unauthorized,
            StatusCode::FORBIDDEN => ClientError::Forbidden(message),
            _ => ClientError::Api {
                status: status.as_u16(),
                message,
            },
        })
    }

    /// The farm's status (`GET /api/status`), the same as `farm_status`.
    ///
    /// # Errors
    ///
    /// See [`ClientError`].
    pub async fn status(&self) -> Result<Value, ClientError> {
        self.send(self.http.get(self.url("api/status")?)).await
    }

    /// Closes a node for a while (`POST /api/nodes/{node}/close`).
    ///
    /// # Errors
    ///
    /// See [`ClientError`].
    pub async fn pause(&self, node: &str, pause: &Pause) -> Result<Value, ClientError> {
        let mut body = json!({ "keep_leases": pause.keep_leases });
        if let Some(for_) = &pause.for_ {
            body["for"] = json!(for_);
        }
        if let Some(until) = pause.until {
            body["until"] = json!(until.to_string());
        }
        if let Some(reason) = &pause.reason {
            body["reason"] = json!(reason);
        }
        if let Some(grace) = &pause.grace {
            body["grace"] = json!(grace);
        }
        let url = self.node_url(node, "close")?;
        self.send(self.http.post(url).json(&body)).await
    }

    /// Opens a node outside its schedule until a time
    /// (`POST /api/nodes/{node}/open`).
    ///
    /// # Errors
    ///
    /// See [`ClientError`].
    pub async fn open(&self, node: &str, until: &OpenUntil) -> Result<Value, ClientError> {
        let body = match until {
            OpenUntil::For(duration) => json!({ "for": duration }),
            OpenUntil::Until(at) => json!({ "until": at.to_string() }),
        };
        let url = self.node_url(node, "open")?;
        self.send(self.http.post(url).json(&body)).await
    }

    /// Drops a node's manual override so it follows its schedule again
    /// (`POST /api/nodes/{node}/resume`).
    ///
    /// # Errors
    ///
    /// See [`ClientError`].
    pub async fn resume(&self, node: &str) -> Result<Value, ClientError> {
        let url = self.node_url(node, "resume")?;
        self.send(self.http.post(url).json(&json!({}))).await
    }
}

/// Parses a moment the owner types: RFC 3339 (`2026-05-01T23:00:00Z`), a
/// local date and time (`2026-05-01 23:00`) or a local time of day (`23:00`,
/// the next time the clock shows it), all in `tz`.
///
/// # Errors
///
/// When the text is none of those or names a moment that has passed.
pub fn parse_time(raw: &str, now: Timestamp, tz: &TimeZone) -> Result<Timestamp, String> {
    let raw = raw.trim();
    let at = if let Ok(at) = raw.parse::<Timestamp>() {
        at
    } else if let Ok(datetime) = raw.replacen(' ', "T", 1).parse::<DateTime>() {
        tz.to_timestamp(datetime)
            .map_err(|error| format!("{raw:?}: {error}"))?
    } else if let Ok(time) = raw.parse::<Time>() {
        let today = now.to_zoned_datetime(tz.clone()).date();
        let mut at = tz
            .to_timestamp(today.to_datetime(time))
            .map_err(|error| format!("{raw:?}: {error}"))?;
        if at <= now {
            let tomorrow = today
                .tomorrow()
                .map_err(|error| format!("{raw:?}: {error}"))?;
            at = tz
                .to_timestamp(tomorrow.to_datetime(time))
                .map_err(|error| format!("{raw:?}: {error}"))?;
        }
        at
    } else {
        return Err(format!(
            "cannot read {raw:?} as a time: use 23:00, 2026-05-01 23:00 or RFC 3339"
        ));
    };
    if at <= now {
        return Err(format!("{raw:?} has already passed"));
    }
    Ok(at)
}

/// `in 2h 5m` or `5m ago`, rounded to minutes.
fn relative(at: Timestamp, now: Timestamp) -> String {
    let span = at.duration_since(now);
    let minutes = span.abs().as_secs().saturating_add(59) / 60;
    let text = match (minutes / (24 * 60), minutes / 60 % 24, minutes % 60) {
        (0, 0, m) => format!("{m}m"),
        (0, h, 0) => format!("{h}h"),
        (0, h, m) => format!("{h}h {m}m"),
        (d, 0, _) => format!("{d}d"),
        (d, h, _) => format!("{d}d {h}h"),
    };
    if span.is_negative() {
        format!("{text} ago")
    } else {
        format!("in {text}")
    }
}

/// A moment for the table: weekday, date and time in `tz`, plus how far
/// away it is.
fn moment(value: &Value, now: Timestamp, tz: &TimeZone) -> Option<String> {
    let at: Timestamp = value.as_str()?.parse().ok()?;
    let local = at.to_zoned_datetime(tz.clone()).round(Unit::Minute).ok()?;
    Some(format!(
        "{} ({})",
        local.strftime("%a %Y-%m-%d %H:%M"),
        relative(at, now)
    ))
}

/// Renders the nodes of a status reply as a table. With `only`, just that
/// node.
#[must_use]
pub fn render_nodes(status: &Value, only: Option<&str>, now: Timestamp, tz: &TimeZone) -> String {
    let headers = [
        "NODE",
        "UP",
        "STATE",
        "BY",
        "NEXT CHANGE",
        "DEVICES",
        "NOTE",
    ];
    let mut rows: Vec<[String; 7]> = Vec::new();
    for node in status["nodes"].as_array().into_iter().flatten() {
        let name = node["name"].as_str().unwrap_or_default();
        if only.is_some_and(|only| only != name) {
            continue;
        }
        let text = |key: &str| node[key].as_str().unwrap_or("-").to_owned();
        let mut note = node["closed_reason"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        if let Some(at) = moment(&node["leases_end_at"], now, tz) {
            if !note.is_empty() {
                note.push_str("; ");
            }
            write!(note, "running devices end {at}").unwrap_or_default();
        }
        rows.push([
            name.to_owned(),
            if node["up"] == true { "yes" } else { "no" }.to_owned(),
            text("state"),
            text("control"),
            moment(&node["next_change_at"], now, tz).unwrap_or_else(|| "-".to_owned()),
            node["devices"].as_u64().unwrap_or(0).to_string(),
            note,
        ]);
    }
    let mut widths = headers.map(str::len);
    for row in &rows {
        for (width, cell) in widths.iter_mut().zip(row) {
            *width = (*width).max(cell.chars().count());
        }
    }
    let mut out = String::new();
    let mut line = |cells: &[&str]| {
        let mut text = String::new();
        for (cell, width) in cells.iter().zip(widths) {
            write!(text, "{cell:<width$}  ").unwrap_or_default();
        }
        out.push_str(text.trim_end());
        out.push('\n');
    };
    line(&headers);
    for row in &rows {
        line(&row.each_ref().map(String::as_str));
    }
    if status["nomad_reachable"] == false {
        out.push_str("(the broker cannot reach Nomad right now; this may be stale)\n");
    }
    for warning in status["warnings"].as_array().into_iter().flatten() {
        if let Some(warning) = warning.as_str() {
            writeln!(out, "warning: {warning}").unwrap_or_default();
        }
    }
    out
}

/// A duration as the broker reads it, checked here so typos fail before a
/// request: `30m`, `2h`, `1h 30m` or ISO 8601.
///
/// # Errors
///
/// When the text is not a positive duration.
pub fn check_duration(raw: &str) -> Result<String, String> {
    let duration: SignedDuration = raw
        .trim()
        .parse()
        .map_err(|error| format!("invalid duration {raw:?}: {error}"))?;
    if duration.is_negative() {
        return Err(format!("duration {raw:?} is negative"));
    }
    Ok(raw.trim().to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tz() -> TimeZone {
        TimeZone::get("Europe/Berlin").unwrap()
    }

    fn now() -> Timestamp {
        // 2026-01-07 12:00 in Berlin (a Wednesday).
        "2026-01-07T11:00:00Z".parse().unwrap()
    }

    #[test]
    fn reads_times_of_day_dates_and_instants() {
        assert_eq!(
            parse_time("23:00", now(), &tz()).unwrap(),
            "2026-01-07T22:00:00Z".parse::<Timestamp>().unwrap()
        );
        assert_eq!(
            parse_time("09:00", now(), &tz()).unwrap(),
            "2026-01-08T08:00:00Z".parse::<Timestamp>().unwrap(),
            "a time already passed today means tomorrow"
        );
        assert_eq!(
            parse_time("2026-01-09 18:30", now(), &tz()).unwrap(),
            "2026-01-09T17:30:00Z".parse::<Timestamp>().unwrap()
        );
        assert_eq!(
            parse_time("2026-01-09T18:30:00+01:00", now(), &tz()).unwrap(),
            "2026-01-09T17:30:00Z".parse::<Timestamp>().unwrap()
        );
        parse_time("2026-01-01 10:00", now(), &tz()).unwrap_err();
        parse_time("tonight", now(), &tz()).unwrap_err();
    }

    #[test]
    fn checks_durations() {
        assert_eq!(check_duration(" 2h ").unwrap(), "2h");
        check_duration("-1h").unwrap_err();
        check_duration("soon").unwrap_err();
    }

    #[test]
    fn relative_times() {
        let at = |m: i64| now() + SignedDuration::from_mins(m);
        assert_eq!(relative(at(5), now()), "in 5m");
        assert_eq!(relative(at(120), now()), "in 2h");
        assert_eq!(relative(at(125), now()), "in 2h 5m");
        assert_eq!(relative(at(3 * 24 * 60 + 60), now()), "in 3d 1h");
        assert_eq!(relative(at(-10), now()), "10m ago");
    }

    #[test]
    fn renders_a_node_table() {
        let status = json!({
            "nomad_reachable": true,
            "nodes": [
                {
                    "name": "node-a", "up": true, "state": "open", "control": "schedule",
                    "next_change_at": "2026-01-07T17:45:00Z", "devices": 2,
                },
                {
                    "name": "node-b", "up": false, "state": "closed", "control": "manual",
                    "closed_reason": "closed by the owner: maintenance",
                    "next_change_at": "2026-01-07T13:00:00Z",
                    "leases_end_at": "2026-01-07T11:10:00Z", "devices": 0,
                },
            ],
        });
        let table = render_nodes(&status, None, now(), &tz());
        let lines: Vec<&str> = table.lines().collect();
        assert_eq!(lines.len(), 3, "{table}");
        assert!(lines[0].starts_with("NODE"), "{table}");
        assert!(
            lines[1].contains("Wed 2026-01-07 18:45 (in 6h 45m)"),
            "{table}"
        );
        assert!(
            lines[2].contains("maintenance; running devices end"),
            "{table}"
        );
        let one = render_nodes(&status, Some("node-b"), now(), &tz());
        assert_eq!(one.lines().count(), 2, "{one}");

        let mut warned = status;
        warned["warnings"] =
            json!(["the schedule file names node \"node-x\", which Nomad does not know"]);
        let table = render_nodes(&warned, None, now(), &tz());
        assert!(
            table.ends_with(
                "warning: the schedule file names node \"node-x\", which Nomad does not know\n"
            ),
            "{table}"
        );
    }

    #[test]
    fn builds_node_urls() {
        let client = Client::new("https://farm.example.com/base", "t").unwrap();
        assert_eq!(
            client.node_url("node a/b", "close").unwrap().as_str(),
            "https://farm.example.com/base/api/nodes/node%20a%2Fb/close"
        );
        Client::new("farm.example.com", "t").unwrap_err();
    }

    /// A self-signed CA made for this test only; no key exists anywhere.
    const TEST_CA: &str = "-----BEGIN CERTIFICATE-----
MIIBbDCCARKgAwIBAgIUT1fd/cOk4mjuFogRyF1RnMTzsbEwCgYIKoZIzj0EAwIw
GzEZMBcGA1UEAwwQZmFybS1jbGkgdGVzdCBDQTAgFw0yNjEyMjAwNjA3MDBaGA8y
MTI2MTEyNjA2MDcwMFowGzEZMBcGA1UEAwwQZmFybS1jbGkgdGVzdCBDQTBZMBMG
ByqGSM49AgEGCCqGSM49AwEHA0IABAknt2gH515NdDc2R5ZXFVBYt3sac1Ta9sKt
0vO7LpdE/euJXmDcjdHi5bhsw5+RC2KFxrhjB0RRlpvPuXF8lqGjMjAwMB0GA1Ud
DgQWBBQHk2kFLYC3iurBZG5d1xToxVy8/DAPBgNVHRMBAf8EBTADAQH/MAoGCCqG
SM49BAMCA0gAMEUCIQCcIrLlC0IHtyxqATz766NTYM2Zpch9xmRJrISxKYktUAIg
bucNc1NPU1GbwMs3rr/PH0DKkCKWbLpjeSfYKPWwP1A=
-----END CERTIFICATE-----
";

    #[test]
    fn trusts_an_extra_ca_from_pem() {
        Client::with_roots("https://farm.example.com", "t", Some(TEST_CA.as_bytes())).unwrap();
        let error = Client::with_roots("https://farm.example.com", "t", Some(b"not a certificate"))
            .unwrap_err();
        assert!(error.to_string().contains("no PEM certificate"), "{error}");
    }
}
