//! OpenAI-wire routes (`/v1/chat/completions` and `/v1/responses`) — accept
//! OpenAI native requests and forward per mode.

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{header, HeaderMap, HeaderValue};
use axum::response::{IntoResponse, Response};

use crate::proxy::canonicalize::{self, ToolRoute, CANONICALIZED_TOOLS_HEADER};
use crate::proxy::config::{Config, ForwardTarget};
use crate::proxy::forward;
use crate::proxy::prefix_diff::{self, RouteKind};
use crate::proxy::preview;
use crate::proxy::routes::anthropic::AppState;
use crate::proxy::routes::{check_session_budget, observe_or_log_response};
use crate::proxy::stream_observe;

fn upstream_url(cfg: &Config, path: &str) -> String {
    match cfg.mode.contract().target {
        ForwardTarget::Gateway => format!("{}{path}", cfg.gateway_base_url),
        ForwardTarget::Provider => format!("{}{path}", cfg.upstream_openai),
    }
}

pub async fn post_chat_completions(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Some(rejected) = check_session_budget(&state) {
        return rejected;
    }
    let upstream = upstream_url(&state.config, "/v1/chat/completions");
    let mut h = match forward::prepare_forward_headers(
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
        ToolRoute::OpenAiChatCompletions,
        body,
    );
    let body = canon.body;
    if canon.changed {
        h.remove(header::CONTENT_LENGTH);
    }
    let request_model = stream_observe::extract_request_model(&body);
    let prefix_snapshot =
        prefix_diff::extract_prefix_snapshot(RouteKind::OpenAiChatCompletions, &body);
    // Best-effort cost preview (bounded by PREVIEW_TIMEOUT_MS). On failure
    // the proxy forwards unannotated — never block the user request.
    let preview_headers = preview::fetch(&state.http, &state.config, &body).await;
    match forward::forward_post(&state.http, &upstream, h, body).await {
        Ok(resp) => {
            let mut response_headers = resp.headers.clone();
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
                "POST /v1/chat/completions",
                "openai",
                request_model,
                preview_headers,
                prefix_snapshot,
                canon.changed,
            );
            (resp.status, response_headers, body).into_response()
        }
        Err(e) => {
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

/// POST `/v1/responses` — OpenAI Responses API ingress (Codex CLI & OpenAI
/// Responses SDKs).
///
/// Enforces `--enforce-session-budget` locally before forwarding, routes per
/// mode (`Gateway`/`Hybrid` → `{gateway_base_url}/v1/responses`, `Bypass` →
/// `{upstream_openai}/v1/responses`), skips chat-shaped cost preview (since
/// Responses payloads carry `input` rather than `messages`), and passively
/// observes usage/prompt-cache telemetry without mutating response bytes.
pub async fn post_responses(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Some(rejected) = check_session_budget(&state) {
        return rejected;
    }
    let upstream = upstream_url(&state.config, "/v1/responses");
    let mut h = match forward::prepare_forward_headers(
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
        ToolRoute::OpenAiResponses,
        body,
    );
    let body = canon.body;
    if canon.changed {
        h.remove(header::CONTENT_LENGTH);
    }
    let request_model = stream_observe::extract_request_model(&body);
    let prefix_snapshot = prefix_diff::extract_prefix_snapshot(RouteKind::OpenAiResponses, &body);
    match forward::forward_post(&state.http, &upstream, h, body).await {
        Ok(resp) => {
            let mut response_headers = resp.headers.clone();
            if canon.changed {
                response_headers
                    .insert(CANONICALIZED_TOOLS_HEADER, HeaderValue::from_static("true"));
                state.log.record_canonicalized_request();
            }
            let body = observe_or_log_response(
                &state,
                &resp.headers,
                resp.body,
                "POST /v1/responses",
                "openai",
                request_model,
                None,
                prefix_snapshot,
                canon.changed,
            );
            (resp.status, response_headers, body).into_response()
        }
        Err(e) => {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proxy::config::{Config, Mode};
    use crate::proxy::prefix_diff::PrefixTracker;
    use crate::proxy::session::{LogLine, RequestDeltaEstimate, SessionLog};
    use axum::http::StatusCode;
    use std::net::{IpAddr, Ipv4Addr};
    use std::sync::{Arc, Mutex};

    #[test]
    fn responses_upstream_url_routes_gateway_vs_openai_per_mode() {
        for mode in [Mode::Gateway, Mode::Hybrid] {
            let mut cfg = Config::build(
                0,
                IpAddr::V4(Ipv4Addr::LOCALHOST),
                mode,
                Some("tt_live_test".into()),
                true,
                true,
                None,
            );
            cfg.gateway_base_url = "http://gateway.test".into();
            cfg.upstream_openai = "http://openai.test".into();
            assert_eq!(
                upstream_url(&cfg, "/v1/responses"),
                "http://gateway.test/v1/responses",
                "mode {mode:?} must route /v1/responses through the gateway"
            );
        }

        let mut bypass = Config::build(
            0,
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            Mode::Bypass,
            None,
            true,
            true,
            None,
        );
        bypass.gateway_base_url = "http://gateway.test".into();
        bypass.upstream_openai = "http://openai.test".into();
        assert_eq!(
            upstream_url(&bypass, "/v1/responses"),
            "http://openai.test/v1/responses",
            "bypass mode must forward /v1/responses direct to OpenAI"
        );
    }

    #[tokio::test]
    async fn enforce_session_budget_rejects_chat_completions_with_402_before_forwarding() {
        let dir = tempfile::tempdir().unwrap();
        let log = Arc::new(SessionLog::new(dir.path()).unwrap());
        log.append(&LogLine {
            timestamp: "2026-12-18T00:00:00Z".into(),
            mode: "bypass",
            route: "POST /v1/chat/completions",
            model: Some("gpt-5.4"),
            input_tokens: Some(1000),
            output_tokens: Some(200),
            cost_usd: Some(5.05),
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

        let mut cfg = Config::build(
            0,
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            Mode::Bypass,
            None,
            true,
            true,
            Some(dir.path().to_path_buf()),
        )
        .with_session_budget_usd(Some(5.00))
        .with_enforce_session_budget(true);
        // Unreachable upstream proves we rejected locally before forwarding.
        cfg.upstream_openai = "http://127.0.0.1:9".into();

        let state = AppState {
            config: Arc::new(cfg),
            http: reqwest::Client::new(),
            log: log.clone(),
            prefix_tracker: Arc::new(Mutex::new(PrefixTracker::new())),
        };

        let resp = post_chat_completions(
            State(state),
            HeaderMap::new(),
            Bytes::from_static(br#"{"model":"gpt-5.4","messages":[]}"#),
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
            .contains("$5.0000"));
        assert_eq!(log.snapshot().budget_rejections, 1);
    }

    #[tokio::test]
    async fn enforce_session_budget_rejects_responses_with_402_before_forwarding() {
        let dir = tempfile::tempdir().unwrap();
        let log = Arc::new(SessionLog::new(dir.path()).unwrap());
        log.append(&LogLine {
            timestamp: "2026-12-18T00:00:00Z".into(),
            mode: "bypass",
            route: "POST /v1/responses",
            model: Some("gpt-5.4"),
            input_tokens: Some(10_000),
            output_tokens: Some(400),
            cost_usd: Some(3.25),
            preview_cost_usd: None,
            cache_layer: None,
            suggested_route: None,
            suggested_savings_usd: None,
            realized_savings_usd: None,
            request_delta_estimate: RequestDeltaEstimate::Unmeasured,
            trace_id: None,
            provider_cache_read_tokens: Some(6_000),
            provider_cache_write_tokens: None,
            provider_cache_status: Some("hit"),
            provider_cache_saved_usd: Some(0.0135),
            cache_write_surcharge_usd: None,
            cache_miss_cause: None,
            first_divergent_section: None,
            canonicalized_tools: None,
            budget_rejected: None,
        })
        .unwrap();

        let mut cfg = Config::build(
            0,
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            Mode::Bypass,
            None,
            true,
            true,
            Some(dir.path().to_path_buf()),
        )
        .with_session_budget_usd(Some(3.00))
        .with_enforce_session_budget(true);
        // Unreachable upstream proves we rejected locally before forwarding.
        cfg.upstream_openai = "http://127.0.0.1:9".into();

        let state = AppState {
            config: Arc::new(cfg),
            http: reqwest::Client::new(),
            log: log.clone(),
            prefix_tracker: Arc::new(Mutex::new(PrefixTracker::new())),
        };

        let resp = post_responses(
            State(state),
            HeaderMap::new(),
            Bytes::from_static(br#"{"model":"gpt-5.4","input":"hello"}"#),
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
            .contains("$3.0000"));
        assert_eq!(log.snapshot().budget_rejections, 1);
    }

    #[tokio::test]
    async fn responses_gateway_mode_fails_closed_without_tt_api_key() {
        let dir = tempfile::tempdir().unwrap();
        let log = Arc::new(SessionLog::new(dir.path()).unwrap());
        let mut cfg = Config::build(
            0,
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            Mode::Gateway,
            None,
            true,
            true,
            Some(dir.path().to_path_buf()),
        );
        cfg.gateway_base_url = "http://127.0.0.1:9".into();

        let state = AppState {
            config: Arc::new(cfg),
            http: reqwest::Client::new(),
            log,
            prefix_tracker: Arc::new(Mutex::new(PrefixTracker::new())),
        };

        let resp = post_responses(
            State(state),
            HeaderMap::new(),
            Bytes::from_static(br#"{"model":"gpt-5.4","input":"hello"}"#),
        )
        .await;

        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
    }

    #[tokio::test]
    async fn openai_chat_and_responses_canonicalize_tools_when_enabled() {
        use httpmock::prelude::*;

        let upstream = MockServer::start_async().await;
        let chat_payload = br#"{"model":"gpt-5.4","tools":[{"type":"function","function":{"name":"z_fn","parameters":{"z":1,"a":2}}},{"type":"function","function":{"name":"a_fn","parameters":{"b":1,"a":2}}}],"messages":[]}"#;
        let chat_expected = canonicalize::canonicalize_tools_body(
            ToolRoute::OpenAiChatCompletions,
            Bytes::from_static(chat_payload),
        );
        let chat_expected_str = String::from_utf8(chat_expected.body.to_vec()).unwrap();

        let resp_payload = br#"{"model":"gpt-5.4","tools":[{"type":"web_search_preview"},{"type":"function","name":"alpha","parameters":{"y":1,"x":2}}],"input":"hi"}"#;
        let resp_expected = canonicalize::canonicalize_tools_body(
            ToolRoute::OpenAiResponses,
            Bytes::from_static(resp_payload),
        );
        let resp_expected_str = String::from_utf8(resp_expected.body.to_vec()).unwrap();

        let chat_mock = upstream
            .mock_async(|when, then| {
                when.method(POST)
                    .path("/v1/chat/completions")
                    .body(chat_expected_str.as_str());
                then.status(200)
                    .header("x-tokentrimmer-cost-usd", "0.01")
                    .body("chat-ok");
            })
            .await;
        let resp_mock = upstream
            .mock_async(|when, then| {
                when.method(POST)
                    .path("/v1/responses")
                    .body(resp_expected_str.as_str());
                then.status(200)
                    .header("x-tokentrimmer-cost-usd", "0.01")
                    .body("resp-ok");
            })
            .await;

        let dir = tempfile::tempdir().unwrap();
        let log = Arc::new(SessionLog::new(dir.path()).unwrap());
        let mut cfg = Config::build(
            0,
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            Mode::Bypass,
            None,
            true,
            true,
            Some(dir.path().to_path_buf()),
        )
        .with_canonicalize_tools(true);
        cfg.upstream_openai = upstream.base_url();

        let state = AppState {
            config: Arc::new(cfg),
            http: reqwest::Client::new(),
            log: log.clone(),
            prefix_tracker: Arc::new(Mutex::new(PrefixTracker::new())),
        };

        let r1 = post_chat_completions(
            State(state.clone()),
            HeaderMap::new(),
            Bytes::from_static(chat_payload),
        )
        .await;
        assert_eq!(r1.status(), StatusCode::OK);
        assert_eq!(
            r1.headers()
                .get(CANONICALIZED_TOOLS_HEADER)
                .and_then(|v| v.to_str().ok()),
            Some("true")
        );

        let r2 = post_responses(
            State(state),
            HeaderMap::new(),
            Bytes::from_static(resp_payload),
        )
        .await;
        assert_eq!(r2.status(), StatusCode::OK);
        assert_eq!(
            r2.headers()
                .get(CANONICALIZED_TOOLS_HEADER)
                .and_then(|v| v.to_str().ok()),
            Some("true")
        );

        chat_mock.assert_calls(1);
        resp_mock.assert_calls(1);
        assert_eq!(log.snapshot().canonicalized_requests, 2);
    }
}
