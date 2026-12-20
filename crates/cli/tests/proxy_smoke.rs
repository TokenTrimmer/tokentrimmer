//! End-to-end: start the proxy, point it at an httpmock upstream, fire a curl.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Bytes;
use axum::response::IntoResponse;
use httpmock::prelude::*;
use tt_cli::proxy::{
    config::{Config, Mode},
    prefix_diff::PrefixTracker,
    routes::{
        anthropic::{post_messages, AppState},
        openai::post_chat_completions,
    },
    session::SessionLog,
};

#[tokio::test]
async fn anthropic_route_forwards_to_upstream_and_logs() {
    let upstream = MockServer::start_async().await;
    let _m = upstream
        .mock_async(|when, then| {
            when.method(POST).path("/v1/messages");
            then.status(200)
                .header("x-tokentrimmer-cost-usd", "0.0001")
                .header("x-tokentrimmer-cache", "miss")
                .body("ok");
        })
        .await;

    let tmp = tempfile::tempdir().unwrap();
    let cfg = Config {
        bind: "127.0.0.1:0".parse().unwrap(),
        mode: Mode::Bypass,
        tt_api_key: None,
        gateway_base_url: "http://unused".into(),
        upstream_anthropic: upstream.base_url(),
        upstream_openai: "http://unused".into(),
        upstream_gemini: "http://unused".into(),
        session_log_dir: tmp.path().to_path_buf(),
        no_tui: true,
        no_preview: true,
        session_budget_usd: None,
        enforce_session_budget: false,
        no_color: false,
        show_prefix_diff: false,
        canonicalize_tools: false,
        trace_out: None,
    };
    let log = Arc::new(SessionLog::new(&cfg.session_log_dir).unwrap());
    let state = AppState {
        config: Arc::new(cfg),
        http: reqwest::Client::new(),
        log: log.clone(),
        prefix_tracker: Arc::new(Mutex::new(PrefixTracker::new())),
    };
    let headers = axum::http::HeaderMap::new();
    let resp = post_messages(
        axum::extract::State(state),
        headers,
        Bytes::from_static(b"req"),
    )
    .await
    .into_response();
    assert_eq!(resp.status(), 200);
    // Give the appender a moment if it spawns.
    tokio::time::sleep(Duration::from_millis(10)).await;
    let snap = log.snapshot();
    assert_eq!(snap.requests, 1);
    assert_eq!(snap.measured_request_deltas, 0);
    assert_eq!(snap.unmeasured_request_deltas, 1);
}

/// Gateway and Hybrid mode forward `/v1/messages` to a gateway. Gateway strips
/// every client provider credential and injects only its TokenTrimmer key;
/// Hybrid preserves the client credential but is restricted to a loopback
/// self-hosted gateway. Bypass forwards directly to Anthropic with the client
/// credential and no TokenTrimmer key.
#[tokio::test]
async fn messages_route_to_gateway_in_gateway_and_hybrid_else_anthropic() {
    // Helper: build a config whose configured upstream points at `upstream` and
    // whose *other* upstream is unroutable, so a mis-routed request 502s.
    for (mode, expect_tt_key_injected, expect_client_key_forwarded) in [
        (Mode::Gateway, true, false),
        (Mode::Hybrid, false, true),
        (Mode::Bypass, false, true),
    ] {
        let routed = MockServer::start_async().await;
        let mock = routed
            .mock_async(move |when, then| {
                when.method(POST).path("/v1/messages").is_true(move |req| {
                    let has_tt_auth = req.headers_vec().iter().any(|(key, value)| {
                        key.eq_ignore_ascii_case("authorization") && value == "Bearer tt-secret"
                    });
                    let has_client_key = req.headers_vec().iter().any(|(key, value)| {
                        key.eq_ignore_ascii_case("x-api-key") && value == "client-anthropic-key"
                    });
                    has_tt_auth == expect_tt_key_injected
                        && has_client_key == expect_client_key_forwarded
                });
                then.status(200).body("ok");
            })
            .await;

        // The routed upstream is whichever the mode should hit; the other is
        // unroutable so a mis-route fails with a 502 instead of silently passing.
        let (gateway_base_url, upstream_anthropic) = match mode {
            Mode::Gateway | Mode::Hybrid => (routed.base_url(), "http://127.0.0.1:9".to_string()),
            Mode::Bypass => ("http://127.0.0.1:9".to_string(), routed.base_url()),
        };

        let tmp = tempfile::tempdir().unwrap();
        let cfg = Config {
            bind: "127.0.0.1:0".parse().unwrap(),
            mode,
            tt_api_key: Some("tt-secret".into()),
            gateway_base_url,
            upstream_anthropic,
            upstream_openai: "http://unused".into(),
            upstream_gemini: "http://unused".into(),
            session_log_dir: tmp.path().to_path_buf(),
            no_tui: true,
            no_preview: true,
            session_budget_usd: None,
            enforce_session_budget: false,
            no_color: false,
            show_prefix_diff: false,
            canonicalize_tools: false,
            trace_out: None,
        };
        let log = Arc::new(SessionLog::new(&cfg.session_log_dir).unwrap());
        let state = AppState {
            config: Arc::new(cfg),
            http: reqwest::Client::new(),
            log,
            prefix_tracker: Arc::new(Mutex::new(PrefixTracker::new())),
        };
        let mut headers = axum::http::HeaderMap::new();
        headers.insert("x-api-key", "client-anthropic-key".parse().unwrap());
        let resp = post_messages(
            axum::extract::State(state),
            headers,
            Bytes::from_static(b"req"),
        )
        .await
        .into_response();
        assert_eq!(
            resp.status(),
            200,
            "mode {mode:?}: /v1/messages must reach the routed upstream"
        );
        assert_eq!(mock.calls_async().await, 1, "mode {mode:?}");
    }
}

#[tokio::test]
async fn anthropic_route_records_signed_request_delta_and_legacy_compatibility_value() {
    // A complete component set is a measured signed delta. The legacy
    // positive-only header remains in the rollup for existing JSONL readers,
    // but it must not hide this regression.
    let upstream = MockServer::start_async().await;
    let _m = upstream
        .mock_async(|when, then| {
            when.method(POST).path("/v1/messages");
            then.status(200)
                .header("x-tokentrimmer-baseline-cost-usd", "0.0010")
                .header("x-tokentrimmer-cost-usd", "0.0008")
                .header("x-tokentrimmer-provider-cache-saved-usd", "0.0001")
                .header("x-tokentrimmer-cache-bust-usd", "0.0001")
                .header("x-tokentrimmer-summarizer-tax-usd", "0.0002")
                .header("x-tokentrimmer-saved-usd", "0.0000")
                .header("x-tokentrimmer-cache", "hit-l1")
                .body("ok");
        })
        .await;

    let tmp = tempfile::tempdir().unwrap();
    let cfg = Config {
        bind: "127.0.0.1:0".parse().unwrap(),
        mode: Mode::Bypass,
        tt_api_key: None,
        gateway_base_url: "http://unused".into(),
        upstream_anthropic: upstream.base_url(),
        upstream_openai: "http://unused".into(),
        upstream_gemini: "http://unused".into(),
        session_log_dir: tmp.path().to_path_buf(),
        no_tui: true,
        no_preview: true,
        session_budget_usd: None,
        enforce_session_budget: false,
        no_color: false,
        show_prefix_diff: false,
        canonicalize_tools: false,
        trace_out: None,
    };
    let log = Arc::new(SessionLog::new(&cfg.session_log_dir).unwrap());
    let state = AppState {
        config: Arc::new(cfg),
        http: reqwest::Client::new(),
        log: log.clone(),
        prefix_tracker: Arc::new(Mutex::new(PrefixTracker::new())),
    };
    let resp = post_messages(
        axum::extract::State(state),
        axum::http::HeaderMap::new(),
        Bytes::from_static(b"req"),
    )
    .await
    .into_response();
    assert_eq!(resp.status(), 200);
    tokio::time::sleep(Duration::from_millis(10)).await;

    let snap = log.snapshot();
    assert_eq!(snap.measured_request_deltas, 1);
    assert_eq!(snap.unmeasured_request_deltas, 0);
    assert!(
        (snap.total_signed_request_delta_usd + 0.0002).abs() < 1e-12,
        "signed delta should preserve a regression, got {}",
        snap.total_signed_request_delta_usd
    );
    assert_eq!(snap.total_positive_request_delta_usd, 0.0);
    assert!((snap.total_regression_request_delta_usd - 0.0002).abs() < 1e-12);
    assert!(
        (snap.total_savings_usd - 0.0).abs() < 1e-12,
        "legacy compatibility value should remain independent, got {}",
        snap.total_savings_usd
    );
}

#[tokio::test]
async fn openai_route_records_positive_signed_request_delta_from_all_components() {
    let upstream = MockServer::start_async().await;
    let _m = upstream
        .mock_async(|when, then| {
            when.method(POST).path("/v1/chat/completions");
            then.status(200)
                .header("x-tokentrimmer-baseline-cost-usd", "0.0020")
                .header("x-tokentrimmer-cost-usd", "0.0010")
                .header("x-tokentrimmer-provider-cache-saved-usd", "0.0002")
                .header("x-tokentrimmer-cache-bust-usd", "0.0001")
                .header("x-tokentrimmer-summarizer-tax-usd", "0.0002")
                .header("x-tokentrimmer-saved-usd", "0.0005")
                .body("ok");
        })
        .await;

    let tmp = tempfile::tempdir().unwrap();
    let cfg = Config {
        bind: "127.0.0.1:0".parse().unwrap(),
        mode: Mode::Bypass,
        tt_api_key: None,
        gateway_base_url: "http://unused".into(),
        upstream_anthropic: "http://unused".into(),
        upstream_openai: upstream.base_url(),
        upstream_gemini: "http://unused".into(),
        session_log_dir: tmp.path().to_path_buf(),
        no_tui: true,
        no_preview: true,
        session_budget_usd: None,
        enforce_session_budget: false,
        no_color: false,
        show_prefix_diff: false,
        canonicalize_tools: false,
        trace_out: None,
    };
    let log = Arc::new(SessionLog::new(&cfg.session_log_dir).unwrap());
    let state = AppState {
        config: Arc::new(cfg),
        http: reqwest::Client::new(),
        log: log.clone(),
        prefix_tracker: Arc::new(Mutex::new(PrefixTracker::new())),
    };
    let resp = post_chat_completions(
        axum::extract::State(state),
        axum::http::HeaderMap::new(),
        Bytes::from_static(b"req"),
    )
    .await
    .into_response();
    assert_eq!(resp.status(), 200);

    let snap = log.snapshot();
    assert_eq!(snap.measured_request_deltas, 1);
    assert_eq!(snap.unmeasured_request_deltas, 0);
    assert!((snap.total_signed_request_delta_usd - 0.0005).abs() < 1e-12);
    assert!((snap.total_positive_request_delta_usd - 0.0005).abs() < 1e-12);
    assert_eq!(snap.total_regression_request_delta_usd, 0.0);
    assert!((snap.total_savings_usd - 0.0005).abs() < 1e-12);
    let body = std::fs::read_to_string(log.path()).unwrap();
    assert!(body.contains("\"state\":\"measured\""));
}

#[tokio::test]
async fn openai_error_response_with_invalid_components_is_unmeasured() {
    let upstream = MockServer::start_async().await;
    let _m = upstream
        .mock_async(|when, then| {
            when.method(POST).path("/v1/chat/completions");
            then.status(503)
                .header("x-tokentrimmer-baseline-cost-usd", "not-a-number")
                .header("x-tokentrimmer-cost-usd", "0.0010")
                .header("x-tokentrimmer-provider-cache-saved-usd", "0.0002")
                .header("x-tokentrimmer-cache-bust-usd", "0.0001")
                .header("x-tokentrimmer-summarizer-tax-usd", "0.0002")
                .header("x-tokentrimmer-saved-usd", "0.1234")
                .body("gateway error");
        })
        .await;

    let tmp = tempfile::tempdir().unwrap();
    let cfg = Config {
        bind: "127.0.0.1:0".parse().unwrap(),
        mode: Mode::Bypass,
        tt_api_key: None,
        gateway_base_url: "http://unused".into(),
        upstream_anthropic: "http://unused".into(),
        upstream_openai: upstream.base_url(),
        upstream_gemini: "http://unused".into(),
        session_log_dir: tmp.path().to_path_buf(),
        no_tui: true,
        no_preview: true,
        session_budget_usd: None,
        enforce_session_budget: false,
        no_color: false,
        show_prefix_diff: false,
        canonicalize_tools: false,
        trace_out: None,
    };
    let log = Arc::new(SessionLog::new(&cfg.session_log_dir).unwrap());
    let state = AppState {
        config: Arc::new(cfg),
        http: reqwest::Client::new(),
        log: log.clone(),
        prefix_tracker: Arc::new(Mutex::new(PrefixTracker::new())),
    };
    let resp = post_chat_completions(
        axum::extract::State(state),
        axum::http::HeaderMap::new(),
        Bytes::from_static(b"req"),
    )
    .await
    .into_response();
    assert_eq!(resp.status(), 503);

    let snap = log.snapshot();
    assert_eq!(snap.requests, 1);
    assert_eq!(snap.measured_request_deltas, 0);
    assert_eq!(snap.unmeasured_request_deltas, 1);
    assert_eq!(snap.total_signed_request_delta_usd, 0.0);
    assert!((snap.total_savings_usd - 0.1234).abs() < 1e-12);
    let body = std::fs::read_to_string(log.path()).unwrap();
    assert!(body.contains("\"state\":\"unmeasured\""));
}

#[tokio::test]
async fn anthropic_route_end_to_end_diagnoses_volatile_system_timestamp_without_persisting_prompt()
{
    let upstream = MockServer::start_async().await;
    let turn1_body = serde_json::json!({
        "id": "msg_1",
        "type": "message",
        "model": "claude-sonnet-4-6",
        "usage": {
            "input_tokens": 500,
            "output_tokens": 50,
            "cache_read_input_tokens": 0,
            "cache_creation_input_tokens": 4000
        }
    })
    .to_string();
    let turn2_body = serde_json::json!({
        "id": "msg_2",
        "type": "message",
        "model": "claude-sonnet-4-6",
        "usage": {
            "input_tokens": 500,
            "output_tokens": 50,
            "cache_read_input_tokens": 200,
            "cache_creation_input_tokens": 3900
        }
    })
    .to_string();

    let _m1 = upstream
        .mock_async(|when, then| {
            when.method(POST)
                .path("/v1/messages")
                .body_includes("2026-12-18T10:00:00Z");
            then.status(200)
                .header("content-type", "application/json")
                .body(&turn1_body);
        })
        .await;
    let _m2 = upstream
        .mock_async(|when, then| {
            when.method(POST)
                .path("/v1/messages")
                .body_includes("2026-12-18T10:01:00Z");
            then.status(200)
                .header("content-type", "application/json")
                .body(&turn2_body);
        })
        .await;

    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = Config::build(
        0,
        "127.0.0.1".parse().unwrap(),
        Mode::Bypass,
        None,
        true,
        true,
        Some(tmp.path().to_path_buf()),
    );
    cfg.upstream_anthropic = upstream.base_url();

    let log = Arc::new(SessionLog::new(&cfg.session_log_dir).unwrap());
    let state = AppState {
        config: Arc::new(cfg),
        http: reqwest::Client::new(),
        log: log.clone(),
        prefix_tracker: Arc::new(Mutex::new(PrefixTracker::new())),
    };

    let req1 = serde_json::json!({
        "model": "claude-sonnet-4-6",
        "system": "TOP_SECRET_SYSTEM_MARKER\nCurrent time: 2026-12-18T10:00:00Z",
        "messages": [{"role": "user", "content": "hi"}]
    })
    .to_string();
    let resp1 = post_messages(
        axum::extract::State(state.clone()),
        axum::http::HeaderMap::new(),
        Bytes::from(req1),
    )
    .await
    .into_response();
    assert_eq!(resp1.status(), 200);
    let _ = axum::body::to_bytes(resp1.into_body(), usize::MAX)
        .await
        .unwrap();

    let req2 = serde_json::json!({
        "model": "claude-sonnet-4-6",
        "system": "TOP_SECRET_SYSTEM_MARKER\nCurrent time: 2026-12-18T10:01:00Z",
        "messages": [
            {"role": "user", "content": "hi"},
            {"role": "assistant", "content": "hello"},
            {"role": "user", "content": "next"}
        ]
    })
    .to_string();
    let resp2 = post_messages(
        axum::extract::State(state),
        axum::http::HeaderMap::new(),
        Bytes::from(req2),
    )
    .await
    .into_response();
    assert_eq!(resp2.status(), 200);
    let _ = axum::body::to_bytes(resp2.into_body(), usize::MAX)
        .await
        .unwrap();

    tokio::time::sleep(Duration::from_millis(20)).await;
    let snap = log.snapshot();
    assert_eq!(snap.requests, 2);
    assert_eq!(snap.provider_cache_thrash_events, 1);
    assert!(
        snap.last_prefix_diff_summary
            .as_deref()
            .is_some_and(|s| s.contains("system diverged at byte") && s.contains("volatile")),
        "summary = {:?}",
        snap.last_prefix_diff_summary
    );

    let jsonl = std::fs::read_to_string(log.path()).unwrap();
    assert!(jsonl.contains("\"cache_miss_cause\":\"system_volatile_line\""));
    assert!(jsonl.contains("\"first_divergent_section\":\"system\""));
    assert!(
        !jsonl.contains("TOP_SECRET_SYSTEM_MARKER"),
        "raw prompt text must never be written to session JSONL: {jsonl}"
    );
}
