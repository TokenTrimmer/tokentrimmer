//! POST /v1/messages — accept Anthropic native, forward per mode.
//!
//! The hosted gateway now exposes an Anthropic-native `/v1/messages` ingress
//! that multiplexes through the SAME routing/cache/failover pipeline as
//! `/v1/chat/completions` (see `tt-core`'s `routes::messages` → `chat::handler`).
//! So in Gateway and Hybrid mode we forward `/v1/messages` to the GATEWAY — just
//! like the OpenAI-wire route — so Anthropic-wire clients (Claude Code, Cursor)
//! actually get caching + routing + failover, not logging-only. Only Bypass mode
//! (no gateway) forwards direct to the Anthropic upstream.

use std::sync::{Arc, Mutex};

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{header, HeaderMap, HeaderValue};
use axum::response::{IntoResponse, Response};

use crate::proxy::canonicalize::{self, ToolRoute, CANONICALIZED_TOOLS_HEADER};
use crate::proxy::config::{Config, ForwardTarget};
use crate::proxy::forward;
use crate::proxy::prefix_diff::{self, PrefixTracker, RouteKind};
use crate::proxy::preview;
use crate::proxy::routes::{check_session_budget, mode_str, observe_or_log_response};
use crate::proxy::session::SessionLog;
use crate::proxy::stream_observe;

#[derive(Clone)]
pub struct AppState {
    pub config: Arc<Config>,
    pub http: reqwest::Client,
    pub log: Arc<SessionLog>,
    pub prefix_tracker: Arc<Mutex<PrefixTracker>>,
}

pub async fn post_messages(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Some(rejected) = check_session_budget(&state) {
        return rejected;
    }
    let upstream = upstream_url(&state.config, "/v1/messages");
    let mut headers = match forward::prepare_forward_headers(
        state.config.mode,
        headers,
        state.config.tt_api_key.as_deref(),
    ) {
        Ok(headers) => headers,
        Err(error) => {
            tracing::error!(%error, "proxy credential contract failed closed");
            return axum::http::StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    let canon = canonicalize::maybe_canonicalize_tools(
        state.config.canonicalize_tools,
        ToolRoute::AnthropicMessages,
        body,
    );
    let body = canon.body;
    if canon.changed {
        headers.remove(header::CONTENT_LENGTH);
    }
    let request_model = stream_observe::extract_request_model(&body);
    let prefix_snapshot = prefix_diff::extract_prefix_snapshot(RouteKind::AnthropicMessages, &body);
    // Best-effort cost preview. Bounded by PREVIEW_TIMEOUT_MS (500 ms) so we
    // never delay the user request by more than that even when the gateway
    // is slow. Failure → None → no header injection.
    let preview_headers = preview::fetch(&state.http, &state.config, &body).await;
    match forward::forward_post(&state.http, &upstream, headers, body).await {
        Ok(resp) => {
            let mut response_headers = resp.headers.clone();
            response_headers.insert(
                "x-tt-proxy-mode",
                HeaderValue::from_static(mode_str(state.config.mode)),
            );
            if canon.changed {
                response_headers
                    .insert(CANONICALIZED_TOOLS_HEADER, HeaderValue::from_static("true"));
                state.log.record_canonicalized_request();
            }
            preview::decorate_headers(&mut response_headers, preview_headers.as_ref());
            let body = observe_or_log_response(
                &state,
                &resp.headers,
                resp.body,
                "POST /v1/messages",
                "anthropic",
                request_model,
                preview_headers,
                prefix_snapshot,
                canon.changed,
            );
            (resp.status, response_headers, body).into_response()
        }
        Err(e) => {
            tracing::warn!(error=%e, "anthropic forward failed");
            let mut h = HeaderMap::new();
            h.insert("x-tt-proxy-down", "true".parse().unwrap());
            (
                axum::http::StatusCode::BAD_GATEWAY,
                h,
                format!("proxy upstream error: {e}"),
            )
                .into_response()
        }
    }
}

/// Pick the upstream for an Anthropic-wire path per mode. Gateway and Hybrid
/// route through the gateway (which now has an Anthropic `/v1/messages` ingress
/// that runs the full routing/cache/failover pipeline); only Bypass forwards
/// direct to the Anthropic upstream.
fn upstream_url(cfg: &Config, path: &str) -> String {
    match cfg.mode.contract().target {
        ForwardTarget::Gateway => format!("{}{}", cfg.gateway_base_url, path),
        ForwardTarget::Provider => format!("{}{}", cfg.upstream_anthropic, path),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proxy::config::Mode;
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};
    use std::path::PathBuf;

    fn cfg_with_mode(mode: Mode) -> Config {
        Config {
            bind: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            mode,
            tt_api_key: Some("tt-secret".into()),
            gateway_base_url: "http://gateway.test".into(),
            upstream_anthropic: "http://anthropic.test".into(),
            upstream_openai: "http://openai.test".into(),
            upstream_gemini: "http://gemini.test".into(),
            session_log_dir: PathBuf::from("/tmp/unused"),
            no_tui: true,
            no_preview: true,
            session_budget_usd: None,
            enforce_session_budget: false,
            no_color: false,
            show_prefix_diff: false,
            canonicalize_tools: false,
            trace_out: None,
        }
    }

    /// The gateway now exposes an Anthropic-native /v1/messages ingress that
    /// multiplexes through the same routing/cache/failover pipeline as
    /// /v1/chat/completions. So Gateway and Hybrid mode must forward
    /// /v1/messages to the GATEWAY (to get those features), exactly like the
    /// OpenAI-wire route does — only Bypass (no gateway) goes direct to
    /// Anthropic.
    #[test]
    fn messages_route_to_gateway_in_gateway_and_hybrid_modes() {
        for mode in [Mode::Gateway, Mode::Hybrid] {
            let cfg = cfg_with_mode(mode);
            assert_eq!(
                upstream_url(&cfg, "/v1/messages"),
                "http://gateway.test/v1/messages",
                "mode {mode:?} must route /v1/messages through the gateway"
            );
        }
    }

    /// Bypass mode has no gateway, so /v1/messages goes direct to Anthropic.
    #[test]
    fn messages_route_to_anthropic_upstream_in_bypass_mode() {
        let cfg = cfg_with_mode(Mode::Bypass);
        assert_eq!(
            upstream_url(&cfg, "/v1/messages"),
            "http://anthropic.test/v1/messages",
            "bypass mode must forward /v1/messages direct to Anthropic"
        );
    }

    /// End-to-end through the handler: in Gateway/Hybrid the POST must land at
    /// the gateway base URL's /v1/messages (not api.anthropic.com), and in
    /// Bypass it must land at the Anthropic upstream. Mirrors the httpmock
    /// style of `forward.rs`.
    #[tokio::test]
    async fn handler_forwards_messages_to_gateway_then_anthropic_per_mode() {
        use crate::proxy::session::SessionLog;
        use axum::extract::State;
        use axum::http::HeaderMap;
        use httpmock::prelude::*;
        use std::sync::Arc;

        let gateway = MockServer::start_async().await;
        let anthropic = MockServer::start_async().await;

        let gw_mock = gateway
            .mock_async(|when, then| {
                when.method(POST).path("/v1/messages");
                then.status(200).body("gateway-resp");
            })
            .await;
        let anthropic_mock = anthropic
            .mock_async(|when, then| {
                when.method(POST).path("/v1/messages");
                then.status(200).body("anthropic-resp");
            })
            .await;

        let tmp = std::env::temp_dir().join(format!("tt-proxy-test-{}", std::process::id()));
        let log = Arc::new(SessionLog::new(&tmp).unwrap());

        let make_state = |mode: Mode| AppState {
            config: Arc::new(Config {
                bind: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
                mode,
                tt_api_key: Some("tt-secret".into()),
                gateway_base_url: gateway.base_url(),
                upstream_anthropic: anthropic.base_url(),
                upstream_openai: "http://openai.unused".into(),
                upstream_gemini: "http://gemini.unused".into(),
                session_log_dir: tmp.clone(),
                no_tui: true,
                no_preview: true,
                session_budget_usd: None,
                enforce_session_budget: false,
                no_color: false,
                show_prefix_diff: false,
                canonicalize_tools: false,
                trace_out: None,
            }),
            http: reqwest::Client::new(),
            log: log.clone(),
            prefix_tracker: Arc::new(Mutex::new(PrefixTracker::new())),
        };

        // Gateway + Hybrid → gateway ingress.
        for mode in [Mode::Gateway, Mode::Hybrid] {
            let resp = post_messages(
                State(make_state(mode)),
                HeaderMap::new(),
                bytes::Bytes::from_static(b"{}"),
            )
            .await;
            assert_eq!(resp.status(), 200, "mode {mode:?} status");
            let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .unwrap();
            assert_eq!(
                &body[..],
                b"gateway-resp",
                "mode {mode:?} must hit the gateway, not Anthropic"
            );
        }

        // Bypass → Anthropic upstream.
        let resp = post_messages(
            State(make_state(Mode::Bypass)),
            HeaderMap::new(),
            bytes::Bytes::from_static(b"{}"),
        )
        .await;
        assert_eq!(resp.status(), 200);
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(&body[..], b"anthropic-resp", "bypass must hit Anthropic");

        gw_mock.assert_calls(2); // Gateway + Hybrid
        anthropic_mock.assert_calls(1); // Bypass only
    }

    #[tokio::test]
    async fn enforce_session_budget_rejects_with_402_before_forwarding() {
        use crate::proxy::session::{LogLine, RequestDeltaEstimate};
        use axum::http::StatusCode;

        let dir = tempfile::tempdir().unwrap();
        let log = Arc::new(SessionLog::new(dir.path()).unwrap());
        log.append(&LogLine {
            timestamp: "2026-12-18T00:00:00Z".into(),
            mode: "bypass",
            route: "POST /v1/messages",
            model: Some("claude-sonnet-4-6"),
            input_tokens: Some(1000),
            output_tokens: Some(200),
            cost_usd: Some(2.50),
            preview_cost_usd: None,
            cache_layer: None,
            suggested_route: None,
            suggested_savings_usd: None,
            realized_savings_usd: None,
            request_delta_estimate: RequestDeltaEstimate::Unmeasured,
            trace_id: None,
            provider_cache_read_tokens: None,
            provider_cache_write_tokens: None,
            provider_cache_status: None,
            provider_cache_saved_usd: None,
            cache_write_surcharge_usd: None,
            cache_miss_cause: None,
            first_divergent_section: None,
            canonicalized_tools: None,
            budget_rejected: None,
        })
        .unwrap();

        let cfg = Config::build(
            0,
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            Mode::Bypass,
            None,
            true,
            true,
            Some(dir.path().to_path_buf()),
        )
        .with_session_budget_usd(Some(2.50))
        .with_enforce_session_budget(true);
        let mut cfg = cfg;
        // Unreachable upstream proves we rejected locally before forwarding.
        cfg.upstream_anthropic = "http://127.0.0.1:9".into();

        let state = AppState {
            config: Arc::new(cfg.clone()),
            http: reqwest::Client::new(),
            log: log.clone(),
            prefix_tracker: Arc::new(Mutex::new(PrefixTracker::new())),
        };

        // Warn-only mode does NOT reject even when over budget.
        let warn_state = AppState {
            config: Arc::new(cfg.with_enforce_session_budget(false)),
            http: reqwest::Client::new(),
            log: log.clone(),
            prefix_tracker: Arc::new(Mutex::new(PrefixTracker::new())),
        };
        assert!(check_session_budget(&warn_state).is_none());

        let resp = post_messages(
            State(state),
            HeaderMap::new(),
            Bytes::from_static(br#"{"model":"claude-sonnet-4-6"}"#),
        )
        .await;

        assert_eq!(resp.status(), StatusCode::PAYMENT_REQUIRED);
        assert_eq!(
            resp.headers()
                .get("x-tt-proxy-session-budget-exceeded")
                .and_then(|v| v.to_str().ok()),
            Some("true")
        );
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["error"]["type"], "session_budget_exceeded");
        assert!(json["error"]["message"]
            .as_str()
            .unwrap()
            .contains("$2.5000"));
        assert_eq!(log.snapshot().budget_rejections, 1);
    }

    #[tokio::test]
    async fn canonicalize_tools_is_opt_in_and_stamps_header_and_counter() {
        use httpmock::prelude::*;

        let upstream = MockServer::start_async().await;
        let raw_payload = br#"{ "model": "claude-sonnet-4-6", "tools": [{"name": "zebra", "input_schema": {"type": "object"}}, {"name": "alpha", "input_schema": {"z": 1, "a": 2}, "cache_control": {"type": "ephemeral"}}], "messages": [] }"#;
        let expected_canon = canonicalize::canonicalize_tools_body(
            ToolRoute::AnthropicMessages,
            Bytes::from_static(raw_payload),
        );
        assert!(expected_canon.changed);
        let expected_str = String::from_utf8(expected_canon.body.to_vec()).unwrap();

        let raw_mock = upstream
            .mock_async(|when, then| {
                when.method(POST)
                    .path("/v1/messages")
                    .body(std::str::from_utf8(raw_payload).unwrap());
                then.status(200)
                    .header("x-tokentrimmer-cost-usd", "0.01")
                    .body("raw-ok");
            })
            .await;
        let canon_mock = upstream
            .mock_async(|when, then| {
                when.method(POST)
                    .path("/v1/messages")
                    .body(expected_str.as_str());
                then.status(200)
                    .header("x-tokentrimmer-cost-usd", "0.01")
                    .body("canon-ok");
            })
            .await;

        let dir = tempfile::tempdir().unwrap();
        let log = Arc::new(SessionLog::new(dir.path()).unwrap());

        // 1. Default OFF: forwards raw bytes untouched, no header, counter stays 0.
        let mut off_cfg = Config::build(
            0,
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            Mode::Bypass,
            None,
            true,
            true,
            Some(dir.path().to_path_buf()),
        );
        off_cfg.upstream_anthropic = upstream.base_url();
        let off_state = AppState {
            config: Arc::new(off_cfg),
            http: reqwest::Client::new(),
            log: log.clone(),
            prefix_tracker: Arc::new(Mutex::new(PrefixTracker::new())),
        };
        let off_resp = post_messages(
            State(off_state),
            HeaderMap::new(),
            Bytes::from_static(raw_payload),
        )
        .await;
        assert_eq!(off_resp.status(), 200);
        assert!(off_resp.headers().get(CANONICALIZED_TOOLS_HEADER).is_none());
        assert_eq!(log.snapshot().canonicalized_requests, 0);
        raw_mock.assert_calls(1);
        canon_mock.assert_calls(0);

        // 2. Opt-in ON: rewrites tools[], preserves trailing cache_control, stamps header, increments rollup & status snapshot.
        let mut on_cfg = Config::build(
            0,
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            Mode::Bypass,
            None,
            true,
            true,
            Some(dir.path().to_path_buf()),
        )
        .with_canonicalize_tools(true);
        on_cfg.upstream_anthropic = upstream.base_url();
        let on_state = AppState {
            config: Arc::new(on_cfg.clone()),
            http: reqwest::Client::new(),
            log: log.clone(),
            prefix_tracker: Arc::new(Mutex::new(PrefixTracker::new())),
        };
        let on_resp = post_messages(
            State(on_state),
            HeaderMap::new(),
            Bytes::from_static(raw_payload),
        )
        .await;
        assert_eq!(on_resp.status(), 200);
        assert_eq!(
            on_resp
                .headers()
                .get(CANONICALIZED_TOOLS_HEADER)
                .and_then(|v| v.to_str().ok()),
            Some("true")
        );
        assert_eq!(log.snapshot().canonicalized_requests, 1);
        assert_eq!(log.status_snapshot(&on_cfg).canonicalized_requests, 1);
        canon_mock.assert_calls(1);
    }
}
