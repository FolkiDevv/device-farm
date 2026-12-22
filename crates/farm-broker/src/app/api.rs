//! HTTP surface: the MCP endpoint for agents, the owner API and a health
//! check.
//!
//! - `POST|GET|DELETE /mcp`: MCP (streamable HTTP). Agent or owner token.
//! - `/api/...`: owner operations (node control, force release). Owner
//!   token only; the agent token gets 403.
//! - `GET /healthz`: no token. Answers while the broker is still starting.
//!
//! Until the templates are registered in Nomad, [`gate`] answers instead:
//! 503 with a reason for everything but `/healthz`.

use std::sync::Arc;

use axum::extract::{Path, Query, Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use jiff::Timestamp;
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;
use tower::ServiceExt as _;

use crate::app::broker::{Broker, BrokerError, CloseRequest, StartError, parse_until};
use crate::app::duration::parse_duration;
use crate::app::lease::Reason;
use crate::app::mcp::FarmMcp;

/// Who a request comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Role {
    Agent,
    Owner,
}

#[derive(Debug)]
struct Tokens {
    agent: String,
    owner: String,
}

/// Compares two secrets in time independent of where they differ.
fn same_secret(given: &str, expected: &str) -> bool {
    let (given, expected) = (given.as_bytes(), expected.as_bytes());
    if given.len() != expected.len() {
        return false;
    }
    given
        .iter()
        .zip(expected)
        .fold(0_u8, |acc, (a, b)| acc | (a ^ b))
        == 0
}

fn role(headers: &HeaderMap, tokens: &Tokens) -> Option<Role> {
    let value = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let token = value
        .strip_prefix("Bearer ")
        .or_else(|| value.strip_prefix("bearer "))?
        .trim();
    // Check both so timing does not reveal which one matched.
    let owner = same_secret(token, &tokens.owner);
    let agent = same_secret(token, &tokens.agent);
    if owner {
        Some(Role::Owner)
    } else if agent {
        Some(Role::Agent)
    } else {
        None
    }
}

fn unauthorized() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        [(header::WWW_AUTHENTICATE, "Bearer")],
        Json(json!({ "error": "missing or invalid bearer token" })),
    )
        .into_response()
}

async fn require_agent_or_owner(
    State(tokens): State<Arc<Tokens>>,
    request: Request,
    next: Next,
) -> Response {
    match role(request.headers(), &tokens) {
        Some(_) => next.run(request).await,
        None => unauthorized(),
    }
}

async fn require_owner(
    State(tokens): State<Arc<Tokens>>,
    request: Request,
    next: Next,
) -> Response {
    match role(request.headers(), &tokens) {
        Some(Role::Owner) => next.run(request).await,
        Some(Role::Agent) => (
            StatusCode::FORBIDDEN,
            Json(json!({ "error": "this operation needs the owner token" })),
        )
            .into_response(),
        None => unauthorized(),
    }
}

impl IntoResponse for BrokerError {
    fn into_response(self) -> Response {
        let status = match self {
            Self::Invalid(_) => StatusCode::BAD_REQUEST,
            Self::NotFound(_) => StatusCode::NOT_FOUND,
            Self::Nomad(_) => StatusCode::BAD_GATEWAY,
        };
        (status, Json(json!({ "error": self.to_string() }))).into_response()
    }
}

async fn healthz(State(broker): State<Broker>) -> Response {
    let status = broker.status();
    let code = if broker.is_alive() {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    (
        code,
        Json(json!({
            "state": "ready",
            "reconcile_loop": if broker.is_alive() { "running" } else { "stalled" },
            "nomad_reachable": status.nomad_reachable,
            "updated_at": status.updated_at,
        })),
    )
        .into_response()
}

async fn owner_status(State(broker): State<Broker>) -> Response {
    Json(broker.status()).into_response()
}

async fn owner_metrics(State(broker): State<Broker>) -> Response {
    Json(broker.metrics().await).into_response()
}

#[derive(Debug, Deserialize)]
struct ListQuery {
    holder: Option<String>,
    #[serde(default)]
    include_ended: bool,
}

async fn owner_leases(State(broker): State<Broker>, Query(query): Query<ListQuery>) -> Response {
    Json(broker.list(query.holder.as_deref(), query.include_ended)).into_response()
}

#[derive(Debug, Deserialize)]
struct ReleaseBody {
    lease_id: String,
}

async fn owner_release(State(broker): State<Broker>, Json(body): Json<ReleaseBody>) -> Response {
    match broker.release(&body.lease_id, Reason::StoppedByOwner).await {
        Ok(lease) => Json(lease).into_response(),
        Err(error) => error.into_response(),
    }
}

/// Body of `POST /api/nodes/{name}/close`.
#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct CloseBody {
    /// Close for this long, such as `2h`.
    #[serde(rename = "for")]
    for_: Option<String>,
    /// Close until this RFC 3339 time.
    until: Option<String>,
    reason: Option<String>,
    /// How long running leases may continue, such as `10m`.
    grace: Option<String>,
    /// Keep running leases until their own end.
    keep_leases: bool,
}

async fn owner_close(
    State(broker): State<Broker>,
    Path(name): Path<String>,
    body: Option<Json<CloseBody>>,
) -> Response {
    let body = body.map(|Json(body)| body).unwrap_or_default();
    let request = (|| {
        let until = parse_until(
            body.for_.as_deref(),
            body.until.as_deref(),
            Timestamp::now(),
        )?;
        let grace = body
            .grace
            .as_deref()
            .map(parse_duration)
            .transpose()
            .map_err(BrokerError::Invalid)?;
        Ok::<_, BrokerError>(CloseRequest {
            until,
            reason: body.reason.unwrap_or_default(),
            grace,
            keep_leases: body.keep_leases,
        })
    })();
    let result = match request {
        Ok(request) => broker.close_node(&name, request).await,
        Err(error) => Err(error),
    };
    match result {
        Ok(status) => Json(status).into_response(),
        Err(error) => error.into_response(),
    }
}

/// Body of `POST /api/nodes/{name}/open`.
#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct OpenBody {
    #[serde(rename = "for")]
    for_: Option<String>,
    until: Option<String>,
}

async fn owner_open(
    State(broker): State<Broker>,
    Path(name): Path<String>,
    body: Option<Json<OpenBody>>,
) -> Response {
    let body = body.map(|Json(body)| body).unwrap_or_default();
    let result = match parse_until(
        body.for_.as_deref(),
        body.until.as_deref(),
        Timestamp::now(),
    ) {
        Ok(until) => broker.open_node(&name, until).await,
        Err(error) => Err(error),
    };
    match result {
        Ok(status) => Json(status).into_response(),
        Err(error) => error.into_response(),
    }
}

async fn owner_resume(State(broker): State<Broker>, Path(name): Path<String>) -> Response {
    match broker.resume_node(&name).await {
        Ok(status) => Json(status).into_response(),
        Err(error) => error.into_response(),
    }
}

/// How far the broker has got with starting.
#[derive(Clone, Debug)]
pub(super) enum Phase {
    /// Registering the templates in Nomad; `nomad_down` once an attempt
    /// failed because Nomad could not be reached.
    Starting { nomad_down: bool },
    /// Serving: everything goes to this router.
    Ready(Router),
    /// Startup failed for good; the process is stopping.
    Failed(StartError),
}

/// Seconds a client should wait before trying a starting broker again.
const RETRY_AFTER_SECS: u64 = 5;

/// The router the server listens with from the start. Until the broker is
/// ready it answers `/healthz` itself (the process is alive) and turns every
/// other request away with 503, so a watchdog does not restart a broker that
/// only waits for Nomad.
pub(super) fn gate(phase: watch::Receiver<Phase>) -> Router {
    Router::new().fallback(move |request: Request| {
        let phase = phase.borrow().clone();
        gated(phase, request)
    })
}

async fn gated(phase: Phase, request: Request) -> Response {
    let healthz = request.uri().path() == "/healthz";
    match phase {
        Phase::Ready(router) => match router.oneshot(request).await {
            Ok(response) => response,
            Err(never) => match never {},
        },
        Phase::Starting { nomad_down } if healthz => Json(json!({
            "state": "starting",
            "nomad_reachable": if nomad_down { json!(false) } else { Value::Null },
        }))
        .into_response(),
        Phase::Starting { nomad_down } => {
            let error = if nomad_down {
                "The broker is starting: Nomad is not reachable yet. Try again in a few seconds."
            } else {
                "The broker is starting: it is registering its templates in Nomad. Try again \
                 in a few seconds."
            };
            (
                StatusCode::SERVICE_UNAVAILABLE,
                [(header::RETRY_AFTER, RETRY_AFTER_SECS.to_string())],
                Json(json!({ "error": error })),
            )
                .into_response()
        }
        Phase::Failed(_) if healthz => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "state": "failed" })),
        )
            .into_response(),
        Phase::Failed(_) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": "The broker failed to start; its log says why." })),
        )
            .into_response(),
    }
}

/// Only the static page is public. All farm data comes from the owner API.
async fn dashboard() -> impl IntoResponse {
    (
        [(
            header::CONTENT_SECURITY_POLICY,
            "default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; \
             connect-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'",
        )],
        Html(include_str!("dashboard.example.html")),
    )
}

/// Builds the broker's HTTP router.
pub(super) fn router(
    broker: Broker,
    agent_token: String,
    owner_token: String,
    lease_default: std::time::Duration,
    allowed_hosts: &[String],
    shutdown: CancellationToken,
) -> Router {
    let tokens = Arc::new(Tokens {
        agent: agent_token,
        owner: owner_token,
    });

    let mut mcp_config = StreamableHttpServerConfig::default().with_cancellation_token(shutdown);
    mcp_config = if allowed_hosts.is_empty() {
        mcp_config.disable_allowed_hosts()
    } else {
        mcp_config.with_allowed_hosts(allowed_hosts.iter().cloned())
    };
    let mcp_broker = broker.clone();
    let mcp = StreamableHttpService::new(
        move || Ok(FarmMcp::new(mcp_broker.clone(), lease_default)),
        Arc::new(LocalSessionManager::default()),
        mcp_config,
    );

    let owner = Router::new()
        .route("/status", get(owner_status))
        .route("/metrics", get(owner_metrics))
        .route("/leases", get(owner_leases))
        .route("/leases/release", post(owner_release))
        .route("/nodes/{name}/close", post(owner_close))
        .route("/nodes/{name}/open", post(owner_open))
        .route("/nodes/{name}/resume", post(owner_resume))
        .route_layer(middleware::from_fn_with_state(
            Arc::clone(&tokens),
            require_owner,
        ));

    let agent = Router::new()
        .nest_service("/mcp", mcp)
        .layer(middleware::from_fn_with_state(
            tokens,
            require_agent_or_owner,
        ));

    Router::new()
        .route("/healthz", get(healthz))
        .route("/dashboard", get(dashboard))
        .nest("/api", owner)
        .with_state(broker)
        .merge(agent)
}

#[cfg(test)]
mod tests {
    use axum::http::HeaderValue;

    use super::*;

    fn tokens() -> Tokens {
        Tokens {
            agent: "agent-token-0123456789abcdef".to_owned(),
            owner: "owner-token-0123456789abcdef".to_owned(),
        }
    }

    fn headers(value: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(header::AUTHORIZATION, HeaderValue::from_str(value).unwrap());
        headers
    }

    #[test]
    fn tells_tokens_apart() {
        let tokens = tokens();
        assert_eq!(
            role(&headers("Bearer agent-token-0123456789abcdef"), &tokens),
            Some(Role::Agent)
        );
        assert_eq!(
            role(&headers("Bearer owner-token-0123456789abcdef"), &tokens),
            Some(Role::Owner)
        );
        assert_eq!(
            role(&headers("Bearer agent-token-0123456789abcdeX"), &tokens),
            None
        );
        assert_eq!(
            role(&headers("agent-token-0123456789abcdef"), &tokens),
            None
        );
        assert_eq!(role(&HeaderMap::new(), &tokens), None);
    }

    #[test]
    fn compares_secrets_exactly() {
        assert!(same_secret("abc", "abc"));
        assert!(!same_secret("abc", "abd"));
        assert!(!same_secret("abc", "abcd"));
    }

    /// Sends one request through the gate: its status, its body and whether
    /// it carries `Retry-After`.
    async fn through_gate(phase: Phase, path: &str) -> (StatusCode, Value, bool) {
        let (_keep, phase) = watch::channel(phase);
        let request = Request::builder()
            .method("POST")
            .uri(path)
            .body(axum::body::Body::empty())
            .unwrap();
        let response = gate(phase).oneshot(request).await.unwrap();
        let status = response.status();
        let retry_after = response.headers().contains_key(header::RETRY_AFTER);
        let body = axum::body::to_bytes(response.into_body(), 1 << 16)
            .await
            .unwrap();
        (status, serde_json::from_slice(&body).unwrap(), retry_after)
    }

    #[tokio::test]
    async fn the_gate_answers_health_and_turns_requests_away_until_ready() {
        let starting = Phase::Starting { nomad_down: true };
        let (status, body, _) = through_gate(starting.clone(), "/healthz").await;
        assert_eq!(status, StatusCode::OK, "a starting broker is alive");
        assert_eq!(body["state"], "starting");
        assert_eq!(body["nomad_reachable"], false);
        for path in ["/mcp", "/api/status"] {
            let (status, body, retry_after) = through_gate(starting.clone(), path).await;
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{path}");
            assert!(retry_after, "{path}");
            let error = body["error"].as_str().unwrap();
            assert!(error.contains("Nomad is not reachable"), "{error}");
        }
        let (_, body, _) = through_gate(Phase::Starting { nomad_down: false }, "/mcp").await;
        assert!(
            body["error"].as_str().unwrap().contains("registering"),
            "{body}"
        );

        let failed = Phase::Failed(StartError::Template("bad".to_owned()));
        let (status, body, _) = through_gate(failed.clone(), "/healthz").await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body["state"], "failed");
        let (status, _, _) = through_gate(failed, "/mcp").await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);

        let ready = Router::new().route("/mcp", post(|| async { Json(json!({ "ok": true })) }));
        let (status, body, _) = through_gate(Phase::Ready(ready), "/mcp").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["ok"], true);
    }
}
