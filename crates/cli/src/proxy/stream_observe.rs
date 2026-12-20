//! Zero-mutation pass-through response body observer for `tt proxy`.
//!
//! Coding agents (Claude Code, Cursor, OpenAI/Anthropic SDKs) overwhelmingly
//! stream responses (`stream: true`), where token usage and prompt-cache
//! read/write counts arrive inside SSE chunks rather than HTTP headers. In
//! `--mode bypass` (direct Anthropic/OpenAI), gateway `X-TokenTrimmer-*`
//! headers are also absent on non-streaming JSON responses.
//!
//! [`observe_response_body`] wraps an upstream byte stream into an Axum
//! [`Body`], yielding every `Bytes` chunk immediately untouched to the client
//! while passively parsing usage and updating [`SessionLog`] + the live HUD on
//! stream completion (or mid-stream abort via `Drop`).

use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use axum::body::{Body, Bytes};
use axum::http::HeaderMap;
use futures::Stream;
use serde::Deserialize;
use serde_json::Value;

use crate::proxy::prefix_diff::{PrefixBucket, PrefixSnapshot, PrefixTracker};
use crate::proxy::preview::PreviewHeaders;
use crate::proxy::session::{
    classify_provider_cache_status, normalize_provider_cache_status, GatewayAccounting, LogLine,
    RequestDeltaEstimate, SessionLog,
};
use crate::proxy::tui::{self, HudConfig};

/// Maximum buffered bytes per SSE line / event payload before discarding that
/// single oversized line so large content deltas never bloat memory.
const MAX_SSE_LINE_BYTES: usize = 64 * 1024;

/// Maximum passively copied bytes for a non-streaming JSON body without gateway
/// cost headers (e.g. `--mode bypass`).
const MAX_JSON_CAPTURE_BYTES: usize = 256 * 1024;

const FALLBACK_PROVIDERS: &[&str] = &[
    "anthropic",
    "openai",
    "gemini",
    "groq",
    "mistral",
    "together",
    "openrouter",
];

/// Return `true` when the response carries a `text/event-stream` content type.
#[must_use]
pub fn is_event_stream(headers: &HeaderMap) -> bool {
    headers
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| ct.to_ascii_lowercase().contains("text/event-stream"))
}

/// Lightweight peek of the top-level `"model"` field from an incoming JSON
/// request body so the proxy always has a requested-model fallback.
#[must_use]
pub fn extract_request_model(body: &[u8]) -> Option<String> {
    #[derive(Deserialize)]
    struct ModelPeek {
        model: Option<String>,
    }
    serde_json::from_slice::<ModelPeek>(body)
        .ok()
        .and_then(|p| p.model)
        .map(|m| m.trim().to_owned())
        .filter(|m| !m.is_empty())
}

/// Context captured at response-header time and consumed once when the response
/// body finishes (or drops early).
pub struct ObservationContext {
    pub log: Arc<SessionLog>,
    pub hud: HudConfig,
    pub no_tui: bool,
    pub mode: &'static str,
    pub route: &'static str,
    pub provider_hint: &'static str,
    pub request_model: Option<String>,
    pub cache_layer_header: Option<String>,
    pub trace_id_header: Option<String>,
    pub preview_headers: Option<PreviewHeaders>,
    pub header_accounting: GatewayAccounting,
    pub prefix_tracker: Arc<Mutex<PrefixTracker>>,
    pub prefix_snapshot: Option<PrefixSnapshot>,
    pub canonicalized_tools: bool,
}

/// Passively observed token usage, cache metrics, and optional authoritative
/// gateway figures extracted from SSE frames or a non-streaming JSON body.
#[derive(Debug, Clone, Default)]
pub struct ObservedUsage {
    pub model: Option<String>,
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub cache_read_tokens: Option<u64>,
    pub cache_write_tokens: Option<u64>,
    pub cache_write_5m_tokens: Option<u64>,
    pub cache_write_1h_tokens: Option<u64>,
    pub provider_cache_status: Option<String>,
    /// Authoritative gateway values from `event: tokentrimmer.usage`.
    pub gateway_cost_usd: Option<f64>,
    pub gateway_baseline_cost_usd: Option<f64>,
    pub gateway_saved_usd: Option<f64>,
    pub gateway_provider_cache_saved_usd: Option<f64>,
    pub gateway_cache_bust_usd: Option<f64>,
    pub gateway_summarizer_tax_usd: Option<f64>,
    pub gateway_cache_layer: Option<String>,
    /// True for Anthropic-native usage (`input_tokens` excludes cache read and
    /// cache write tokens); false for OpenAI/gateway usage (`prompt_tokens`
    /// already includes cached tokens).
    pub input_excludes_cache: bool,
}

/// Local catalog price estimate when authoritative gateway cost headers/events
/// are absent.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LocalPriceEstimate {
    pub cost_usd: f64,
    pub provider_cache_saved_usd: f64,
    /// Extra USD paid above the uncached input baseline due to prompt-cache
    /// write surcharges when cache reads did not pay back the write premium.
    pub cache_write_surcharge_usd: f64,
}

/// Look up `model` in `tt_shared::pricing::catalog()`, trying `provider_hint`
/// first, then other known catalog providers, and finally stripping a trailing
/// dated snapshot suffix (`-YYYYMMDD` or `-YYYY-MM-DD`).
///
/// Returns `None` for unknown models — never fabricates rates.
#[must_use]
pub fn lookup_model_pricing(provider_hint: &str, model: &str) -> Option<tt_shared::ModelPricing> {
    let catalog = tt_shared::pricing::catalog();
    let model = model.trim();
    if model.is_empty() {
        return None;
    }
    if let Some(pricing) = exact_lookup_across_providers(catalog, provider_hint, model) {
        return Some(pricing);
    }
    if let Some(base) = strip_date_suffix(model) {
        return exact_lookup_across_providers(catalog, provider_hint, base);
    }
    if provider_hint.eq_ignore_ascii_case("gemini") {
        if let Some(base) = strip_gemini_revision_suffix(model) {
            return exact_lookup_across_providers(catalog, provider_hint, base);
        }
    }
    None
}

fn exact_lookup_across_providers(
    catalog: &tt_shared::pricing::PricingCatalog,
    provider_hint: &str,
    model: &str,
) -> Option<tt_shared::ModelPricing> {
    if let Some(pricing) = catalog.latest(provider_hint, model) {
        return Some(pricing);
    }
    for &provider in FALLBACK_PROVIDERS {
        if provider == provider_hint {
            continue;
        }
        if let Some(pricing) = catalog.latest(provider, model) {
            return Some(pricing);
        }
    }
    None
}

fn strip_date_suffix(model: &str) -> Option<&str> {
    let bytes = model.as_bytes();
    // `-YYYYMMDD` (e.g. `claude-sonnet-4-6-20260101`)
    if bytes.len() > 9 && bytes[bytes.len() - 9] == b'-' {
        let digits = &bytes[bytes.len() - 8..];
        if digits.iter().all(u8::is_ascii_digit) {
            return Some(&model[..model.len() - 9]);
        }
    }
    // `-YYYY-MM-DD` (e.g. `gpt-4o-2024-08-06`)
    if bytes.len() > 11
        && bytes[bytes.len() - 11] == b'-'
        && bytes[bytes.len() - 6] == b'-'
        && bytes[bytes.len() - 3] == b'-'
    {
        let y = &bytes[bytes.len() - 10..bytes.len() - 6];
        let m = &bytes[bytes.len() - 5..bytes.len() - 3];
        let d = &bytes[bytes.len() - 2..];
        if y.iter().all(u8::is_ascii_digit)
            && m.iter().all(u8::is_ascii_digit)
            && d.iter().all(u8::is_ascii_digit)
        {
            return Some(&model[..model.len() - 11]);
        }
    }
    None
}

/// Strip a trailing 3-digit Gemini revision suffix (e.g. `-001` on
/// `gemini-3.5-flash-001`) so versioned `modelVersion` strings price cleanly.
fn strip_gemini_revision_suffix(model: &str) -> Option<&str> {
    let bytes = model.as_bytes();
    if bytes.len() > 4 && bytes[bytes.len() - 4] == b'-' {
        let digits = &bytes[bytes.len() - 3..];
        if digits.iter().all(u8::is_ascii_digit) {
            return Some(&model[..model.len() - 4]);
        }
    }
    None
}

/// Estimate `(cost_usd, provider_cache_saved_usd)` from the embedded pricing
/// catalog. Returns `None` when the model is not in the catalog.
#[must_use]
#[allow(clippy::too_many_arguments)]
pub fn estimate_local_cost(
    provider_hint: &str,
    model: &str,
    input_tokens: u64,
    output_tokens: u64,
    cache_read_tokens: Option<u64>,
    cache_write_tokens: Option<u64>,
    cache_write_5m_tokens: Option<u64>,
    cache_write_1h_tokens: Option<u64>,
    input_excludes_cache: bool,
) -> Option<LocalPriceEstimate> {
    let pricing = lookup_model_pricing(provider_hint, model)?;
    let cache_read = cache_read_tokens.unwrap_or(0);
    let cache_write = cache_write_tokens.unwrap_or_else(|| {
        cache_write_5m_tokens
            .unwrap_or(0)
            .saturating_add(cache_write_1h_tokens.unwrap_or(0))
    });
    let prompt_tokens = if input_excludes_cache {
        input_tokens
            .saturating_add(cache_read)
            .saturating_add(cache_write)
    } else {
        input_tokens
    };
    let usage = tt_shared::Usage {
        prompt_tokens,
        completion_tokens: output_tokens,
        total_tokens: prompt_tokens.saturating_add(output_tokens),
        cached_tokens: cache_read,
        cache_creation_input_tokens: (cache_write > 0).then_some(cache_write),
        cache_creation_5m_input_tokens: cache_write_5m_tokens,
        cache_creation_1h_input_tokens: cache_write_1h_tokens,
        cache_read_input_tokens: cache_read_tokens,
    };
    let cost_usd = pricing.cost_for_usage(&usage);
    let no_cache_cost_usd = ((usage.prompt_tokens as f64) * pricing.input_per_million
        + (usage.completion_tokens as f64) * pricing.output_per_million)
        / 1_000_000.0;
    let provider_cache_saved_usd = (no_cache_cost_usd - cost_usd).max(0.0);
    let cache_write_surcharge_usd = if cache_write > 0 {
        (cost_usd - no_cache_cost_usd).max(0.0)
    } else {
        0.0
    };
    if !cost_usd.is_finite()
        || !provider_cache_saved_usd.is_finite()
        || !cache_write_surcharge_usd.is_finite()
    {
        return None;
    }
    Some(LocalPriceEstimate {
        cost_usd: normalize_zero(cost_usd),
        provider_cache_saved_usd: normalize_zero(provider_cache_saved_usd),
        cache_write_surcharge_usd: normalize_zero(cache_write_surcharge_usd),
    })
}

fn normalize_zero(value: f64) -> f64 {
    if value == 0.0 {
        0.0
    } else {
        value
    }
}

fn finite_nonneg(value: &Value, key: &str) -> Option<f64> {
    value
        .get(key)
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite() && *v >= 0.0)
        .map(normalize_zero)
}

fn opt_u64(value: &Value, key: &str) -> Option<u64> {
    value.get(key).and_then(Value::as_u64)
}

fn opt_non_empty_str(value: &Value, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

/// Incremental SSE line & event parser with a strict 64 KiB cap per line/event.
#[derive(Default)]
struct SseParser {
    line_buf: Vec<u8>,
    line_overflow: bool,
    current_event: Option<String>,
    data_buf: String,
    data_overflow: bool,
    observed: ObservedUsage,
}

impl SseParser {
    fn feed(&mut self, chunk: &[u8]) {
        for &byte in chunk {
            if byte == b'\n' {
                if !self.line_overflow {
                    let line_bytes = std::mem::take(&mut self.line_buf);
                    if let Ok(text) = std::str::from_utf8(&line_bytes) {
                        let trimmed = text.strip_suffix('\r').unwrap_or(text);
                        self.handle_line(trimmed);
                    }
                } else {
                    self.line_buf.clear();
                    self.line_overflow = false;
                }
            } else if !self.line_overflow {
                if self.line_buf.len() < MAX_SSE_LINE_BYTES {
                    self.line_buf.push(byte);
                } else {
                    self.line_buf.clear();
                    self.line_overflow = true;
                }
            }
        }
    }

    fn finish(mut self) -> ObservedUsage {
        if !self.line_overflow && !self.line_buf.is_empty() {
            let line_bytes = std::mem::take(&mut self.line_buf);
            if let Ok(text) = std::str::from_utf8(&line_bytes) {
                let trimmed = text.strip_suffix('\r').unwrap_or(text);
                self.handle_line(trimmed);
            }
        }
        self.dispatch_event();
        self.observed
    }

    fn handle_line(&mut self, line: &str) {
        if line.is_empty() {
            self.dispatch_event();
            return;
        }
        if line.starts_with(':') {
            // SSE comment / keep-alive.
            return;
        }
        if let Some(ev) = line.strip_prefix("event:") {
            if !self.data_buf.is_empty() || self.data_overflow {
                self.dispatch_event();
            }
            let name = ev.trim();
            self.current_event = (!name.is_empty()).then(|| name.to_owned());
        } else if let Some(rest) = line.strip_prefix("data:") {
            let payload = rest.strip_prefix(' ').unwrap_or(rest);
            if self.data_overflow {
                return;
            }
            // If two complete JSON `data:` lines appear without an intervening
            // blank line, flush the previous one cleanly.
            if !self.data_buf.is_empty()
                && self.data_buf.trim_end().ends_with('}')
                && (payload.trim_start().starts_with('{') || payload.trim() == "[DONE]")
            {
                let saved_event = self.current_event.clone();
                self.dispatch_event();
                self.current_event = saved_event;
            }
            let extra = payload.len() + usize::from(!self.data_buf.is_empty());
            if self.data_buf.len() + extra > MAX_SSE_LINE_BYTES {
                self.data_buf.clear();
                self.data_overflow = true;
                return;
            }
            if !self.data_buf.is_empty() {
                self.data_buf.push('\n');
            }
            self.data_buf.push_str(payload);
        }
    }

    fn dispatch_event(&mut self) {
        let event_name = self.current_event.take();
        let overflowed = std::mem::replace(&mut self.data_overflow, false);
        let data = std::mem::take(&mut self.data_buf);
        if overflowed {
            return;
        }
        let trimmed = data.trim();
        if trimmed.is_empty() || trimmed == "[DONE]" {
            return;
        }
        let Ok(json) = serde_json::from_str::<Value>(trimmed) else {
            return;
        };
        apply_sse_json(&mut self.observed, event_name.as_deref(), &json);
    }
}

fn apply_sse_json(obs: &mut ObservedUsage, event_name: Option<&str>, json: &Value) {
    // 1. Gateway `event: tokentrimmer.usage`
    if event_name == Some("tokentrimmer.usage") {
        apply_tokentrimmer_usage(obs, json);
        return;
    }

    let json_type = json.get("type").and_then(Value::as_str);

    // 2. Anthropic `message_start`
    if event_name == Some("message_start") || json_type == Some("message_start") {
        if let Some(msg) = json.get("message") {
            if let Some(model) = opt_non_empty_str(msg, "model") {
                obs.model = Some(model);
            }
            if let Some(usage) = msg.get("usage") {
                apply_anthropic_usage(obs, usage);
            }
        }
        return;
    }

    // 3. Anthropic `message_delta`
    if event_name == Some("message_delta") || json_type == Some("message_delta") {
        if let Some(usage) = json.get("usage") {
            apply_anthropic_delta_usage(obs, usage);
        }
        return;
    }

    // 4. OpenAI Responses API `response.created` / `response.in_progress`
    if matches!(
        event_name,
        Some("response.created" | "response.in_progress")
    ) || matches!(json_type, Some("response.created" | "response.in_progress"))
    {
        if let Some(resp) = json.get("response").filter(|v| v.is_object()) {
            if let Some(model) = opt_non_empty_str(resp, "model") {
                obs.model = Some(model);
            }
        }
        return;
    }

    // 5. OpenAI Responses API `response.completed` / `response.incomplete`
    if matches!(
        event_name,
        Some("response.completed" | "response.incomplete")
    ) || matches!(
        json_type,
        Some("response.completed" | "response.incomplete")
    ) {
        if let Some(resp) = json.get("response").filter(|v| v.is_object()) {
            if let Some(model) = opt_non_empty_str(resp, "model") {
                obs.model = Some(model);
            }
            if let Some(usage) = resp.get("usage").filter(|u| u.is_object()) {
                apply_openai_responses_usage(obs, usage);
            }
        }
        return;
    }

    // 6. Gemini native SSE chunk (`usageMetadata` and optional `modelVersion`)
    if let Some(mv) = opt_non_empty_str(json, "modelVersion") {
        obs.model = Some(mv);
    }
    if let Some(usage_meta) = json.get("usageMetadata").filter(|u| u.is_object()) {
        apply_gemini_usage(obs, usage_meta);
        return;
    }

    // 7. OpenAI Chat Completions native SSE chunk (top-level `model` and optional `usage`)
    if let Some(model) = opt_non_empty_str(json, "model") {
        obs.model = Some(model);
    }
    if let Some(usage) = json.get("usage").filter(|u| u.is_object()) {
        apply_openai_usage(obs, usage);
    }
}

fn apply_tokentrimmer_usage(obs: &mut ObservedUsage, json: &Value) {
    if let Some(model) = opt_non_empty_str(json, "model") {
        obs.model = Some(model);
    }
    if let Some(v) = finite_nonneg(json, "cost_usd") {
        obs.gateway_cost_usd = Some(v);
    }
    if let Some(v) = finite_nonneg(json, "baseline_cost_usd") {
        obs.gateway_baseline_cost_usd = Some(v);
    }
    if let Some(v) = finite_nonneg(json, "saved_usd") {
        obs.gateway_saved_usd = Some(v);
    }
    if let Some(v) = finite_nonneg(json, "provider_cache_saved_usd") {
        obs.gateway_provider_cache_saved_usd = Some(v);
    }
    if let Some(v) = finite_nonneg(json, "cache_bust_usd") {
        obs.gateway_cache_bust_usd = Some(v);
    }
    if let Some(v) = finite_nonneg(json, "summarizer_tax_usd") {
        obs.gateway_summarizer_tax_usd = Some(v);
    }
    if let Some(v) = opt_u64(json, "input_tokens") {
        obs.input_tokens = Some(v);
        obs.input_excludes_cache = false;
    }
    if let Some(v) = opt_u64(json, "output_tokens") {
        obs.output_tokens = Some(v);
    }
    if let Some(v) = opt_u64(json, "provider_cache_read_tokens") {
        obs.cache_read_tokens = Some(v);
    } else if let Some(v) = opt_u64(json, "cached_tokens").filter(|&c| c > 0) {
        obs.cache_read_tokens = Some(v);
    }
    if let Some(v) = opt_u64(json, "provider_cache_write_tokens") {
        obs.cache_write_tokens = Some(v);
    }
    if let Some(status) = json
        .get("provider_cache_status")
        .and_then(Value::as_str)
        .and_then(normalize_provider_cache_status)
    {
        obs.provider_cache_status = Some(status.to_owned());
    }
    if let Some(cache) = opt_non_empty_str(json, "cache") {
        obs.gateway_cache_layer = Some(cache);
    }
}

fn apply_anthropic_usage(obs: &mut ObservedUsage, usage: &Value) {
    if let Some(v) = opt_u64(usage, "input_tokens") {
        obs.input_tokens = Some(v);
        obs.input_excludes_cache = true;
    }
    if let Some(v) = opt_u64(usage, "output_tokens") {
        if v > 0 || obs.output_tokens.is_none() {
            obs.output_tokens = Some(v);
        }
    }
    if let Some(v) = opt_u64(usage, "cache_read_input_tokens") {
        obs.cache_read_tokens = Some(v);
    }
    apply_anthropic_cache_creation(obs, usage);
}

fn apply_anthropic_delta_usage(obs: &mut ObservedUsage, usage: &Value) {
    if let Some(v) = opt_u64(usage, "output_tokens") {
        obs.output_tokens = Some(v);
    }
    if let Some(v) = opt_u64(usage, "input_tokens") {
        obs.input_tokens = Some(v);
        obs.input_excludes_cache = true;
    }
    if let Some(v) = opt_u64(usage, "cache_read_input_tokens") {
        obs.cache_read_tokens = Some(v);
    }
    apply_anthropic_cache_creation(obs, usage);
}

fn apply_anthropic_cache_creation(obs: &mut ObservedUsage, usage: &Value) {
    if let Some(cc) = usage.get("cache_creation").filter(|v| v.is_object()) {
        if let Some(v) = opt_u64(cc, "ephemeral_5m_input_tokens") {
            obs.cache_write_5m_tokens = Some(v);
        }
        if let Some(v) = opt_u64(cc, "ephemeral_1h_input_tokens") {
            obs.cache_write_1h_tokens = Some(v);
        }
    }
    if let Some(v) = opt_u64(usage, "cache_creation_input_tokens") {
        obs.cache_write_tokens = Some(v);
    } else if obs.cache_write_tokens.is_none()
        && (obs.cache_write_5m_tokens.is_some() || obs.cache_write_1h_tokens.is_some())
    {
        obs.cache_write_tokens = Some(
            obs.cache_write_5m_tokens
                .unwrap_or(0)
                .saturating_add(obs.cache_write_1h_tokens.unwrap_or(0)),
        );
    }
}

fn apply_openai_usage(obs: &mut ObservedUsage, usage: &Value) {
    if let Some(v) = opt_u64(usage, "prompt_tokens") {
        obs.input_tokens = Some(v);
        obs.input_excludes_cache = false;
    }
    if let Some(v) = opt_u64(usage, "completion_tokens") {
        obs.output_tokens = Some(v);
    }
    if let Some(details) = usage.get("prompt_tokens_details").filter(|v| v.is_object()) {
        if let Some(v) = opt_u64(details, "cached_tokens") {
            obs.cache_read_tokens = Some(v);
        }
    }
}

/// Apply OpenAI Responses API usage (`input_tokens`, `output_tokens`,
/// `input_tokens_details.cached_tokens`).
///
/// Just like OpenAI Chat Completions `prompt_tokens`, OpenAI Responses API
/// `input_tokens` is **inclusive** of `input_tokens_details.cached_tokens`
/// (unlike Anthropic, whose `input_tokens` excludes cache read/write tokens).
fn apply_openai_responses_usage(obs: &mut ObservedUsage, usage: &Value) {
    if let Some(v) = opt_u64(usage, "input_tokens") {
        obs.input_tokens = Some(v);
        obs.input_excludes_cache = false;
    }
    if let Some(v) = opt_u64(usage, "output_tokens") {
        obs.output_tokens = Some(v);
    }
    if let Some(details) = usage.get("input_tokens_details").filter(|v| v.is_object()) {
        if let Some(v) = opt_u64(details, "cached_tokens") {
            obs.cache_read_tokens = Some(v);
        }
    }
}

/// Apply native Google Gemini `usageMetadata` (`promptTokenCount`,
/// `candidatesTokenCount`, `cachedContentTokenCount`).
///
/// Gemini's `promptTokenCount` is **inclusive** of `cachedContentTokenCount`
/// (matching OpenAI rather than Anthropic).
fn apply_gemini_usage(obs: &mut ObservedUsage, usage_meta: &Value) {
    if let Some(v) = opt_u64(usage_meta, "promptTokenCount") {
        obs.input_tokens = Some(v);
        obs.input_excludes_cache = false;
    }
    if let Some(v) = opt_u64(usage_meta, "candidatesTokenCount") {
        obs.output_tokens = Some(v);
    }
    if let Some(v) = opt_u64(usage_meta, "cachedContentTokenCount") {
        obs.cache_read_tokens = Some(v);
    }
}

/// Distinguish OpenAI Responses API non-streaming usage from Anthropic usage.
///
/// Both APIs name their fields `input_tokens` and `output_tokens`, but
/// Anthropic's `input_tokens` is *exclusive* of cache read/write tokens while
/// OpenAI Responses' `input_tokens` is *inclusive* of
/// `input_tokens_details.cached_tokens`.
fn is_openai_responses_usage(json: &Value, usage: &Value, provider_hint: &str) -> bool {
    let has_anthropic_cache_fields = usage.get("cache_read_input_tokens").is_some()
        || usage.get("cache_creation_input_tokens").is_some()
        || usage.get("cache_creation").is_some();
    if has_anthropic_cache_fields {
        return false;
    }
    usage.get("input_tokens_details").is_some()
        || json.get("object").and_then(Value::as_str) == Some("response")
        || (provider_hint.eq_ignore_ascii_case("openai") && usage.get("input_tokens").is_some())
}

/// Passive bounded JSON capture for non-streaming responses lacking gateway
/// cost headers (e.g. `--mode bypass`).
#[derive(Default)]
struct JsonBodyCapture {
    buf: Vec<u8>,
    overflowed: bool,
}

impl JsonBodyCapture {
    fn feed(&mut self, chunk: &[u8]) {
        if self.overflowed {
            return;
        }
        if self.buf.len().saturating_add(chunk.len()) > MAX_JSON_CAPTURE_BYTES {
            self.buf.clear();
            self.overflowed = true;
            return;
        }
        self.buf.extend_from_slice(chunk);
    }

    fn finish(self, provider_hint: &str) -> ObservedUsage {
        if self.overflowed || self.buf.is_empty() {
            return ObservedUsage::default();
        }
        let Ok(json) = serde_json::from_slice::<Value>(&self.buf) else {
            return ObservedUsage::default();
        };
        let mut obs = ObservedUsage::default();
        if let Some(model) =
            opt_non_empty_str(&json, "model").or_else(|| opt_non_empty_str(&json, "modelVersion"))
        {
            obs.model = Some(model);
        }
        if let Some(usage_meta) = json.get("usageMetadata").filter(|v| v.is_object()) {
            apply_gemini_usage(&mut obs, usage_meta);
        } else if let Some(usage) = json.get("usage").filter(|v| v.is_object()) {
            if usage.get("prompt_tokens").is_some() {
                apply_openai_usage(&mut obs, usage);
            } else if is_openai_responses_usage(&json, usage, provider_hint) {
                apply_openai_responses_usage(&mut obs, usage);
            } else {
                apply_anthropic_usage(&mut obs, usage);
            }
        }
        obs
    }
}

enum CaptureMode {
    Sse(Box<SseParser>),
    Json(JsonBodyCapture),
}

struct StreamObserver {
    capture: CaptureMode,
    ctx: ObservationContext,
}

impl StreamObserver {
    fn on_chunk(&mut self, chunk: &[u8]) {
        match &mut self.capture {
            CaptureMode::Sse(parser) => parser.feed(chunk),
            CaptureMode::Json(capture) => capture.feed(chunk),
        }
    }

    fn finish(self) {
        let obs = match self.capture {
            CaptureMode::Sse(parser) => parser.finish(),
            CaptureMode::Json(capture) => capture.finish(self.ctx.provider_hint),
        };
        record_observed_response(self.ctx, obs);
    }
}

fn record_observed_response(ctx: ObservationContext, obs: ObservedUsage) {
    let header = &ctx.header_accounting;

    let model = header
        .model_used
        .clone()
        .or(obs.model)
        .or(ctx.request_model);

    let cache_read_tokens = header.provider_cache_read_tokens.or(obs.cache_read_tokens);
    let cache_write_tokens = header
        .provider_cache_write_tokens
        .or(obs.cache_write_tokens);
    let provider_cache_status = header
        .provider_cache_status
        .clone()
        .or(obs.provider_cache_status)
        .or_else(|| {
            classify_provider_cache_status(
                cache_read_tokens.unwrap_or(0),
                cache_write_tokens.unwrap_or(0),
            )
            .map(str::to_owned)
        });

    let has_any_tokens = obs.input_tokens.is_some()
        || obs.output_tokens.is_some()
        || cache_read_tokens.is_some()
        || cache_write_tokens.is_some();

    let local_estimate =
        if header.cost_usd.is_none() && obs.gateway_cost_usd.is_none() && has_any_tokens {
            model.as_deref().and_then(|m| {
                estimate_local_cost(
                    ctx.provider_hint,
                    m,
                    obs.input_tokens.unwrap_or(0),
                    obs.output_tokens.unwrap_or(0),
                    cache_read_tokens,
                    cache_write_tokens,
                    obs.cache_write_5m_tokens,
                    obs.cache_write_1h_tokens,
                    obs.input_excludes_cache,
                )
            })
        } else {
            None
        };

    let cost_usd = header
        .cost_usd
        .or(obs.gateway_cost_usd)
        .or_else(|| local_estimate.map(|e| e.cost_usd));

    let has_cache_activity =
        cache_read_tokens.unwrap_or(0) > 0 || cache_write_tokens.unwrap_or(0) > 0;
    let provider_cache_saved_usd = header
        .provider_cache_saved_usd
        .or(obs.gateway_provider_cache_saved_usd)
        .or_else(|| {
            local_estimate.and_then(|e| {
                (e.provider_cache_saved_usd > 0.0 || has_cache_activity)
                    .then_some(e.provider_cache_saved_usd)
            })
        });
    let cache_write_surcharge_usd = local_estimate
        .map(|e| e.cache_write_surcharge_usd)
        .filter(|&v| v > 0.0);

    let realized_savings_usd = header.realized_savings_usd.or(obs.gateway_saved_usd);

    let request_delta_estimate = match header.request_delta_estimate {
        RequestDeltaEstimate::Measured { .. } => header.request_delta_estimate,
        RequestDeltaEstimate::Unmeasured => {
            if obs.gateway_cost_usd.is_some() {
                tt_client::RequestDeltaEstimate::from_components(
                    obs.gateway_baseline_cost_usd,
                    obs.gateway_cost_usd,
                    obs.gateway_provider_cache_saved_usd,
                    obs.gateway_cache_bust_usd,
                    obs.gateway_summarizer_tax_usd,
                )
                .into()
            } else {
                RequestDeltaEstimate::Unmeasured
            }
        }
    };

    let total_input_tokens: Option<u32> =
        if obs.input_tokens.is_some() || (obs.input_excludes_cache && has_cache_activity) {
            let total = if obs.input_excludes_cache {
                obs.input_tokens
                    .unwrap_or(0)
                    .saturating_add(cache_read_tokens.unwrap_or(0))
                    .saturating_add(cache_write_tokens.unwrap_or(0))
            } else {
                obs.input_tokens.unwrap_or(0)
            };
            Some(total.min(u64::from(u32::MAX)) as u32)
        } else {
            None
        };
    let output_tokens: Option<u32> = obs.output_tokens.map(|v| v.min(u64::from(u32::MAX)) as u32);
    let cache_layer = ctx.cache_layer_header.or(obs.gateway_cache_layer);

    let diagnostic = ctx.prefix_snapshot.and_then(|snapshot| {
        let bucket = PrefixBucket::new(
            snapshot.route_kind(),
            model.as_deref().unwrap_or("(unknown)"),
            snapshot.prompt_cache_key().map(str::to_owned),
        );
        let mut tracker = ctx.prefix_tracker.lock().unwrap_or_else(|e| e.into_inner());
        tracker.record_and_diagnose_with_status(
            bucket,
            snapshot,
            cache_read_tokens.unwrap_or(0),
            cache_write_tokens.unwrap_or(0),
            provider_cache_status.as_deref(),
        )
    });
    if let Some(diag) = diagnostic.as_ref() {
        ctx.log
            .record_prefix_diff(diag.summary.clone(), diag.redacted_snippet.clone());
    }

    let _ = ctx.log.append(&LogLine {
        timestamp: chrono::Utc::now().to_rfc3339(),
        mode: ctx.mode,
        route: ctx.route,
        model: model.as_deref(),
        input_tokens: total_input_tokens,
        output_tokens,
        cost_usd,
        preview_cost_usd: ctx.preview_headers.as_ref().and_then(|p| p.cost_usd),
        cache_layer: cache_layer.as_deref(),
        suggested_route: ctx
            .preview_headers
            .as_ref()
            .and_then(|p| p.suggested_route.as_deref()),
        suggested_savings_usd: ctx
            .preview_headers
            .as_ref()
            .and_then(|p| p.suggested_savings_usd),
        realized_savings_usd,
        request_delta_estimate,
        trace_id: ctx.trace_id_header.as_deref(),
        provider_cache_read_tokens: cache_read_tokens,
        provider_cache_write_tokens: cache_write_tokens,
        provider_cache_status: provider_cache_status.as_deref(),
        provider_cache_saved_usd,
        cache_write_surcharge_usd,
        cache_miss_cause: diagnostic.as_ref().map(|d| d.cause.clone()),
        first_divergent_section: diagnostic
            .as_ref()
            .map(|d| d.first_divergent_section.clone()),
        canonicalized_tools: ctx.canonicalized_tools.then_some(true),
        budget_rejected: None,
    });

    if !ctx.no_tui {
        tui::print_live_hud(&ctx.log.snapshot(), ctx.hud);
    }
}

struct ObservedStream<S> {
    inner: Pin<Box<S>>,
    observer: Option<StreamObserver>,
}

impl<S> ObservedStream<S> {
    fn finalize(&mut self) {
        if let Some(observer) = self.observer.take() {
            observer.finish();
        }
    }
}

impl<S, E> Stream for ObservedStream<S>
where
    S: Stream<Item = Result<Bytes, E>> + Send + 'static,
{
    type Item = Result<Bytes, E>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        match this.inner.as_mut().poll_next(cx) {
            Poll::Ready(Some(Ok(chunk))) => {
                if let Some(observer) = this.observer.as_mut() {
                    observer.on_chunk(&chunk);
                }
                Poll::Ready(Some(Ok(chunk)))
            }
            Poll::Ready(Some(Err(err))) => {
                this.finalize();
                Poll::Ready(Some(Err(err)))
            }
            Poll::Ready(None) => {
                this.finalize();
                Poll::Ready(None)
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

impl<S> Drop for ObservedStream<S> {
    fn drop(&mut self) {
        self.finalize();
    }
}

/// Wrap an upstream byte stream into an Axum [`Body`], forwarding every `Bytes`
/// chunk immediately untouched while passively observing usage and cache
/// telemetry for [`SessionLog`] and the live HUD.
pub fn observe_response_body<S, E>(upstream: S, is_sse: bool, ctx: ObservationContext) -> Body
where
    S: Stream<Item = Result<Bytes, E>> + Send + 'static,
    E: Into<Box<dyn std::error::Error + Send + Sync>> + 'static,
{
    let capture = if is_sse {
        CaptureMode::Sse(Box::default())
    } else {
        CaptureMode::Json(JsonBodyCapture::default())
    };
    let stream = ObservedStream {
        inner: Box::pin(upstream),
        observer: Some(StreamObserver { capture, ctx }),
    };
    Body::from_stream(stream)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proxy::config::Mode;
    use futures::stream;
    use std::convert::Infallible;

    fn make_ctx(
        log: Arc<SessionLog>,
        provider_hint: &'static str,
        route: &'static str,
        request_model: Option<&str>,
    ) -> ObservationContext {
        ObservationContext {
            log,
            hud: HudConfig {
                is_tty: false,
                color: false,
                session_budget_usd: None,
                enforce_session_budget: false,
                mode: Mode::Bypass,
                show_prefix_diff: false,
            },
            no_tui: true,
            mode: "bypass",
            route,
            provider_hint,
            request_model: request_model.map(str::to_owned),
            cache_layer_header: None,
            trace_id_header: None,
            preview_headers: None,
            header_accounting: crate::proxy::session::gateway_accounting_from_headers(
                &HeaderMap::new(),
            ),
            prefix_tracker: Arc::new(Mutex::new(PrefixTracker::new())),
            prefix_snapshot: None,
            canonicalized_tools: false,
        }
    }

    #[tokio::test]
    async fn anthropic_sse_forwards_bytes_unchanged_and_prices_prompt_cache() {
        let dir = tempfile::tempdir().unwrap();
        let log = Arc::new(SessionLog::new(dir.path()).unwrap());

        let full_sse = concat!(
            "event: message_start\n",
            "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"model\":\"claude-sonnet-4-6-20260101\",\"usage\":{\"input_tokens\":500,\"cache_read_input_tokens\":10000,\"cache_creation_input_tokens\":1000}}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hello\"}}\n\n",
            "event: message_delta\n",
            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":200}}\n\n",
            "event: message_stop\n",
            "data: {\"type\":\"message_stop\"}\n\n"
        );
        // Split awkwardly mid-line to exercise incremental chunk parsing.
        let chunks: Vec<Result<Bytes, Infallible>> = full_sse
            .as_bytes()
            .chunks(17)
            .map(|c| Ok(Bytes::copy_from_slice(c)))
            .collect();

        let body = observe_response_body(
            stream::iter(chunks),
            true,
            make_ctx(log.clone(), "anthropic", "POST /v1/messages", None),
        );
        let collected = axum::body::to_bytes(body, usize::MAX).await.unwrap();
        assert_eq!(collected.as_ref(), full_sse.as_bytes());

        let snap = log.snapshot();
        assert_eq!(snap.requests, 1);
        assert_eq!(
            snap.last_model.as_deref(),
            Some("claude-sonnet-4-6-20260101")
        );
        assert_eq!(snap.provider_cache_read_tokens, 10_000);
        assert_eq!(snap.provider_cache_write_tokens, 1_000);
        assert_eq!(snap.provider_cache_hits, 1);
        assert_eq!(snap.provider_cache_thrash_events, 0);
        assert_eq!(
            snap.last_provider_cache_status.as_deref(),
            Some("hit-and-write")
        );

        // Verify local catalog pricing against claude-sonnet-4-6 ($3/$15, $0.30 read, $3.75 write).
        let expected = estimate_local_cost(
            "anthropic",
            "claude-sonnet-4-6-20260101",
            500,
            200,
            Some(10_000),
            Some(1_000),
            None,
            None,
            true,
        )
        .expect("claude-sonnet-4-6 must price via catalog");
        assert!((snap.total_cost_usd - expected.cost_usd).abs() < 1e-12);
        assert!((snap.provider_cache_saved_usd - expected.provider_cache_saved_usd).abs() < 1e-12);
        assert!(snap.total_cost_usd > 0.0);
        assert!(snap.provider_cache_saved_usd > 0.0);
    }

    #[tokio::test]
    async fn openai_sse_forwards_bytes_and_accounts_cached_tokens() {
        let dir = tempfile::tempdir().unwrap();
        let log = Arc::new(SessionLog::new(dir.path()).unwrap());

        let full_sse = concat!(
            "data: {\"id\":\"chatcmpl-1\",\"model\":\"gpt-5.4\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"}}],\"usage\":null}\n\n",
            "data: {\"id\":\"chatcmpl-1\",\"model\":\"gpt-5.4\",\"choices\":[],\"usage\":{\"prompt_tokens\":8000,\"completion_tokens\":400,\"prompt_tokens_details\":{\"cached_tokens\":6000}}}\n\n",
            "data: [DONE]\n\n"
        );
        let chunks: Vec<Result<Bytes, Infallible>> = full_sse
            .as_bytes()
            .chunks(29)
            .map(|c| Ok(Bytes::copy_from_slice(c)))
            .collect();

        let body = observe_response_body(
            stream::iter(chunks),
            true,
            make_ctx(log.clone(), "openai", "POST /v1/chat/completions", None),
        );
        let collected = axum::body::to_bytes(body, usize::MAX).await.unwrap();
        assert_eq!(collected.as_ref(), full_sse.as_bytes());

        let snap = log.snapshot();
        assert_eq!(snap.requests, 1);
        assert_eq!(snap.last_model.as_deref(), Some("gpt-5.4"));
        assert_eq!(snap.provider_cache_read_tokens, 6_000);
        assert_eq!(snap.provider_cache_write_tokens, 0);
        assert_eq!(snap.provider_cache_hits, 1);
        assert_eq!(snap.last_provider_cache_status.as_deref(), Some("hit"));
        // gpt-5.4: $2.50/M input, $0.25/M cached, $15/M output
        // fresh=2000 -> 0.005, cached=6000 -> 0.0015, out=400 -> 0.006 => total 0.0125
        // saved = 6000 * (2.50 - 0.25) / 1e6 = 0.0135
        assert!((snap.total_cost_usd - 0.0125).abs() < 1e-12);
        assert!((snap.provider_cache_saved_usd - 0.0135).abs() < 1e-12);
    }

    #[tokio::test]
    async fn gateway_tokentrimmer_usage_sse_frame_is_authoritative() {
        let dir = tempfile::tempdir().unwrap();
        let log = Arc::new(SessionLog::new(dir.path()).unwrap());

        let full_sse = concat!(
            "data: {\"id\":\"chatcmpl-1\",\"model\":\"gpt-5.4\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"}}]}\n\n",
            "event: tokentrimmer.usage\n",
            "data: {\"cost_usd\":0.0042,\"baseline_cost_usd\":0.0100,\"saved_usd\":0.0038,\"provider_cache_saved_usd\":0.0020,\"cache_bust_usd\":0.0,\"summarizer_tax_usd\":0.0,\"input_tokens\":1000,\"output_tokens\":50,\"provider_cache_read_tokens\":800,\"provider_cache_write_tokens\":0,\"provider_cache_status\":\"hit\"}\n\n",
            "data: [DONE]\n\n"
        );
        let chunks: Vec<Result<Bytes, Infallible>> =
            vec![Ok(Bytes::from_static(full_sse.as_bytes()))];

        let body = observe_response_body(
            stream::iter(chunks),
            true,
            make_ctx(
                log.clone(),
                "openai",
                "POST /v1/chat/completions",
                Some("gpt-5.4"),
            ),
        );
        let collected = axum::body::to_bytes(body, usize::MAX).await.unwrap();
        assert_eq!(collected.as_ref(), full_sse.as_bytes());

        let snap = log.snapshot();
        assert_eq!(snap.requests, 1);
        assert!((snap.total_cost_usd - 0.0042).abs() < 1e-12);
        assert!((snap.provider_cache_saved_usd - 0.0020).abs() < 1e-12);
        assert_eq!(snap.provider_cache_read_tokens, 800);
        assert_eq!(snap.provider_cache_hits, 1);
        assert_eq!(snap.measured_request_deltas, 1);
        assert!((snap.total_signed_request_delta_usd - 0.0038).abs() < 1e-12);
    }

    #[tokio::test]
    async fn non_streaming_bypass_json_parses_usage_and_prices_locally() {
        let dir = tempfile::tempdir().unwrap();
        let log = Arc::new(SessionLog::new(dir.path()).unwrap());

        let json_body = serde_json::json!({
            "id": "msg_123",
            "model": "claude-haiku-4-5",
            "content": [{"type": "text", "text": "hello"}],
            "usage": {
                "input_tokens": 1000,
                "output_tokens": 200,
                "cache_read_input_tokens": 4000,
                "cache_creation_input_tokens": 0
            }
        })
        .to_string();

        let chunks: Vec<Result<Bytes, Infallible>> = json_body
            .as_bytes()
            .chunks(23)
            .map(|c| Ok(Bytes::copy_from_slice(c)))
            .collect();

        let body = observe_response_body(
            stream::iter(chunks),
            false,
            make_ctx(log.clone(), "anthropic", "POST /v1/messages", None),
        );
        let collected = axum::body::to_bytes(body, usize::MAX).await.unwrap();
        assert_eq!(collected.as_ref(), json_body.as_bytes());

        let snap = log.snapshot();
        assert_eq!(snap.requests, 1);
        assert_eq!(snap.last_model.as_deref(), Some("claude-haiku-4-5"));
        assert_eq!(snap.provider_cache_read_tokens, 4_000);
        assert_eq!(snap.provider_cache_hits, 1);
        assert!(snap.total_cost_usd > 0.0);
        assert!(snap.provider_cache_saved_usd > 0.0);
    }

    #[tokio::test]
    async fn thrash_is_detected_when_cache_writes_exceed_reads() {
        let dir = tempfile::tempdir().unwrap();
        let log = Arc::new(SessionLog::new(dir.path()).unwrap());

        let full_sse = concat!(
            "event: message_start\n",
            "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_2\",\"model\":\"claude-sonnet-4-6\",\"usage\":{\"input_tokens\":100,\"cache_read_input_tokens\":300,\"cache_creation_input_tokens\":5000}}}\n\n",
            "event: message_delta\n",
            "data: {\"type\":\"message_delta\",\"usage\":{\"output_tokens\":50}}\n\n"
        );
        let chunks: Vec<Result<Bytes, Infallible>> =
            vec![Ok(Bytes::from_static(full_sse.as_bytes()))];

        let body = observe_response_body(
            stream::iter(chunks),
            true,
            make_ctx(log.clone(), "anthropic", "POST /v1/messages", None),
        );
        let _ = axum::body::to_bytes(body, usize::MAX).await.unwrap();

        let snap = log.snapshot();
        assert_eq!(snap.provider_cache_thrash_events, 1);
        assert_eq!(snap.last_provider_cache_status.as_deref(), Some("thrash"));
        // claude-sonnet-4-6 ($3/M input, $0.30/M read, $3.75/M write):
        // prompt_tokens = 100 + 300 + 5000 = 5400 -> uncached = 0.0162
        // actual prompt = (100*3.0 + 300*0.30 + 5000*3.75) / 1e6 = 0.01914
        // net surcharge = 0.01914 - 0.0162 = 0.00294
        assert!(
            (snap.thrash_write_surcharge_usd - 0.00294).abs() < 1e-12,
            "expected thrash_write_surcharge_usd == 0.00294, got {}",
            snap.thrash_write_surcharge_usd
        );
        assert_eq!(snap.provider_cache_saved_usd, 0.0);
        let body_log = std::fs::read_to_string(log.path()).unwrap();
        assert!(
            body_log.contains("\"cache_write_surcharge_usd\":"),
            "log = {body_log}"
        );
    }

    #[test]
    fn estimate_local_cost_reports_write_surcharge_only_when_writes_outweigh_reads() {
        // Thrash / net-surcharge turn: 300 read, 5000 write on claude-sonnet-4-6.
        let thrash = estimate_local_cost(
            "anthropic",
            "claude-sonnet-4-6",
            100,
            50,
            Some(300),
            Some(5_000),
            None,
            None,
            true,
        )
        .expect("claude-sonnet-4-6 must price");
        assert_eq!(thrash.provider_cache_saved_usd, 0.0);
        assert!((thrash.cache_write_surcharge_usd - 0.00294).abs() < 1e-12);

        // Net-positive hit-and-write turn: 10000 read, 1000 write -> savings > 0, surcharge == 0.
        let hit_and_write = estimate_local_cost(
            "anthropic",
            "claude-sonnet-4-6",
            500,
            200,
            Some(10_000),
            Some(1_000),
            None,
            None,
            true,
        )
        .expect("claude-sonnet-4-6 must price");
        assert!(hit_and_write.provider_cache_saved_usd > 0.0);
        assert_eq!(hit_and_write.cache_write_surcharge_usd, 0.0);

        // Pure non-cache turn: surcharge == 0.
        let no_cache = estimate_local_cost(
            "anthropic",
            "claude-sonnet-4-6",
            1_000,
            200,
            None,
            None,
            None,
            None,
            true,
        )
        .expect("claude-sonnet-4-6 must price");
        assert_eq!(no_cache.provider_cache_saved_usd, 0.0);
        assert_eq!(no_cache.cache_write_surcharge_usd, 0.0);
    }

    #[tokio::test]
    async fn aborted_stream_flushes_partial_observation_once_on_drop() {
        use futures::StreamExt;

        let dir = tempfile::tempdir().unwrap();
        let log = Arc::new(SessionLog::new(dir.path()).unwrap());

        let chunk1 = Bytes::from_static(
            b"event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_3\",\"model\":\"claude-sonnet-4-6\",\"usage\":{\"input_tokens\":100,\"cache_read_input_tokens\":2000}}}\n\n",
        );
        let chunk2 = Bytes::from_static(
            b"event: message_delta\ndata: {\"type\":\"message_delta\",\"usage\":{\"output_tokens\":500}}\n\n",
        );

        let body = observe_response_body(
            stream::iter(vec![Ok::<Bytes, Infallible>(chunk1.clone()), Ok(chunk2)]),
            true,
            make_ctx(log.clone(), "anthropic", "POST /v1/messages", None),
        );

        // Read only the first chunk, then drop the body before EOF (simulating client abort).
        let mut data_stream = body.into_data_stream();
        let first = data_stream.next().await.unwrap().unwrap();
        assert_eq!(first, chunk1);
        drop(data_stream);

        let snap = log.snapshot();
        assert_eq!(snap.requests, 1, "Drop must flush observation exactly once");
        assert_eq!(snap.provider_cache_read_tokens, 2_000);
        assert_eq!(snap.last_provider_cache_status.as_deref(), Some("hit"));
        assert!(snap.total_cost_usd > 0.0);
    }

    #[tokio::test]
    async fn oversized_sse_line_is_bounded_without_dropping_later_usage_or_mutating_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let log = Arc::new(SessionLog::new(dir.path()).unwrap());

        let huge_text = "x".repeat(MAX_SSE_LINE_BYTES + 4096);
        let full_sse = format!(
            "event: message_start\n\
             data: {{\"type\":\"message_start\",\"message\":{{\"id\":\"msg_4\",\"model\":\"claude-sonnet-4-6\",\"usage\":{{\"input_tokens\":100,\"cache_read_input_tokens\":1000}}}}}}\n\n\
             event: content_block_delta\n\
             data: {{\"type\":\"content_block_delta\",\"delta\":{{\"type\":\"text_delta\",\"text\":\"{huge_text}\"}}}}\n\n\
             event: message_delta\n\
             data: {{\"type\":\"message_delta\",\"usage\":{{\"output_tokens\":75}}}}\n\n"
        );
        let chunks: Vec<Result<Bytes, Infallible>> = vec![Ok(Bytes::from(full_sse.clone()))];

        let body = observe_response_body(
            stream::iter(chunks),
            true,
            make_ctx(log.clone(), "anthropic", "POST /v1/messages", None),
        );
        let collected = axum::body::to_bytes(body, usize::MAX).await.unwrap();
        assert_eq!(collected.as_ref(), full_sse.as_bytes());

        let snap = log.snapshot();
        assert_eq!(snap.requests, 1);
        assert_eq!(snap.provider_cache_read_tokens, 1_000);
        let log_contents = std::fs::read_to_string(log.path()).unwrap();
        assert!(
            log_contents.contains("\"output_tokens\":75"),
            "log = {log_contents}"
        );
    }

    #[tokio::test]
    async fn openai_responses_sse_forwards_bytes_and_prices_inclusive_cached_tokens() {
        let dir = tempfile::tempdir().unwrap();
        let log = Arc::new(SessionLog::new(dir.path()).unwrap());

        let full_sse = concat!(
            "event: response.created\n",
            "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_1\",\"object\":\"response\",\"status\":\"in_progress\",\"model\":\"gpt-5.4\"}}\n\n",
            "event: response.in_progress\n",
            "data: {\"type\":\"response.in_progress\",\"response\":{\"id\":\"resp_1\",\"object\":\"response\",\"status\":\"in_progress\",\"model\":\"gpt-5.4\"}}\n\n",
            "event: response.output_text.delta\n",
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"hello codex\"}\n\n",
            "event: response.completed\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_1\",\"object\":\"response\",\"status\":\"completed\",\"model\":\"gpt-5.4\",\"usage\":{\"input_tokens\":8000,\"input_tokens_details\":{\"cached_tokens\":6000},\"output_tokens\":400,\"total_tokens\":8400}}}\n\n"
        );
        // Split awkwardly across boundaries to exercise incremental SSE framing.
        let chunks: Vec<Result<Bytes, Infallible>> = full_sse
            .as_bytes()
            .chunks(19)
            .map(|c| Ok(Bytes::copy_from_slice(c)))
            .collect();

        let body = observe_response_body(
            stream::iter(chunks),
            true,
            make_ctx(log.clone(), "openai", "POST /v1/responses", None),
        );
        let collected = axum::body::to_bytes(body, usize::MAX).await.unwrap();
        assert_eq!(collected.as_ref(), full_sse.as_bytes());

        let snap = log.snapshot();
        assert_eq!(snap.requests, 1);
        assert_eq!(snap.last_model.as_deref(), Some("gpt-5.4"));
        assert_eq!(snap.provider_cache_read_tokens, 6_000);
        assert_eq!(snap.provider_cache_write_tokens, 0);
        assert_eq!(snap.provider_cache_hits, 1);
        assert_eq!(snap.last_provider_cache_status.as_deref(), Some("hit"));
        // gpt-5.4 ($2.50/M input, $0.25/M cached, $15/M output), inclusive input_tokens=8000:
        // fresh=2000 -> 0.005, cached=6000 -> 0.0015, out=400 -> 0.006 => total 0.0125
        // saved = 6000 * (2.50 - 0.25) / 1e6 = 0.0135
        assert!((snap.total_cost_usd - 0.0125).abs() < 1e-12);
        assert!((snap.provider_cache_saved_usd - 0.0135).abs() < 1e-12);

        let log_contents = std::fs::read_to_string(log.path()).unwrap();
        assert!(
            log_contents.contains("\"route\":\"POST /v1/responses\""),
            "log = {log_contents}"
        );
        // Inclusive input_tokens must be logged as 8000 (NOT 8000 + 6000 = 14000).
        assert!(
            log_contents.contains("\"input_tokens\":8000"),
            "log = {log_contents}"
        );
        assert!(
            log_contents.contains("\"output_tokens\":400"),
            "log = {log_contents}"
        );
    }

    #[tokio::test]
    async fn openai_responses_sse_handles_incomplete_and_authoritative_gateway_usage() {
        let dir = tempfile::tempdir().unwrap();
        let log = Arc::new(SessionLog::new(dir.path()).unwrap());

        // Case 1: response.incomplete carries usage, inheriting model from response.created.
        let incomplete_sse = concat!(
            "event: response.created\n",
            "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_2\",\"model\":\"gpt-5.4\"}}\n\n",
            "event: response.incomplete\n",
            "data: {\"type\":\"response.incomplete\",\"response\":{\"id\":\"resp_2\",\"usage\":{\"input_tokens\":4000,\"input_tokens_details\":{\"cached_tokens\":2000},\"output_tokens\":100}}}\n\n"
        );
        let body = observe_response_body(
            stream::iter(vec![Ok::<Bytes, Infallible>(Bytes::from_static(
                incomplete_sse.as_bytes(),
            ))]),
            true,
            make_ctx(log.clone(), "openai", "POST /v1/responses", None),
        );
        let collected = axum::body::to_bytes(body, usize::MAX).await.unwrap();
        assert_eq!(collected.as_ref(), incomplete_sse.as_bytes());

        let snap = log.snapshot();
        assert_eq!(snap.requests, 1);
        assert_eq!(snap.last_model.as_deref(), Some("gpt-5.4"));
        assert_eq!(snap.provider_cache_read_tokens, 2_000);
        // fresh=2000 -> 0.005, cached=2000 -> 0.0005, out=100 -> 0.0015 => 0.0070
        assert!((snap.total_cost_usd - 0.0070).abs() < 1e-12);

        // Case 2: event: tokentrimmer.usage remains authoritative on /v1/responses streams.
        let gw_sse = concat!(
            "event: response.completed\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_3\",\"model\":\"gpt-5.4\",\"usage\":{\"input_tokens\":8000,\"input_tokens_details\":{\"cached_tokens\":6000},\"output_tokens\":400}}}\n\n",
            "event: tokentrimmer.usage\n",
            "data: {\"cost_usd\":0.0099,\"provider_cache_saved_usd\":0.0111,\"input_tokens\":8000,\"output_tokens\":400,\"provider_cache_read_tokens\":6000,\"provider_cache_status\":\"hit\"}\n\n"
        );
        let body2 = observe_response_body(
            stream::iter(vec![Ok::<Bytes, Infallible>(Bytes::from_static(
                gw_sse.as_bytes(),
            ))]),
            true,
            make_ctx(log.clone(), "openai", "POST /v1/responses", Some("gpt-5.4")),
        );
        let _ = axum::body::to_bytes(body2, usize::MAX).await.unwrap();
        let snap2 = log.snapshot();
        assert_eq!(snap2.requests, 2);
        assert!((snap2.total_cost_usd - (0.0070 + 0.0099)).abs() < 1e-12);
    }

    #[tokio::test]
    async fn non_streaming_openai_responses_json_is_not_misparsed_as_anthropic() {
        let dir = tempfile::tempdir().unwrap();
        let log = Arc::new(SessionLog::new(dir.path()).unwrap());

        let json_body = serde_json::json!({
            "id": "resp_nonstream_1",
            "object": "response",
            "model": "gpt-5.4",
            "output": [{"type": "message", "content": [{"type": "output_text", "text": "done"}]}],
            "usage": {
                "input_tokens": 8000,
                "output_tokens": 400,
                "input_tokens_details": {
                    "cached_tokens": 6000
                },
                "total_tokens": 8400
            }
        })
        .to_string();

        let chunks: Vec<Result<Bytes, Infallible>> = json_body
            .as_bytes()
            .chunks(29)
            .map(|c| Ok(Bytes::copy_from_slice(c)))
            .collect();

        let body = observe_response_body(
            stream::iter(chunks),
            false,
            make_ctx(log.clone(), "openai", "POST /v1/responses", None),
        );
        let collected = axum::body::to_bytes(body, usize::MAX).await.unwrap();
        assert_eq!(collected.as_ref(), json_body.as_bytes());

        let snap = log.snapshot();
        assert_eq!(snap.requests, 1);
        assert_eq!(snap.last_model.as_deref(), Some("gpt-5.4"));
        assert_eq!(snap.provider_cache_read_tokens, 6_000);
        assert_eq!(snap.provider_cache_write_tokens, 0);
        assert_eq!(snap.provider_cache_hits, 1);
        assert_eq!(snap.last_provider_cache_status.as_deref(), Some("hit"));
        // Inclusive pricing: 0.0125 total cost, 0.0135 cache savings
        // (Anthropic mis-parse would have dropped cached_tokens or double-counted them).
        assert!((snap.total_cost_usd - 0.0125).abs() < 1e-12);
        assert!((snap.provider_cache_saved_usd - 0.0135).abs() < 1e-12);

        let log_contents = std::fs::read_to_string(log.path()).unwrap();
        assert!(
            log_contents.contains("\"input_tokens\":8000"),
            "Responses API input_tokens must remain inclusive (8000): {log_contents}"
        );

        // Also verify fallback when `object` and `input_tokens_details` are omitted
        // under `provider_hint == "openai"`.
        let minimal_json = serde_json::json!({
            "model": "gpt-5.4",
            "usage": {
                "input_tokens": 2000,
                "output_tokens": 400
            }
        })
        .to_string();
        let body2 = observe_response_body(
            stream::iter(vec![Ok::<Bytes, Infallible>(Bytes::from(minimal_json))]),
            false,
            make_ctx(log.clone(), "openai", "POST /v1/responses", None),
        );
        let _ = axum::body::to_bytes(body2, usize::MAX).await.unwrap();
        let snap2 = log.snapshot();
        assert_eq!(snap2.requests, 2);
        // 2000 * 2.50 / 1e6 + 400 * 15.0 / 1e6 = 0.005 + 0.006 = 0.011
        assert!((snap2.total_cost_usd - (0.0125 + 0.011)).abs() < 1e-12);
    }

    #[test]
    fn unknown_model_returns_none_without_fabricating_rates() {
        assert_eq!(
            estimate_local_cost(
                "anthropic",
                "my-unknown-custom-model",
                1000,
                500,
                Some(200),
                None,
                None,
                None,
                true,
            ),
            None
        );
        assert_eq!(
            lookup_model_pricing("openai", "gpt-5.4-custom-finetune"),
            None
        );
        assert!(lookup_model_pricing("openai", "gpt-4o-2024-08-06").is_some());
        assert!(lookup_model_pricing("gemini", "gemini-3.5-flash-001").is_some());
    }

    #[tokio::test]
    async fn gemini_non_streaming_json_parses_usage_metadata_and_prices_from_catalog() {
        let dir = tempfile::tempdir().unwrap();
        let log = Arc::new(SessionLog::new(dir.path()).unwrap());

        let json_body = serde_json::json!({
            "candidates": [
                {
                    "content": { "role": "model", "parts": [{ "text": "hello gemini" }] },
                    "finishReason": "STOP"
                }
            ],
            "usageMetadata": {
                "promptTokenCount": 10000,
                "candidatesTokenCount": 500,
                "cachedContentTokenCount": 8000,
                "totalTokenCount": 10500
            },
            "modelVersion": "gemini-3.5-flash"
        })
        .to_string();

        let chunks: Vec<Result<Bytes, Infallible>> = json_body
            .as_bytes()
            .chunks(31)
            .map(|c| Ok(Bytes::copy_from_slice(c)))
            .collect();

        let body = observe_response_body(
            stream::iter(chunks),
            false,
            make_ctx(
                log.clone(),
                "gemini",
                "POST /v1beta/models",
                Some("gemini-3.5-flash"),
            ),
        );
        let collected = axum::body::to_bytes(body, usize::MAX).await.unwrap();
        assert_eq!(collected.as_ref(), json_body.as_bytes());

        let snap = log.snapshot();
        assert_eq!(snap.requests, 1);
        assert_eq!(snap.last_model.as_deref(), Some("gemini-3.5-flash"));
        assert_eq!(snap.provider_cache_read_tokens, 8_000);
        assert_eq!(snap.provider_cache_write_tokens, 0);
        assert_eq!(snap.provider_cache_hits, 1);
        assert_eq!(snap.last_provider_cache_status.as_deref(), Some("hit"));

        // gemini-3.5-flash: $1.50/M input, $0.15/M cached, $9.00/M output.
        // fresh=2000 -> 0.0030, cached=8000 -> 0.0012, out=500 -> 0.0045 => total 0.0087
        // saved = 8000 * (1.50 - 0.15) / 1e6 = 0.0108
        assert!((snap.total_cost_usd - 0.0087).abs() < 1e-12);
        assert!((snap.provider_cache_saved_usd - 0.0108).abs() < 1e-12);

        let log_contents = std::fs::read_to_string(log.path()).unwrap();
        assert!(
            log_contents.contains("\"input_tokens\":10000"),
            "{log_contents}"
        );
        assert!(
            log_contents.contains("\"output_tokens\":500"),
            "{log_contents}"
        );
        assert!(
            log_contents.contains("\"route\":\"POST /v1beta/models\""),
            "{log_contents}"
        );
    }

    #[tokio::test]
    async fn gemini_sse_stream_forwards_bytes_and_parses_usage_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let log = Arc::new(SessionLog::new(dir.path()).unwrap());

        let full_sse = concat!(
            "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"Hi \"}]}}],\"usageMetadata\":{\"promptTokenCount\":12000,\"candidatesTokenCount\":10,\"cachedContentTokenCount\":10000},\"modelVersion\":\"gemini-3.1-pro\"}\n\n",
            "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"there\"}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":12000,\"candidatesTokenCount\":250,\"cachedContentTokenCount\":10000},\"modelVersion\":\"gemini-3.1-pro\"}\n\n"
        );
        let chunks: Vec<Result<Bytes, Infallible>> = full_sse
            .as_bytes()
            .chunks(23)
            .map(|c| Ok(Bytes::copy_from_slice(c)))
            .collect();

        let body = observe_response_body(
            stream::iter(chunks),
            true,
            make_ctx(
                log.clone(),
                "gemini",
                "POST /v1beta/models",
                Some("gemini-3.1-pro"),
            ),
        );
        let collected = axum::body::to_bytes(body, usize::MAX).await.unwrap();
        assert_eq!(collected.as_ref(), full_sse.as_bytes());

        let snap = log.snapshot();
        assert_eq!(snap.requests, 1);
        assert_eq!(snap.last_model.as_deref(), Some("gemini-3.1-pro"));
        assert_eq!(snap.provider_cache_read_tokens, 10_000);
        assert_eq!(snap.provider_cache_hits, 1);

        // gemini-3.1-pro: $2.00/M input, $0.20/M cached, $12.00/M output.
        // fresh=2000 -> 0.0040, cached=10000 -> 0.0020, out=250 -> 0.0030 => total 0.0090
        // saved = 10000 * (2.00 - 0.20) / 1e6 = 0.0180
        assert!((snap.total_cost_usd - 0.0090).abs() < 1e-12);
        assert!((snap.provider_cache_saved_usd - 0.0180).abs() < 1e-12);
    }
}
