//! Native Google Gemini route (`/v1beta/models/*rest`) — supports both
//! `:generateContent` (JSON) and `:streamGenerateContent` (SSE via `?alt=sse`).
//!
//! Preserves the full `/v1beta/models/<model>:<action>` path suffix, query
//! string (`?alt=sse`, `?key=...`), and `x-goog-api-key` header while enforcing
//! `--session-budget-usd` + `--enforce-session-budget` locally before
//! forwarding and passively observing `usageMetadata` (including
//! `cachedContentTokenCount`) into `SessionLog` and the live HUD.
//!
//! Native Gemini paths are always forwarded to `config.upstream_gemini`
//! (default `https://generativelanguage.googleapis.com`) without ever injecting
//! a TokenTrimmer `TT_API_KEY` bearer token into Google's upstream.

use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri};
use axum::response::{IntoResponse, Response};

use crate::proxy::forward;
use crate::proxy::prefix_diff::{self, RouteKind};
use crate::proxy::routes::anthropic::AppState;
use crate::proxy::routes::{check_session_budget, mode_str, observe_or_log_response};

/// Extract the Gemini model ID from the wildcard `/v1beta/models/*rest` suffix
/// (e.g. `"gemini-3.5-flash:generateContent"` → `Some("gemini-3.5-flash")`).
#[must_use]
pub fn extract_gemini_model(rest: &str) -> Option<String> {
    let trimmed = rest.trim().trim_start_matches('/');
    let without_prefix = trimmed.strip_prefix("models/").unwrap_or(trimmed);
    let model_part = without_prefix
        .split_once(':')
        .map_or(without_prefix, |(m, _)| m);
    let model = model_part.split('/').next().unwrap_or("").trim();
    if model.is_empty() {
        None
    } else {
        Some(model.to_owned())
    }
}

/// Build the upstream Gemini URL from `base`, path suffix `rest`, and optional
/// raw query string (`?alt=sse`, `?key=...`), rejecting path traversal or
/// control characters.
pub fn build_gemini_upstream_url(
    base: &str,
    rest: &str,
    query: Option<&str>,
) -> Result<String, &'static str> {
    let suffix = rest.trim_start_matches('/');
    if suffix.is_empty() {
        return Err("missing Gemini model path segment");
    }
    if suffix
        .bytes()
        .any(|b| b.is_ascii_control() || matches!(b, b'?' | b'#' | b'\\'))
        || suffix.split('/').any(|seg| seg == "..")
    {
        return Err("invalid Gemini model path segment");
    }
    let clean_base = base.trim_end_matches('/');
    match query {
        Some(q) if !q.is_empty() => Ok(format!("{clean_base}/v1beta/models/{suffix}?{q}")),
        _ => Ok(format!("{clean_base}/v1beta/models/{suffix}")),
    }
}

/// `POST /v1beta/models/*rest` — native Google Gemini ingress for Gemini CLI
/// (`GOOGLE_GEMINI_BASE_URL=http://127.0.0.1:31415`) and `@google/genai` SDKs.
pub async fn post_models(
    State(state): State<AppState>,
    Path(rest): Path<String>,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Some(rejected) = check_session_budget(&state) {
        return rejected;
    }

    let upstream =
        match build_gemini_upstream_url(&state.config.upstream_gemini, &rest, uri.query()) {
            Ok(url) => url,
            Err(msg) => return (StatusCode::BAD_REQUEST, msg).into_response(),
        };

    let request_model = extract_gemini_model(&rest);
    let prefix_snapshot =
        prefix_diff::extract_prefix_snapshot(RouteKind::GeminiGenerateContent, &body);

    // Forward client headers directly to `upstream_gemini` (preserving
    // `x-goog-api-key` and never injecting `TT_API_KEY` into Google's API).
    match forward::forward_post(&state.http, &upstream, headers, body).await {
        Ok(resp) => {
            let mut response_headers = resp.headers.clone();
            response_headers.insert(
                "x-tt-proxy-mode",
                HeaderValue::from_static(mode_str(state.config.mode)),
            );
            let body = observe_or_log_response(
                &state,
                &resp.headers,
                resp.body,
                "POST /v1beta/models",
                "gemini",
                request_model,
                None,
                prefix_snapshot,
                false,
            );
            (resp.status, response_headers, body).into_response()
        }
        Err(e) => {
            tracing::warn!(error = %e, "gemini forward failed");
            let mut h = HeaderMap::new();
            h.insert("x-tt-proxy-down", HeaderValue::from_static("true"));
            (
                StatusCode::BAD_GATEWAY,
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
    use crate::proxy::listener::build_router;
    use crate::proxy::prefix_diff::PrefixTracker;
    use crate::proxy::session::{LogLine, RequestDeltaEstimate, SessionLog};
    use httpmock::prelude::*;
    use std::net::{IpAddr, Ipv4Addr};
    use std::sync::{Arc, Mutex};

    #[test]
    fn extract_gemini_model_parses_action_and_plain_segments() {
        assert_eq!(
            extract_gemini_model("gemini-3.5-flash:generateContent").as_deref(),
            Some("gemini-3.5-flash")
        );
        assert_eq!(
            extract_gemini_model("/gemini-3.1-pro:streamGenerateContent").as_deref(),
            Some("gemini-3.1-pro")
        );
        assert_eq!(
            extract_gemini_model("models/gemini-3.7-flash:generateContent").as_deref(),
            Some("gemini-3.7-flash")
        );
        assert_eq!(
            extract_gemini_model("gemini-3.1-flash-lite").as_deref(),
            Some("gemini-3.1-flash-lite")
        );
        assert_eq!(extract_gemini_model(""), None);
        assert_eq!(extract_gemini_model(":generateContent"), None);
    }

    #[test]
    fn build_gemini_upstream_url_preserves_suffix_and_query_and_rejects_traversal() {
        assert_eq!(
            build_gemini_upstream_url(
                "https://generativelanguage.googleapis.com/",
                "gemini-3.5-flash:streamGenerateContent",
                Some("alt=sse&key=test-key")
            )
            .unwrap(),
            "https://generativelanguage.googleapis.com/v1beta/models/gemini-3.5-flash:streamGenerateContent?alt=sse&key=test-key"
        );
        assert_eq!(
            build_gemini_upstream_url(
                "http://127.0.0.1:9999",
                "/gemini-3.1-pro:generateContent",
                None
            )
            .unwrap(),
            "http://127.0.0.1:9999/v1beta/models/gemini-3.1-pro:generateContent"
        );
        assert!(build_gemini_upstream_url("http://127.0.0.1:9999", "", None).is_err());
        assert!(build_gemini_upstream_url(
            "http://127.0.0.1:9999",
            "../secret:generateContent",
            None
        )
        .is_err());
    }

    async fn spawn_proxy(
        cfg: Config,
        log: Arc<SessionLog>,
    ) -> (String, tokio::task::JoinHandle<()>) {
        let state = AppState {
            config: Arc::new(cfg),
            http: reqwest::Client::new(),
            log,
            prefix_tracker: Arc::new(Mutex::new(PrefixTracker::new())),
        };
        let app = build_router(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (format!("http://{addr}"), handle)
    }

    #[tokio::test]
    async fn loopback_gemini_non_streaming_forwards_key_query_and_prices_usage() {
        let upstream = MockServer::start_async().await;
        let response_json = serde_json::json!({
            "candidates": [
                {
                    "content": { "role": "model", "parts": [{ "text": "hello from gemini" }] },
                    "finishReason": "STOP"
                }
            ],
            "usageMetadata": {
                "promptTokenCount": 10000,
                "candidatesTokenCount": 500,
                "cachedContentTokenCount": 8000,
                "totalTokenCount": 10500
            }
        })
        .to_string();

        let mock = upstream
            .mock_async(|when, then| {
                when.method(POST)
                    .path("/v1beta/models/gemini-3.5-flash:generateContent")
                    .query_param("key", "query-secret")
                    .header("x-goog-api-key", "header-secret");
                then.status(200)
                    .header("content-type", "application/json")
                    .body(&response_json);
            })
            .await;

        let dir = tempfile::tempdir().unwrap();
        let log = Arc::new(SessionLog::new(dir.path()).unwrap());
        let cfg = Config::build(
            0,
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            Mode::Bypass,
            None,
            true,
            true,
            Some(dir.path().to_path_buf()),
        )
        .with_upstream_gemini(upstream.base_url());

        let (base_url, handle) = spawn_proxy(cfg, log.clone()).await;

        let resp = reqwest::Client::new()
            .post(format!(
                "{base_url}/v1beta/models/gemini-3.5-flash:generateContent?key=query-secret"
            ))
            .header("x-goog-api-key", "header-secret")
            .header("content-type", "application/json")
            .body(r#"{"contents":[{"parts":[{"text":"hi"}]}]}"#)
            .send()
            .await
            .unwrap();

        assert_eq!(resp.status(), 200);
        let body = resp.text().await.unwrap();
        assert_eq!(body, response_json);
        mock.assert_calls(1);

        // Give stream drop a tick to flush SessionLog.
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        let snap = log.snapshot();
        assert_eq!(snap.requests, 1);
        assert_eq!(snap.last_model.as_deref(), Some("gemini-3.5-flash"));
        assert_eq!(snap.provider_cache_read_tokens, 8_000);
        assert!((snap.total_cost_usd - 0.0087).abs() < 1e-12);
        assert!((snap.provider_cache_saved_usd - 0.0108).abs() < 1e-12);

        handle.abort();
    }

    #[tokio::test]
    async fn loopback_gemini_sse_stream_forwards_alt_sse_and_observes_usage() {
        let upstream = MockServer::start_async().await;
        let sse_body = concat!(
            "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"chunk1\"}]}}],\"usageMetadata\":{\"promptTokenCount\":12000,\"candidatesTokenCount\":20,\"cachedContentTokenCount\":10000}}\n\n",
            "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"chunk2\"}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":12000,\"candidatesTokenCount\":250,\"cachedContentTokenCount\":10000}}\n\n"
        );

        let mock = upstream
            .mock_async(|when, then| {
                when.method(POST)
                    .path("/v1beta/models/gemini-3.1-pro:streamGenerateContent")
                    .query_param("alt", "sse")
                    .header("x-goog-api-key", "gem-stream-key");
                then.status(200)
                    .header("content-type", "text/event-stream; charset=utf-8")
                    .body(sse_body);
            })
            .await;

        let dir = tempfile::tempdir().unwrap();
        let log = Arc::new(SessionLog::new(dir.path()).unwrap());
        let cfg = Config::build(
            0,
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            Mode::Bypass,
            None,
            true,
            true,
            Some(dir.path().to_path_buf()),
        )
        .with_upstream_gemini(upstream.base_url());

        let (base_url, handle) = spawn_proxy(cfg, log.clone()).await;

        let resp = reqwest::Client::new()
            .post(format!(
                "{base_url}/v1beta/models/gemini-3.1-pro:streamGenerateContent?alt=sse"
            ))
            .header("x-goog-api-key", "gem-stream-key")
            .header("content-type", "application/json")
            .body(r#"{"contents":[{"parts":[{"text":"stream hi"}]}]}"#)
            .send()
            .await
            .unwrap();

        assert_eq!(resp.status(), 200);
        let body = resp.text().await.unwrap();
        assert_eq!(body, sse_body);
        mock.assert_calls(1);

        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        let snap = log.snapshot();
        assert_eq!(snap.requests, 1);
        assert_eq!(snap.last_model.as_deref(), Some("gemini-3.1-pro"));
        assert_eq!(snap.provider_cache_read_tokens, 10_000);
        assert!((snap.total_cost_usd - 0.0090).abs() < 1e-12);
        assert!((snap.provider_cache_saved_usd - 0.0180).abs() < 1e-12);

        handle.abort();
    }

    #[tokio::test]
    async fn loopback_gemini_enforces_session_budget_with_http_402_before_forwarding() {
        let dir = tempfile::tempdir().unwrap();
        let log = Arc::new(SessionLog::new(dir.path()).unwrap());
        log.append(&LogLine {
            timestamp: "2026-12-18T00:00:00Z".into(),
            mode: "bypass",
            route: "POST /v1beta/models",
            model: Some("gemini-3.1-pro"),
            input_tokens: Some(10_000),
            output_tokens: Some(500),
            cost_usd: Some(4.00),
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

        // Unreachable upstream proves 402 is returned locally before forwarding.
        let cfg = Config::build(
            0,
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            Mode::Bypass,
            None,
            true,
            true,
            Some(dir.path().to_path_buf()),
        )
        .with_upstream_gemini("http://127.0.0.1:9")
        .with_session_budget_usd(Some(4.00))
        .with_enforce_session_budget(true);

        let (base_url, handle) = spawn_proxy(cfg, log.clone()).await;

        let resp = reqwest::Client::new()
            .post(format!(
                "{base_url}/v1beta/models/gemini-3.1-pro:generateContent"
            ))
            .header("x-goog-api-key", "secret")
            .body(r#"{"contents":[]}"#)
            .send()
            .await
            .unwrap();

        assert_eq!(resp.status(), 402);
        assert_eq!(
            resp.headers()
                .get("x-tt-proxy-session-budget-exceeded")
                .and_then(|v| v.to_str().ok()),
            Some("true")
        );
        let json: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(json["error"]["type"], "session_budget_exceeded");
        assert_eq!(log.snapshot().budget_rejections, 1);

        handle.abort();
    }
}
