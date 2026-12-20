pub mod anthropic;
pub mod gemini;
pub mod models;
pub mod openai;

use axum::body::Body;
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};

use crate::proxy::config::Mode;
use crate::proxy::forward;
use crate::proxy::prefix_diff::{PrefixBucket, PrefixSnapshot};
use crate::proxy::preview::PreviewHeaders;
use crate::proxy::routes::anthropic::AppState;
use crate::proxy::session::{gateway_accounting_from_headers, LogLine};
use crate::proxy::stream_observe::{self, ObservationContext};
use crate::proxy::tui::{self, HudConfig};

/// Enforce `--enforce-session-budget` locally BEFORE forwarding upstream.
///
/// Returns `Some(402 Payment Required)` once cumulative session spend meets or
/// exceeds `--session-budget-usd`; otherwise returns `None`.
pub(crate) fn check_session_budget(state: &AppState) -> Option<Response> {
    if !state.config.enforce_session_budget {
        return None;
    }
    let budget = state
        .config
        .session_budget_usd
        .filter(|b| b.is_finite() && *b > 0.0)?;
    let snap = state.log.snapshot();
    if snap.total_cost_usd < budget {
        return None;
    }
    state.log.record_budget_rejection();
    if !state.config.no_tui {
        let hud = HudConfig::from_config(&state.config);
        tui::print_live_hud(&state.log.snapshot(), hud);
    }
    let body = serde_json::json!({
        "error": {
            "type": "session_budget_exceeded",
            "message": format!(
                "Session budget of ${budget:.4} reached or exceeded (cumulative spend: ${:.4}). \
                 Restart `tt proxy` or raise `--session-budget-usd` to continue.",
                snap.total_cost_usd
            ),
        }
    });
    let mut headers = HeaderMap::new();
    headers.insert(
        "x-tt-proxy-session-budget-exceeded",
        HeaderValue::from_static("true"),
    );
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    Some((StatusCode::PAYMENT_REQUIRED, headers, body.to_string()).into_response())
}

pub(crate) fn mode_str(mode: Mode) -> &'static str {
    match mode {
        Mode::Gateway => "gateway",
        Mode::Bypass => "bypass",
        Mode::Hybrid => "hybrid",
    }
}

/// Record/observe a forwarded upstream response and return the pass-through Axum
/// [`Body`].
///
/// - Fast path (non-SSE response with gateway `X-TokenTrimmer-Cost-Usd` header):
///   logs immediately and returns the raw upstream stream untouched.
/// - Observing path (SSE streams or responses without gateway cost headers, e.g.
///   `--mode bypass`): wraps the stream with zero-mutation observation that
///   parses usage/cache telemetry and updates `SessionLog` + the live HUD on
///   completion or abort.
#[allow(clippy::too_many_arguments)]
pub(crate) fn observe_or_log_response(
    state: &AppState,
    resp_headers: &HeaderMap,
    resp_body: reqwest::Response,
    route: &'static str,
    provider_hint: &'static str,
    request_model: Option<String>,
    preview_headers: Option<PreviewHeaders>,
    prefix_snapshot: Option<PrefixSnapshot>,
    canonicalized_tools: bool,
) -> Body {
    let accounting = gateway_accounting_from_headers(resp_headers);
    let is_sse = stream_observe::is_event_stream(resp_headers);
    let hud = HudConfig::from_config(&state.config);
    let mode = mode_str(state.config.mode);
    let cache_layer = resp_headers
        .get("x-tokentrimmer-cache")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let trace_id = resp_headers
        .get("x-tokentrimmer-trace-id")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);

    if !is_sse && accounting.cost_usd.is_some() {
        let model = accounting
            .model_used
            .as_deref()
            .or(request_model.as_deref());
        let diagnostic = prefix_snapshot.and_then(|snapshot| {
            let bucket = PrefixBucket::new(
                snapshot.route_kind(),
                model.unwrap_or("(unknown)"),
                snapshot.prompt_cache_key().map(str::to_owned),
            );
            let mut tracker = state
                .prefix_tracker
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            tracker.record_and_diagnose_with_status(
                bucket,
                snapshot,
                accounting.provider_cache_read_tokens.unwrap_or(0),
                accounting.provider_cache_write_tokens.unwrap_or(0),
                accounting.provider_cache_status.as_deref(),
            )
        });
        if let Some(diag) = diagnostic.as_ref() {
            state
                .log
                .record_prefix_diff(diag.summary.clone(), diag.redacted_snippet.clone());
        }
        let _ = state.log.append(&LogLine {
            timestamp: chrono::Utc::now().to_rfc3339(),
            mode,
            route,
            model,
            input_tokens: None,
            output_tokens: None,
            cost_usd: accounting.cost_usd,
            preview_cost_usd: preview_headers.as_ref().and_then(|p| p.cost_usd),
            cache_layer: cache_layer.as_deref(),
            suggested_route: preview_headers
                .as_ref()
                .and_then(|p| p.suggested_route.as_deref()),
            suggested_savings_usd: preview_headers
                .as_ref()
                .and_then(|p| p.suggested_savings_usd),
            realized_savings_usd: accounting.realized_savings_usd,
            request_delta_estimate: accounting.request_delta_estimate,
            trace_id: trace_id.as_deref(),
            provider_cache_read_tokens: accounting.provider_cache_read_tokens,
            provider_cache_write_tokens: accounting.provider_cache_write_tokens,
            provider_cache_status: accounting.provider_cache_status.as_deref(),
            provider_cache_saved_usd: accounting.provider_cache_saved_usd,
            cache_write_surcharge_usd: None,
            cache_miss_cause: diagnostic.as_ref().map(|d| d.cause.clone()),
            first_divergent_section: diagnostic
                .as_ref()
                .map(|d| d.first_divergent_section.clone()),
            canonicalized_tools: canonicalized_tools.then_some(true),
            budget_rejected: None,
        });
        if !state.config.no_tui {
            tui::print_live_hud(&state.log.snapshot(), hud);
        }
        return forward::into_axum_body(resp_body);
    }

    stream_observe::observe_response_body(
        resp_body.bytes_stream(),
        is_sse,
        ObservationContext {
            log: state.log.clone(),
            hud,
            no_tui: state.config.no_tui,
            mode,
            route,
            provider_hint,
            request_model,
            cache_layer_header: cache_layer,
            trace_id_header: trace_id,
            preview_headers,
            header_accounting: accounting,
            prefix_tracker: state.prefix_tracker.clone(),
            prefix_snapshot,
            canonicalized_tools,
        },
    )
}
