//! Axum server with SIGTERM/SIGINT graceful shutdown.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::{
    body::Body,
    extract::{ConnectInfo, State},
    http::{header, HeaderMap, HeaderValue, Request, StatusCode},
    response::{IntoResponse, Response},
    routing::get,
    Json, Router,
};
use thiserror::Error;
use tokio::signal;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use crate::proxy::config::Config;
use crate::proxy::prefix_diff::PrefixTracker;
use crate::proxy::routes::{anthropic, gemini, models, openai};
use crate::proxy::session::SessionLog;

#[derive(Debug, Error)]
pub enum ListenerError {
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("session log: {0}")]
    SessionLog(String),
    #[error("http client: {0}")]
    HttpClient(#[source] reqwest::Error),
}

/// Build the local proxy Axum router with all OpenAI, Anthropic, and Gemini
/// routes mounted.
pub fn build_router(state: anthropic::AppState) -> Router {
    Router::new()
        .route(
            "/v1/messages",
            axum::routing::post(anthropic::post_messages),
        )
        .route(
            "/v1/chat/completions",
            axum::routing::post(openai::post_chat_completions),
        )
        .route("/v1/responses", axum::routing::post(openai::post_responses))
        .route(
            "/v1beta/models/*rest",
            axum::routing::post(gemini::post_models),
        )
        .route("/v1/models", get(models::get_models))
        .route("/health", get(|| async { "ok" }))
        .route("/__tt/status", get(get_status))
        .with_state(state)
}

/// Loopback-only live telemetry endpoint (`GET /__tt/status`).
///
/// Serves a strictly value-free [`crate::proxy::session::ProxyStatusSnapshot`]
/// with `Cache-Control: no-store`, refusing both non-loopback bind addresses
/// and non-loopback peer `ConnectInfo` addresses with `403 Forbidden`.
async fn get_status(State(state): State<anthropic::AppState>, req: Request<Body>) -> Response {
    let mut headers = HeaderMap::new();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));

    let bind_is_loopback = state.config.bind.ip().is_loopback();
    let peer_is_loopback = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .is_none_or(|ConnectInfo(addr)| addr.ip().is_loopback());

    if !bind_is_loopback || !peer_is_loopback {
        return (
            StatusCode::FORBIDDEN,
            headers,
            Json(serde_json::json!({
                "error": "status endpoint is loopback-only"
            })),
        )
            .into_response();
    }

    let snapshot = state.log.status_snapshot(&state.config);
    (StatusCode::OK, headers, Json(snapshot)).into_response()
}

/// A live, already-bound local proxy listener spawned on the Tokio runtime.
///
/// Shared by both long-lived `tt proxy` and one-shot `tt proxy run -- <cmd>`
/// so both modes execute the exact same Axum router, credential policy,
/// budget-enforcement, canonicalization, and telemetry pipeline.
pub struct BoundListener {
    addr: SocketAddr,
    log: Arc<SessionLog>,
    shutdown_tx: Option<oneshot::Sender<()>>,
    handle: JoinHandle<Result<(), ListenerError>>,
}

impl BoundListener {
    /// Actual bound local socket address (resolving ephemeral port `0`).
    #[must_use]
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// Shared in-memory + JSONL session log handle for this listener.
    #[must_use]
    pub fn log(&self) -> &Arc<SessionLog> {
        &self.log
    }

    /// Trigger graceful shutdown and wait for the listener task to drain.
    pub async fn shutdown(mut self) -> Result<(), ListenerError> {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        match self.handle.await {
            Ok(result) => result,
            Err(join_err) => Err(ListenerError::Io(std::io::Error::other(format!(
                "proxy listener task failed: {join_err}"
            )))),
        }
    }

    /// Trigger graceful shutdown and wait up to `timeout` for active
    /// connections to drain before aborting any lingering sockets.
    pub async fn shutdown_with_timeout(mut self, timeout: Duration) -> Result<(), ListenerError> {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        match tokio::time::timeout(timeout, &mut self.handle).await {
            Ok(Ok(result)) => result,
            Ok(Err(join_err)) => Err(ListenerError::Io(std::io::Error::other(format!(
                "proxy listener task failed: {join_err}"
            )))),
            Err(_) => {
                self.handle.abort();
                Ok(())
            }
        }
    }
}

/// Bind `config.bind` (including ephemeral `127.0.0.1:0`), initialize the
/// session log, and spawn the Axum proxy listener in the background.
pub async fn spawn_bound(mut config: Config) -> Result<BoundListener, ListenerError> {
    let log = SessionLog::new_with_trace_out(&config.session_log_dir, config.trace_out.clone())
        .map_err(|e| ListenerError::SessionLog(e.to_string()))?;
    let log = Arc::new(log);
    let http = build_http_client()?;

    let listener = tokio::net::TcpListener::bind(config.bind).await?;
    let listen_addr = listener.local_addr()?;
    config.bind = listen_addr;

    let state = anthropic::AppState {
        config: Arc::new(config),
        http,
        log: log.clone(),
        prefix_tracker: Arc::new(Mutex::new(PrefixTracker::new())),
    };

    let app = build_router(state);
    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();

    let handle = tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(async move {
            let _ = shutdown_rx.await;
        })
        .await
        .map_err(ListenerError::Io)
    });

    Ok(BoundListener {
        addr: listen_addr,
        log,
        shutdown_tx: Some(shutdown_tx),
        handle,
    })
}

pub async fn run(config: Config) -> Result<(), ListenerError> {
    let no_tui = config.no_tui;
    let session_budget_usd = config.session_budget_usd;
    let hud = crate::proxy::tui::HudConfig::from_config(&config);

    let bound = spawn_bound(config.clone()).await?;
    let listen_addr = bound.addr();
    let log = bound.log().clone();
    tracing::info!(addr = %listen_addr, "tt proxy listening");

    if !no_tui {
        crate::proxy::tui::print_startup_banner(listen_addr, &config, log.path(), hud);
    }

    wait_for_shutdown_signal().await;
    let result = bound.shutdown_with_timeout(Duration::from_secs(2)).await;
    if !no_tui {
        crate::proxy::tui::print_summary(&log.snapshot(), log.path(), session_budget_usd);
    }
    result
}

/// Model API redirects are unnecessary and unsafe for a credential-forwarding
/// proxy: an `x-api-key` header is not a standard redirect-sensitive header.
/// Refusing redirects keeps the validated upstream origin as the only recipient.
fn build_http_client() -> Result<reqwest::Client, ListenerError> {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(ListenerError::HttpClient)
}

async fn wait_for_shutdown_signal() {
    let ctrl_c = async {
        let _ = signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let term = async {
        signal::unix::signal(signal::unix::SignalKind::terminate())
            .expect("install SIGTERM handler")
            .recv()
            .await;
    };
    #[cfg(not(unix))]
    let term = std::future::pending::<()>();

    tokio::select! { _ = ctrl_c => {}, _ = term => {} }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proxy::forward;
    use axum::http::HeaderMap;
    use httpmock::prelude::*;

    #[tokio::test]
    async fn proxy_client_does_not_follow_credential_bearing_redirects() {
        let target = MockServer::start_async().await;
        let target_request = target
            .mock_async(|when, then| {
                when.method(POST)
                    .path("/capture")
                    .header("x-api-key", "provider-secret");
                then.status(200);
            })
            .await;

        let origin = MockServer::start_async().await;
        let redirect = origin
            .mock_async(|when, then| {
                when.method(POST).path("/v1/messages");
                then.status(307)
                    .header("location", format!("{}/capture", target.base_url()));
            })
            .await;

        let mut headers = HeaderMap::new();
        headers.insert("x-api-key", "provider-secret".parse().unwrap());
        let response = forward::forward_post(
            &build_http_client().unwrap(),
            &format!("{}/v1/messages", origin.base_url()),
            headers,
            bytes::Bytes::new(),
        )
        .await
        .unwrap();

        assert_eq!(response.status, 307);
        redirect.assert_calls(1);
        target_request.assert_calls(0);
    }

    fn make_status_state(bind_ip: std::net::IpAddr) -> (anthropic::AppState, tempfile::TempDir) {
        use crate::proxy::config::Mode;
        use crate::proxy::session::{LogLine, RequestDeltaEstimate};

        let dir = tempfile::tempdir().unwrap();
        let log = Arc::new(SessionLog::new(dir.path()).unwrap());
        log.append(&LogLine {
            timestamp: "2026-12-19T00:00:00Z".into(),
            mode: "bypass",
            route: "POST /v1/messages",
            model: Some("claude-sonnet-4-6"),
            input_tokens: Some(10_000),
            output_tokens: Some(250),
            cost_usd: Some(0.42),
            preview_cost_usd: None,
            cache_layer: None,
            suggested_route: None,
            suggested_savings_usd: None,
            realized_savings_usd: None,
            request_delta_estimate: RequestDeltaEstimate::Unmeasured,
            trace_id: None,
            provider_cache_read_tokens: Some(9_100),
            provider_cache_write_tokens: Some(900),
            provider_cache_status: Some("hit-and-write"),
            provider_cache_saved_usd: Some(0.18),
            cache_write_surcharge_usd: None,
            cache_miss_cause: Some("system_volatile_line".into()),
            first_divergent_section: Some("system".into()),
            canonicalized_tools: None,
            budget_rejected: None,
        })
        .unwrap();
        log.record_prefix_diff(
            "system_volatile_line · block[0] @ byte 142".into(),
            Some("- PRIVATE_PROMPT_SECRET\n+ PRIVATE_PROMPT_SECRET_2".into()),
        );

        let cfg = Config::build(
            31415,
            bind_ip,
            Mode::Bypass,
            Some("tt_live_secret_must_never_leak".into()),
            true,
            true,
            Some(dir.path().to_path_buf()),
        )
        .with_session_budget_usd(Some(5.0));

        (
            anthropic::AppState {
                config: Arc::new(cfg),
                http: reqwest::Client::new(),
                log,
                prefix_tracker: Arc::new(Mutex::new(PrefixTracker::new())),
            },
            dir,
        )
    }

    #[tokio::test]
    async fn status_endpoint_returns_value_free_snapshot_on_loopback() {
        use crate::proxy::session::ProxyStatusSnapshot;
        use std::net::{IpAddr, Ipv4Addr};

        let (state, _dir) = make_status_state(IpAddr::V4(Ipv4Addr::LOCALHOST));
        let app = build_router(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let _ = axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await;
        });

        let resp = reqwest::Client::builder()
            .no_proxy()
            .build()
            .unwrap()
            .get(format!("http://{addr}/__tt/status"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        assert_eq!(
            resp.headers()
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-store")
        );

        let body_text = resp.text().await.unwrap();
        assert!(!body_text.contains("PRIVATE_PROMPT_SECRET"));
        assert!(!body_text.contains("tt_live_secret_must_never_leak"));
        assert!(!body_text.contains("last_prefix_diff_snippet"));

        let snap: ProxyStatusSnapshot = serde_json::from_str(&body_text).unwrap();
        assert!(snap.running);
        assert_eq!(snap.mode, "bypass");
        assert_eq!(snap.requests, 1);
        assert!((snap.total_cost_usd - 0.42).abs() < 1e-12);
        assert_eq!(snap.session_budget_usd, Some(5.0));
        assert_eq!(snap.top_miss_cause.as_deref(), Some("system_volatile_line"));
        assert_eq!(
            snap.last_prefix_diff_summary.as_deref(),
            Some("system_volatile_line · block[0] @ byte 142")
        );

        handle.abort();
    }

    #[tokio::test]
    async fn status_endpoint_rejects_non_loopback_bind_and_non_loopback_peer_with_403() {
        use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

        // 1. Non-loopback bind (0.0.0.0) fails closed with 403 even without ConnectInfo.
        let (non_loopback_bind, _dir1) = make_status_state(IpAddr::V4(Ipv4Addr::UNSPECIFIED));
        let req = Request::builder()
            .uri("/__tt/status")
            .body(Body::empty())
            .unwrap();
        let resp = get_status(State(non_loopback_bind), req).await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        assert_eq!(
            resp.headers()
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-store")
        );
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json["error"], "status endpoint is loopback-only");

        // 2. Loopback bind + non-loopback peer ConnectInfo fails closed with 403.
        let (loopback_bind, _dir2) = make_status_state(IpAddr::V4(Ipv4Addr::LOCALHOST));
        let mut remote_peer_req = Request::builder()
            .uri("/__tt/status")
            .body(Body::empty())
            .unwrap();
        remote_peer_req
            .extensions_mut()
            .insert(ConnectInfo(SocketAddr::new(
                IpAddr::V4(Ipv4Addr::new(192, 168, 1, 50)),
                54321,
            )));
        let resp2 = get_status(State(loopback_bind.clone()), remote_peer_req).await;
        assert_eq!(resp2.status(), StatusCode::FORBIDDEN);
        assert_eq!(
            resp2
                .headers()
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-store")
        );
        let bytes2 = axum::body::to_bytes(resp2.into_body(), usize::MAX)
            .await
            .unwrap();
        let json2: serde_json::Value = serde_json::from_slice(&bytes2).unwrap();
        assert_eq!(json2["error"], "status endpoint is loopback-only");

        // 3. Loopback bind + IPv6 loopback peer ConnectInfo succeeds with 200.
        let mut v6_peer_req = Request::builder()
            .uri("/__tt/status")
            .body(Body::empty())
            .unwrap();
        v6_peer_req
            .extensions_mut()
            .insert(ConnectInfo(SocketAddr::new(
                IpAddr::V6(Ipv6Addr::LOCALHOST),
                54321,
            )));
        let resp3 = get_status(State(loopback_bind.clone()), v6_peer_req).await;
        assert_eq!(resp3.status(), StatusCode::OK);

        // 4. Loopback bind + missing ConnectInfo (oneshot tests) succeeds with 200.
        let no_ci_req = Request::builder()
            .uri("/__tt/status")
            .body(Body::empty())
            .unwrap();
        let resp4 = get_status(State(loopback_bind), no_ci_req).await;
        assert_eq!(resp4.status(), StatusCode::OK);
    }
}
