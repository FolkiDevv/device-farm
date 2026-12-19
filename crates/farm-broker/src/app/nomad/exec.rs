//! `nomad alloc exec` over the HTTP API's WebSocket endpoint.
//!
//! The protocol is a stream of JSON frames: the client sends stdin frames,
//! Nomad sends `stdout`/`stderr` frames with base64 data and finally an
//! `exited` frame with the exit code.

use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use futures_util::{SinkExt as _, StreamExt as _};
use reqwest::Url;
use serde::Deserialize;
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::{Message, Utf8Bytes};

use super::{ExecOutput, NomadError};

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Frame {
    stdout: Option<Data>,
    exited: bool,
    result: Option<ExitResult>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Data {
    data: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct ExitResult {
    exit_code: i64,
}

/// The largest stdout the broker keeps from a readiness command.
const MAX_STDOUT: usize = 64 * 1024;

pub(super) async fn run(
    mut url: Url,
    token: Option<&str>,
    alloc_id: &str,
    timeout: Duration,
) -> Result<ExecOutput, NomadError> {
    let fail = |message: String| NomadError::Exec {
        alloc: alloc_id.to_owned(),
        message,
    };
    let scheme = if url.scheme() == "https" { "wss" } else { "ws" };
    url.set_scheme(scheme)
        .map_err(|()| fail(format!("cannot use scheme {scheme}")))?;
    let mut request = url
        .as_str()
        .into_client_request()
        .map_err(|error| fail(error.to_string()))?;
    if let Some(token) = token {
        let value = HeaderValue::from_str(token).map_err(|error| fail(error.to_string()))?;
        request.headers_mut().insert("X-Nomad-Token", value);
    }

    let session = async {
        let (mut socket, _) = tokio_tungstenite::connect_async(request)
            .await
            .map_err(|error| fail(error.to_string()))?;
        // The command reads nothing: close its stdin right away.
        socket
            .send(Message::Text(Utf8Bytes::from_static(
                r#"{"stdin":{"close":true}}"#,
            )))
            .await
            .map_err(|error| fail(error.to_string()))?;
        let mut stdout = Vec::new();
        while let Some(message) = socket.next().await {
            let message = message.map_err(|error| fail(error.to_string()))?;
            let text = match message {
                Message::Text(text) => text,
                Message::Close(frame) => {
                    let reason = frame.map(|frame| frame.reason.to_string());
                    return Err(fail(format!(
                        "connection closed before the command exited: {}",
                        reason.unwrap_or_default()
                    )));
                }
                _ => continue,
            };
            if let Some(output) = handle_frame(&text, &mut stdout).map_err(fail)? {
                return Ok(output);
            }
        }
        Err(fail(
            "connection ended before the command exited".to_owned(),
        ))
    };
    tokio::time::timeout(timeout, session)
        .await
        .map_err(|_elapsed| fail(format!("no answer within {}s", timeout.as_secs())))?
}

/// Folds one frame into the collected stdout; returns the result once the
/// command has exited.
fn handle_frame(text: &str, stdout: &mut Vec<u8>) -> Result<Option<ExecOutput>, String> {
    let frame: Frame =
        serde_json::from_str(text).map_err(|error| format!("bad exec frame: {error}"))?;
    if let Some(data) = frame.stdout.and_then(|data| data.data) {
        let bytes = BASE64
            .decode(data)
            .map_err(|error| format!("bad exec output: {error}"))?;
        let room = MAX_STDOUT.saturating_sub(stdout.len());
        stdout.extend(bytes.into_iter().take(room));
    }
    if frame.exited {
        let exit_code = frame.result.map_or(0, |result| result.exit_code);
        return Ok(Some(ExecOutput {
            exit_code,
            stdout: String::from_utf8_lossy(stdout).into_owned(),
        }));
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collects_stdout_until_exit() {
        let mut stdout = Vec::new();
        let first = handle_frame(r#"{"stdout":{"data":"MQ=="}}"#, &mut stdout).unwrap();
        assert_eq!(first, None);
        let second = handle_frame(r#"{"stderr":{"data":"eA=="}}"#, &mut stdout).unwrap();
        assert_eq!(second, None);
        let last = handle_frame(r#"{"exited":true,"result":{"exit_code":0}}"#, &mut stdout)
            .unwrap()
            .unwrap();
        assert_eq!(
            last,
            ExecOutput {
                exit_code: 0,
                stdout: "1".to_owned()
            }
        );
    }

    #[test]
    fn reports_exit_code() {
        let mut stdout = Vec::new();
        let last = handle_frame(r#"{"exited":true,"result":{"exit_code":3}}"#, &mut stdout)
            .unwrap()
            .unwrap();
        assert_eq!(last.exit_code, 3);
    }

    #[test]
    fn rejects_garbage() {
        let mut stdout = Vec::new();
        handle_frame("not json", &mut stdout).unwrap_err();
    }
}
