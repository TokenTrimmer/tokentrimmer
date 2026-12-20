//! Per-session cost rollup. Appends one JSONL line per response; aggregates
//! totals for the Ctrl-C banner.

use std::collections::BTreeMap;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use axum::http::HeaderMap;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::proxy::config::Config;

const MAX_CACHE_MISS_CAUSE_KEYS: usize = 32;
const MAX_CACHE_MISS_CAUSE_LEN: usize = 64;

const BASELINE_COST_HEADER: &str = "x-tokentrimmer-baseline-cost-usd";
const COST_HEADER: &str = "x-tokentrimmer-cost-usd";
const LEGACY_SAVED_HEADER: &str = "x-tokentrimmer-saved-usd";
const PROVIDER_CACHE_SAVED_HEADER: &str = "x-tokentrimmer-provider-cache-saved-usd";
const PROVIDER_CACHE_READ_TOKENS_HEADER: &str = "x-tokentrimmer-provider-cache-read-tokens";
const PROVIDER_CACHE_WRITE_TOKENS_HEADER: &str = "x-tokentrimmer-provider-cache-write-tokens";
const PROVIDER_CACHE_STATUS_HEADER: &str = "x-tokentrimmer-provider-cache-status";
const MODEL_USED_HEADER: &str = "x-tokentrimmer-model-used";
const CACHE_BUST_HEADER: &str = "x-tokentrimmer-cache-bust-usd";
const SUMMARIZER_TAX_HEADER: &str = "x-tokentrimmer-summarizer-tax-usd";

/// Deterministic prompt-cache status classification matching `tt-core::routes::chat`.
#[must_use]
pub(crate) fn classify_provider_cache_status(
    read_tokens: u64,
    write_tokens: u64,
) -> Option<&'static str> {
    match (read_tokens, write_tokens) {
        (0, 0) => None,
        (r, 0) if r > 0 => Some("hit"),
        (0, w) if w > 0 => Some("write"),
        (r, w) if r >= w => Some("hit-and-write"),
        _ => Some("thrash"),
    }
}

/// Normalize a provider-cache status token from headers or SSE frames into the
/// canonical lowercase vocabulary (`hit` | `hit-and-write` | `write` | `thrash`).
#[must_use]
pub(crate) fn normalize_provider_cache_status(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "hit" => Some("hit"),
        "hit-and-write" => Some("hit-and-write"),
        "write" => Some("write"),
        "thrash" => Some("thrash"),
        _ => None,
    }
}

/// The proxy's stable JSONL projection of the shared request-delta estimate.
///
/// Its field names predate the first-party client type, so this intentionally
/// remains a serialization adapter. All validation and five-component math
/// comes from [`tt_client::RequestDeltaEstimate`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum RequestDeltaEstimate {
    Measured {
        baseline_usd: f64,
        cost_usd: f64,
        provider_cache_saved_usd: f64,
        cache_bust_penalty_usd: f64,
        summarizer_tax_usd: f64,
        signed_usd: f64,
        positive_usd: f64,
        regression_usd: f64,
    },
    #[default]
    Unmeasured,
}

impl From<tt_client::RequestDeltaEstimate> for RequestDeltaEstimate {
    fn from(estimate: tt_client::RequestDeltaEstimate) -> Self {
        match estimate {
            tt_client::RequestDeltaEstimate::Measured {
                baseline_cost_usd,
                cost_usd,
                provider_cache_saved_usd,
                cache_bust_usd,
                summarizer_tax_usd,
                signed_usd,
                positive_usd,
                regression_usd,
            } => Self::Measured {
                baseline_usd: baseline_cost_usd,
                cost_usd,
                provider_cache_saved_usd,
                cache_bust_penalty_usd: cache_bust_usd,
                summarizer_tax_usd,
                signed_usd,
                positive_usd,
                regression_usd,
            },
            tt_client::RequestDeltaEstimate::Unmeasured => Self::Unmeasured,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct GatewayAccounting {
    pub cost_usd: Option<f64>,
    /// Compatibility-only positive header retained for existing JSONL readers.
    /// It is not the signed request-delta metric or invoice reconciliation.
    pub realized_savings_usd: Option<f64>,
    pub request_delta_estimate: RequestDeltaEstimate,
    pub provider_cache_read_tokens: Option<u64>,
    pub provider_cache_write_tokens: Option<u64>,
    pub provider_cache_status: Option<String>,
    pub provider_cache_saved_usd: Option<f64>,
    pub model_used: Option<String>,
}

/// Parse only finite, non-negative gateway money headers. A missing or invalid
/// request-delta component is deliberately unmeasured rather than zero-filled.
pub fn gateway_accounting_from_headers(headers: &HeaderMap) -> GatewayAccounting {
    let cost_usd = nonnegative_finite_header(headers, COST_HEADER);
    let realized_savings_usd = nonnegative_finite_header(headers, LEGACY_SAVED_HEADER);
    let provider_cache_saved_usd = nonnegative_finite_header(headers, PROVIDER_CACHE_SAVED_HEADER);
    let provider_cache_read_tokens = u64_header(headers, PROVIDER_CACHE_READ_TOKENS_HEADER);
    let provider_cache_write_tokens = u64_header(headers, PROVIDER_CACHE_WRITE_TOKENS_HEADER);
    let provider_cache_status = headers
        .get(PROVIDER_CACHE_STATUS_HEADER)
        .and_then(|value| value.to_str().ok())
        .and_then(normalize_provider_cache_status)
        .or_else(|| {
            classify_provider_cache_status(
                provider_cache_read_tokens.unwrap_or(0),
                provider_cache_write_tokens.unwrap_or(0),
            )
        })
        .map(str::to_owned);
    let model_used = non_empty_string_header(headers, MODEL_USED_HEADER);
    let request_delta_estimate = tt_client::RequestDeltaEstimate::from_components(
        nonnegative_finite_header(headers, BASELINE_COST_HEADER),
        cost_usd,
        provider_cache_saved_usd,
        nonnegative_finite_header(headers, CACHE_BUST_HEADER),
        nonnegative_finite_header(headers, SUMMARIZER_TAX_HEADER),
    )
    .into();

    GatewayAccounting {
        cost_usd,
        realized_savings_usd,
        request_delta_estimate,
        provider_cache_read_tokens,
        provider_cache_write_tokens,
        provider_cache_status,
        provider_cache_saved_usd,
        model_used,
    }
}

fn nonnegative_finite_header(headers: &HeaderMap, name: &str) -> Option<f64> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<f64>().ok())
        .filter(|value| value.is_finite() && *value >= 0.0)
        // Normalize negative zero so JSONL and rollups never render `-0.0`.
        .map(|value| if value == 0.0 { 0.0 } else { value })
}

fn u64_header(headers: &HeaderMap, name: &str) -> Option<u64> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<u64>().ok())
}

fn non_empty_string_header(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

fn sanitize_miss_cause_key(raw: &str) -> Option<String> {
    let head = raw
        .trim()
        .split(|c: char| c.is_control() || c.is_whitespace())
        .next()
        .unwrap_or("");
    let sanitized: String = head
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .take(MAX_CACHE_MISS_CAUSE_LEN)
        .collect();
    (!sanitized.is_empty()).then_some(sanitized)
}

#[derive(Debug, Clone)]
pub struct Rollup {
    pub started_at: DateTime<Utc>,
    pub requests: u32,
    pub total_cost_usd: f64,
    /// Compatibility rollup of the legacy positive-only `realized_savings_usd`
    /// field. Do not use this as the signed request-delta total.
    pub total_savings_usd: f64,
    pub cache_hits: u32,
    pub suggested_savings_usd: f64,
    pub measured_request_deltas: u32,
    pub unmeasured_request_deltas: u32,
    pub total_signed_request_delta_usd: f64,
    pub total_positive_request_delta_usd: f64,
    pub total_regression_request_delta_usd: f64,
    pub provider_cache_read_tokens: u64,
    pub provider_cache_write_tokens: u64,
    pub provider_cache_hits: u32,
    pub provider_cache_writes: u32,
    pub provider_cache_thrash_events: u32,
    pub provider_cache_saved_usd: f64,
    /// Cumulative extra USD paid above uncached baseline due to prompt-cache
    /// write surcharges when cache reads did not pay back the write premium.
    pub thrash_write_surcharge_usd: f64,
    /// Bounded tally (at most 32 distinct sanitized keys) of value-free
    /// prompt-cache miss/thrash root causes seen in this session.
    pub cache_miss_cause_counts: BTreeMap<String, u32>,
    /// Most recent sanitized prompt-cache miss/thrash cause code recorded in
    /// this session (matches `last_prefix_diff_summary`).
    pub last_cache_miss_cause: Option<String>,
    pub last_provider_cache_status: Option<String>,
    pub last_model: Option<String>,
    pub budget_rejections: u32,
    pub canonicalized_requests: u32,
    pub last_prefix_diff_summary: Option<String>,
    pub last_prefix_diff_snippet: Option<String>,
}

impl Default for Rollup {
    fn default() -> Self {
        Self {
            started_at: Utc::now(),
            requests: 0,
            total_cost_usd: 0.0,
            total_savings_usd: 0.0,
            cache_hits: 0,
            suggested_savings_usd: 0.0,
            measured_request_deltas: 0,
            unmeasured_request_deltas: 0,
            total_signed_request_delta_usd: 0.0,
            total_positive_request_delta_usd: 0.0,
            total_regression_request_delta_usd: 0.0,
            provider_cache_read_tokens: 0,
            provider_cache_write_tokens: 0,
            provider_cache_hits: 0,
            provider_cache_writes: 0,
            provider_cache_thrash_events: 0,
            provider_cache_saved_usd: 0.0,
            thrash_write_surcharge_usd: 0.0,
            cache_miss_cause_counts: BTreeMap::new(),
            last_cache_miss_cause: None,
            last_provider_cache_status: None,
            last_model: None,
            budget_rejections: 0,
            canonicalized_requests: 0,
            last_prefix_diff_summary: None,
            last_prefix_diff_snippet: None,
        }
    }
}

impl Rollup {
    /// Ratio of provider prompt-cache read tokens to total prompt-cache tokens
    /// (`read / (read + write)`), or `None` when no cache activity has occurred.
    #[must_use]
    pub fn provider_cache_hit_ratio(&self) -> Option<f64> {
        let total = self
            .provider_cache_read_tokens
            .saturating_add(self.provider_cache_write_tokens);
        if total == 0 {
            None
        } else {
            Some(self.provider_cache_read_tokens as f64 / total as f64)
        }
    }

    /// Fraction of `budget_usd` consumed (`total_cost_usd / budget_usd`),
    /// or `None` when `budget_usd` is not positive/finite.
    #[must_use]
    pub fn budget_utilization(&self, budget_usd: f64) -> Option<f64> {
        if !budget_usd.is_finite() || budget_usd <= 0.0 {
            return None;
        }
        Some((self.total_cost_usd / budget_usd).max(0.0))
    }

    /// Remaining USD under `budget_usd` (floored at `0.0`), or `None` when
    /// `budget_usd` is not positive/finite.
    #[must_use]
    pub fn budget_remaining(&self, budget_usd: f64) -> Option<f64> {
        if !budget_usd.is_finite() || budget_usd <= 0.0 {
            return None;
        }
        Some((budget_usd - self.total_cost_usd).max(0.0))
    }

    /// Most frequent prompt-cache miss/thrash cause in this session, with a
    /// deterministic lexicographical tiebreak by cause key.
    #[must_use]
    pub fn top_miss_cause(&self) -> Option<(&str, u32)> {
        let mut best: Option<(&str, u32)> = None;
        for (cause, &count) in &self.cache_miss_cause_counts {
            if count == 0 {
                continue;
            }
            match best {
                Some((best_cause, best_count))
                    if count < best_count
                        || (count == best_count && cause.as_str() >= best_cause) => {}
                _ => best = Some((cause.as_str(), count)),
            }
        }
        best
    }
}

/// Strictly value-free live status snapshot served on loopback `GET /__tt/status`.
///
/// Privacy invariant: MUST NEVER contain `last_prefix_diff_snippet`, raw HTTP
/// headers, API keys, user prompts, or response text.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ProxyStatusSnapshot {
    pub running: bool,
    pub mode: String,
    pub uptime_secs: u64,
    pub requests: u64,
    pub total_cost_usd: f64,
    pub session_budget_usd: Option<f64>,
    pub budget_utilization_pct: Option<f64>,
    pub budget_remaining_usd: Option<f64>,
    pub budget_rejections: u64,
    pub provider_cache_read_tokens: u64,
    pub provider_cache_write_tokens: u64,
    pub provider_cache_hit_ratio: Option<f64>,
    pub provider_cache_saved_usd: f64,
    pub thrash_events: u64,
    pub thrash_write_surcharge_usd: f64,
    pub last_provider_cache_status: Option<String>,
    pub last_model: Option<String>,
    pub top_miss_cause: Option<String>,
    pub last_prefix_diff_summary: Option<String>,
    #[serde(default)]
    pub canonicalized_requests: u64,
}

/// Build a strictly value-free [`ProxyStatusSnapshot`] from an in-memory
/// [`Rollup`] and proxy [`Config`].
#[must_use]
pub fn build_status_snapshot(rollup: &Rollup, config: &Config) -> ProxyStatusSnapshot {
    let uptime_secs = Utc::now()
        .signed_duration_since(rollup.started_at)
        .num_seconds()
        .max(0) as u64;
    let session_budget_usd = config
        .session_budget_usd
        .filter(|b| b.is_finite() && *b > 0.0);
    let budget_utilization_pct = session_budget_usd
        .and_then(|budget| rollup.budget_utilization(budget))
        .map(|u| u * 100.0);
    let budget_remaining_usd =
        session_budget_usd.and_then(|budget| rollup.budget_remaining(budget));

    ProxyStatusSnapshot {
        running: true,
        mode: config.mode.to_string(),
        uptime_secs,
        requests: u64::from(rollup.requests),
        total_cost_usd: rollup.total_cost_usd,
        session_budget_usd,
        budget_utilization_pct,
        budget_remaining_usd,
        budget_rejections: u64::from(rollup.budget_rejections),
        provider_cache_read_tokens: rollup.provider_cache_read_tokens,
        provider_cache_write_tokens: rollup.provider_cache_write_tokens,
        provider_cache_hit_ratio: rollup.provider_cache_hit_ratio(),
        provider_cache_saved_usd: rollup.provider_cache_saved_usd,
        thrash_events: u64::from(rollup.provider_cache_thrash_events),
        thrash_write_surcharge_usd: rollup.thrash_write_surcharge_usd,
        last_provider_cache_status: rollup.last_provider_cache_status.clone(),
        last_model: rollup.last_model.clone(),
        top_miss_cause: rollup.top_miss_cause().map(|(cause, _)| cause.to_owned()),
        last_prefix_diff_summary: rollup.last_prefix_diff_summary.clone(),
        canonicalized_requests: u64::from(rollup.canonicalized_requests),
    }
}

/// Strictly value-free machine-readable end-of-session summary written by
/// `tt proxy run --summary-json <PATH>`.
///
/// Privacy invariant: MUST NEVER contain prompt text, response bodies,
/// `last_prefix_diff_snippet`, raw HTTP headers, or API keys.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RunSummaryJson {
    pub exit_code: i32,
    pub duration_secs: f64,
    pub requests: u64,
    pub total_cost_usd: f64,
    pub provider_cache_hit_ratio: Option<f64>,
    pub provider_cache_saved_usd: f64,
    pub thrash_events: u64,
    pub thrash_write_surcharge_usd: f64,
    pub canonicalized_requests: u64,
    pub budget_rejections: u64,
    pub top_miss_cause: Option<String>,
    pub trace_path: Option<String>,
}

/// Build a strictly value-free [`RunSummaryJson`] from an in-memory [`Rollup`],
/// child exit code, elapsed duration, and optional dedicated `--trace-out` path.
#[must_use]
pub fn build_run_summary_json(
    rollup: &Rollup,
    exit_code: i32,
    duration_secs: f64,
    trace_path: Option<&Path>,
) -> RunSummaryJson {
    let sanitized_duration = if duration_secs.is_finite() && duration_secs >= 0.0 {
        if duration_secs == 0.0 {
            0.0
        } else {
            duration_secs
        }
    } else {
        0.0
    };
    RunSummaryJson {
        exit_code,
        duration_secs: sanitized_duration,
        requests: u64::from(rollup.requests),
        total_cost_usd: rollup.total_cost_usd,
        provider_cache_hit_ratio: rollup.provider_cache_hit_ratio(),
        provider_cache_saved_usd: rollup.provider_cache_saved_usd,
        thrash_events: u64::from(rollup.provider_cache_thrash_events),
        thrash_write_surcharge_usd: rollup.thrash_write_surcharge_usd,
        canonicalized_requests: u64::from(rollup.canonicalized_requests),
        budget_rejections: u64::from(rollup.budget_rejections),
        top_miss_cause: rollup.top_miss_cause().map(|(cause, _)| cause.to_owned()),
        trace_path: trace_path.map(|p| p.display().to_string()),
    }
}

#[derive(Debug, Serialize)]
pub struct LogLine<'a> {
    pub timestamp: String,
    pub mode: &'a str,
    pub route: &'a str,
    pub model: Option<&'a str>,
    pub input_tokens: Option<u32>,
    pub output_tokens: Option<u32>,
    pub cost_usd: Option<f64>,
    pub preview_cost_usd: Option<f64>,
    pub cache_layer: Option<&'a str>,
    pub suggested_route: Option<&'a str>,
    pub suggested_savings_usd: Option<f64>,
    /// Compatibility-only positive legacy value from
    /// `x-tokentrimmer-saved-usd`. It must not be displayed as a signed delta.
    pub realized_savings_usd: Option<f64>,
    /// The complete signed request-delta estimate, or an explicit unmeasured
    /// state when any component was absent or invalid.
    pub request_delta_estimate: RequestDeltaEstimate,
    pub trace_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_cache_read_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_cache_write_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_cache_status: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_cache_saved_usd: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_write_surcharge_usd: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_miss_cause: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub first_divergent_section: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub canonicalized_tools: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub budget_rejected: Option<bool>,
}

/// Owned, deserializable counterpart to [`LogLine`] matching the exact JSONL
/// schema written by [`SessionLog`]. Missing fields default cleanly so older
/// session logs remain readable across CLI upgrades.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct StoredLogLine {
    pub timestamp: String,
    pub mode: String,
    pub route: String,
    pub model: Option<String>,
    pub input_tokens: Option<u32>,
    pub output_tokens: Option<u32>,
    pub cost_usd: Option<f64>,
    pub preview_cost_usd: Option<f64>,
    pub cache_layer: Option<String>,
    pub suggested_route: Option<String>,
    pub suggested_savings_usd: Option<f64>,
    pub realized_savings_usd: Option<f64>,
    pub request_delta_estimate: RequestDeltaEstimate,
    pub trace_id: Option<String>,
    pub provider_cache_read_tokens: Option<u64>,
    pub provider_cache_write_tokens: Option<u64>,
    pub provider_cache_status: Option<String>,
    pub provider_cache_saved_usd: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_surcharge_usd: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_miss_cause: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_divergent_section: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub canonicalized_tools: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget_rejected: Option<bool>,
}

pub struct SessionLog {
    path: PathBuf,
    trace_out: Option<PathBuf>,
    rollup: Mutex<Rollup>,
}

fn paths_refer_to_same_file(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => false,
    }
}

fn append_atomic_jsonl_line(path: &Path, payload_with_newline: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let mut f = OpenOptions::new().create(true).append(true).open(path)?;
    f.write_all(payload_with_newline)
}

impl SessionLog {
    pub fn new(dir: &Path) -> std::io::Result<Self> {
        Self::new_with_trace_out(dir, None)
    }

    /// Create a [`SessionLog`] writing daily session JSONL lines under `dir`
    /// and optionally mirroring each strictly value-free [`LogLine`] to
    /// `trace_out` (creating parent directories as needed).
    pub fn new_with_trace_out(dir: &Path, trace_out: Option<PathBuf>) -> std::io::Result<Self> {
        std::fs::create_dir_all(dir)?;
        let date = Utc::now().format("%Y-%m-%d").to_string();
        let path = dir.join(format!("{date}.jsonl"));
        if let Some(ref trace_path) = trace_out {
            if let Some(parent) = trace_path.parent() {
                if !parent.as_os_str().is_empty() {
                    std::fs::create_dir_all(parent)?;
                }
            }
            // Validate writability and ensure a dedicated trace file exists even
            // if a wrapped command makes zero LLM requests.
            let _ = OpenOptions::new()
                .create(true)
                .append(true)
                .open(trace_path)?;
        }
        Ok(Self {
            path,
            trace_out,
            rollup: Mutex::new(Rollup::default()),
        })
    }

    pub fn append(&self, line: &LogLine<'_>) -> std::io::Result<()> {
        let mut payload = serde_json::to_string(line).unwrap();
        payload.push('\n');
        let bytes = payload.as_bytes();
        append_atomic_jsonl_line(&self.path, bytes)?;
        if let Some(ref trace_path) = self.trace_out {
            if !paths_refer_to_same_file(&self.path, trace_path) {
                append_atomic_jsonl_line(trace_path, bytes)?;
            }
        }
        let mut r = self.rollup.lock().unwrap();
        r.requests += 1;
        if let Some(cost) = line.cost_usd.filter(|v| v.is_finite() && *v >= 0.0) {
            r.total_cost_usd += cost;
        }
        if matches!(line.cache_layer, Some("hit-l1" | "hit-l2")) {
            r.cache_hits += 1;
        }
        r.suggested_savings_usd += line.suggested_savings_usd.unwrap_or(0.0);
        r.total_savings_usd += line.realized_savings_usd.unwrap_or(0.0);
        match line.request_delta_estimate {
            RequestDeltaEstimate::Measured {
                signed_usd,
                positive_usd,
                regression_usd,
                ..
            } => {
                r.measured_request_deltas += 1;
                r.total_signed_request_delta_usd += signed_usd;
                r.total_positive_request_delta_usd += positive_usd;
                r.total_regression_request_delta_usd += regression_usd;
            }
            RequestDeltaEstimate::Unmeasured => r.unmeasured_request_deltas += 1,
        }
        let read_tokens = line.provider_cache_read_tokens.unwrap_or(0);
        let write_tokens = line.provider_cache_write_tokens.unwrap_or(0);
        r.provider_cache_read_tokens = r.provider_cache_read_tokens.saturating_add(read_tokens);
        r.provider_cache_write_tokens = r.provider_cache_write_tokens.saturating_add(write_tokens);
        if let Some(status) = line
            .provider_cache_status
            .and_then(normalize_provider_cache_status)
            .or_else(|| classify_provider_cache_status(read_tokens, write_tokens))
        {
            match status {
                "hit" | "hit-and-write" => r.provider_cache_hits += 1,
                "write" => r.provider_cache_writes += 1,
                "thrash" => r.provider_cache_thrash_events += 1,
                _ => {}
            }
            r.last_provider_cache_status = Some(status.to_owned());
        }
        if let Some(saved) = line
            .provider_cache_saved_usd
            .filter(|v| v.is_finite() && *v >= 0.0)
        {
            r.provider_cache_saved_usd += saved;
        }
        if let Some(surcharge) = line
            .cache_write_surcharge_usd
            .filter(|v| v.is_finite() && *v > 0.0)
        {
            r.thrash_write_surcharge_usd += surcharge;
        }
        if let Some(cause) = line
            .cache_miss_cause
            .as_deref()
            .and_then(sanitize_miss_cause_key)
        {
            r.last_cache_miss_cause = Some(cause.clone());
            if let Some(count) = r.cache_miss_cause_counts.get_mut(&cause) {
                *count = count.saturating_add(1);
            } else if r.cache_miss_cause_counts.len() < MAX_CACHE_MISS_CAUSE_KEYS {
                r.cache_miss_cause_counts.insert(cause, 1);
            }
        }
        if let Some(model) = line.model.map(str::trim).filter(|m| !m.is_empty()) {
            r.last_model = Some(model.to_owned());
        }
        Ok(())
    }

    pub fn record_budget_rejection(&self) {
        let mut r = self.rollup.lock().unwrap();
        r.budget_rejections += 1;
    }

    pub fn record_canonicalized_request(&self) {
        let mut r = self.rollup.lock().unwrap();
        r.canonicalized_requests += 1;
    }

    /// Record the latest in-memory prefix-diff diagnostic for live HUD display.
    /// Neither the summary nor the redacted diff snippet is written to disk.
    pub fn record_prefix_diff(&self, summary: String, redacted_snippet: Option<String>) {
        let mut r = self.rollup.lock().unwrap();
        r.last_prefix_diff_summary = Some(summary);
        r.last_prefix_diff_snippet = redacted_snippet;
    }

    pub fn snapshot(&self) -> Rollup {
        self.rollup.lock().unwrap().clone()
    }

    pub fn status_snapshot(&self, config: &Config) -> ProxyStatusSnapshot {
        let rollup = self.snapshot();
        build_status_snapshot(&rollup, config)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn trace_path(&self) -> Option<&Path> {
        self.trace_out.as_deref()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn complete_headers() -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(BASELINE_COST_HEADER, "0.0010".parse().unwrap());
        headers.insert(COST_HEADER, "0.0006".parse().unwrap());
        headers.insert(PROVIDER_CACHE_SAVED_HEADER, "0.0001".parse().unwrap());
        headers.insert(CACHE_BUST_HEADER, "0.0001".parse().unwrap());
        headers.insert(SUMMARIZER_TAX_HEADER, "0.0001".parse().unwrap());
        headers.insert(LEGACY_SAVED_HEADER, "0.0001".parse().unwrap());
        headers
    }

    fn log_line(request_delta_estimate: RequestDeltaEstimate) -> LogLine<'static> {
        LogLine {
            timestamp: "ts".into(),
            mode: "gateway",
            route: "POST /v1/messages",
            model: Some("claude-haiku-4-5"),
            input_tokens: Some(10),
            output_tokens: Some(5),
            cost_usd: Some(0.0001),
            preview_cost_usd: Some(0.0001),
            cache_layer: Some("hit-l1"),
            suggested_route: None,
            suggested_savings_usd: None,
            realized_savings_usd: Some(0.0003),
            request_delta_estimate,
            trace_id: Some("t"),
            provider_cache_read_tokens: None,
            provider_cache_write_tokens: None,
            provider_cache_status: None,
            provider_cache_saved_usd: None,
            cache_write_surcharge_usd: None,
            cache_miss_cause: None,
            first_divergent_section: None,
            canonicalized_tools: None,
            budget_rejected: None,
        }
    }

    #[test]
    fn gateway_accounting_requires_all_finite_nonnegative_delta_components() {
        let accounting = gateway_accounting_from_headers(&complete_headers());
        assert_eq!(accounting.cost_usd, Some(0.0006));
        assert_eq!(accounting.realized_savings_usd, Some(0.0001));
        assert_eq!(
            accounting.request_delta_estimate,
            RequestDeltaEstimate::from(tt_client::RequestDeltaEstimate::from_components(
                Some(0.0010),
                Some(0.0006),
                Some(0.0001),
                Some(0.0001),
                Some(0.0001),
            )),
            "proxy header accounting must retain the client estimate semantics"
        );
        match accounting.request_delta_estimate {
            RequestDeltaEstimate::Measured {
                signed_usd,
                positive_usd,
                regression_usd,
                ..
            } => {
                assert!((signed_usd - 0.0001).abs() < 1e-12);
                assert!((positive_usd - 0.0001).abs() < 1e-12);
                assert_eq!(regression_usd, 0.0);
            }
            RequestDeltaEstimate::Unmeasured => panic!("complete component set must be measured"),
        }

        let mut missing = complete_headers();
        missing.remove(SUMMARIZER_TAX_HEADER);
        assert!(matches!(
            gateway_accounting_from_headers(&missing).request_delta_estimate,
            RequestDeltaEstimate::Unmeasured
        ));

        for (header, value) in [
            (BASELINE_COST_HEADER, "not-a-number"),
            (COST_HEADER, "NaN"),
            (PROVIDER_CACHE_SAVED_HEADER, "infinity"),
            (CACHE_BUST_HEADER, "-0.0001"),
            (SUMMARIZER_TAX_HEADER, "-0.0001"),
        ] {
            let mut invalid = complete_headers();
            invalid.insert(header, value.parse().unwrap());
            assert!(matches!(
                gateway_accounting_from_headers(&invalid).request_delta_estimate,
                RequestDeltaEstimate::Unmeasured
            ));
        }

        let mut invalid_legacy = complete_headers();
        invalid_legacy.insert(LEGACY_SAVED_HEADER, "-0.0001".parse().unwrap());
        assert_eq!(
            gateway_accounting_from_headers(&invalid_legacy).realized_savings_usd,
            None
        );
    }

    #[test]
    fn proxy_projection_preserves_client_delta_and_unmeasured_state() {
        let client_estimate = tt_client::RequestDeltaEstimate::from_components(
            Some(0.001),
            Some(0.0008),
            Some(0.0001),
            Some(0.0001),
            Some(0.0002),
        );
        let tt_client::RequestDeltaEstimate::Measured {
            baseline_cost_usd,
            cost_usd,
            provider_cache_saved_usd,
            cache_bust_usd,
            summarizer_tax_usd,
            signed_usd,
            positive_usd,
            regression_usd,
        } = client_estimate
        else {
            panic!("complete components must produce a client estimate");
        };
        assert_eq!(
            RequestDeltaEstimate::from(client_estimate),
            RequestDeltaEstimate::Measured {
                baseline_usd: baseline_cost_usd,
                cost_usd,
                provider_cache_saved_usd,
                cache_bust_penalty_usd: cache_bust_usd,
                summarizer_tax_usd,
                signed_usd,
                positive_usd,
                regression_usd,
            }
        );
        assert_eq!(
            RequestDeltaEstimate::from(tt_client::RequestDeltaEstimate::Unmeasured),
            RequestDeltaEstimate::Unmeasured
        );
    }

    #[test]
    fn jsonl_serialization_keeps_proxy_field_names_for_client_estimates() {
        let measured = RequestDeltaEstimate::from(tt_client::RequestDeltaEstimate::Measured {
            baseline_cost_usd: 0.5,
            cost_usd: 0.75,
            provider_cache_saved_usd: 0.0,
            cache_bust_usd: 0.0,
            summarizer_tax_usd: 0.0,
            signed_usd: -0.25,
            positive_usd: 0.0,
            regression_usd: 0.25,
        });
        let measured_json = serde_json::to_value(log_line(measured)).unwrap();
        let expected_measured = serde_json::json!({
            "state": "measured",
            "baseline_usd": 0.5,
            "cost_usd": 0.75,
            "provider_cache_saved_usd": 0.0,
            "cache_bust_penalty_usd": 0.0,
            "summarizer_tax_usd": 0.0,
            "signed_usd": -0.25,
            "positive_usd": 0.0,
            "regression_usd": 0.25,
        });
        assert_eq!(serde_json::to_value(measured).unwrap(), expected_measured);
        assert_eq!(measured_json["request_delta_estimate"], expected_measured);

        let unmeasured = RequestDeltaEstimate::Unmeasured;
        let unmeasured_json = serde_json::to_value(log_line(unmeasured)).unwrap();
        let expected_unmeasured = serde_json::json!({ "state": "unmeasured" });
        assert_eq!(
            serde_json::to_value(unmeasured).unwrap(),
            expected_unmeasured
        );
        assert_eq!(
            unmeasured_json["request_delta_estimate"],
            expected_unmeasured
        );
    }

    #[test]
    fn append_writes_measured_and_unmeasured_jsonl_and_updates_rollup() {
        let d = tempfile::tempdir().unwrap();
        let log = SessionLog::new(d.path()).unwrap();
        log.append(&log_line(RequestDeltaEstimate::from(
            tt_client::RequestDeltaEstimate::from_components(
                Some(0.001),
                Some(0.0008),
                Some(0.0001),
                Some(0.0001),
                Some(0.0002),
            ),
        )))
        .unwrap();
        log.append(&log_line(RequestDeltaEstimate::Unmeasured))
            .unwrap();
        let r = log.snapshot();
        assert_eq!(r.requests, 2);
        assert_eq!(r.cache_hits, 2);
        assert!((r.total_savings_usd - 0.0006).abs() < 1e-9);
        assert_eq!(r.measured_request_deltas, 1);
        assert_eq!(r.unmeasured_request_deltas, 1);
        assert!((r.total_signed_request_delta_usd + 0.0002).abs() < 1e-12);
        assert_eq!(r.total_positive_request_delta_usd, 0.0);
        assert!((r.total_regression_request_delta_usd - 0.0002).abs() < 1e-12);
        let body = std::fs::read_to_string(log.path()).unwrap();
        assert!(body.contains("claude-haiku-4-5"));
        assert!(body.contains("\"state\":\"measured\""));
        assert!(body.contains("\"state\":\"unmeasured\""));
        assert!(!body.contains("provider_cache_read_tokens"));
        assert!(!body.contains("provider_cache_status"));
        assert_eq!(r.last_model.as_deref(), Some("claude-haiku-4-5"));
    }

    #[test]
    fn gateway_accounting_parses_provider_cache_headers_and_falls_back_to_classification() {
        let mut headers = complete_headers();
        headers.insert(PROVIDER_CACHE_READ_TOKENS_HEADER, "12000".parse().unwrap());
        headers.insert(PROVIDER_CACHE_WRITE_TOKENS_HEADER, "500".parse().unwrap());
        headers.insert(
            PROVIDER_CACHE_STATUS_HEADER,
            "hit-and-write".parse().unwrap(),
        );
        headers.insert(MODEL_USED_HEADER, "claude-sonnet-4-6".parse().unwrap());

        let acc = gateway_accounting_from_headers(&headers);
        assert_eq!(acc.provider_cache_read_tokens, Some(12000));
        assert_eq!(acc.provider_cache_write_tokens, Some(500));
        assert_eq!(acc.provider_cache_status.as_deref(), Some("hit-and-write"));
        assert_eq!(acc.provider_cache_saved_usd, Some(0.0001));
        assert_eq!(acc.model_used.as_deref(), Some("claude-sonnet-4-6"));

        // When status header is omitted, classify deterministically from read/write counts.
        let mut thrash_headers = HeaderMap::new();
        thrash_headers.insert(PROVIDER_CACHE_READ_TOKENS_HEADER, "200".parse().unwrap());
        thrash_headers.insert(PROVIDER_CACHE_WRITE_TOKENS_HEADER, "4000".parse().unwrap());
        let thrash = gateway_accounting_from_headers(&thrash_headers);
        assert_eq!(thrash.provider_cache_status.as_deref(), Some("thrash"));

        // Zero read and zero write yields None status.
        let mut none_headers = HeaderMap::new();
        none_headers.insert(PROVIDER_CACHE_READ_TOKENS_HEADER, "0".parse().unwrap());
        none_headers.insert(PROVIDER_CACHE_WRITE_TOKENS_HEADER, "0".parse().unwrap());
        assert_eq!(
            gateway_accounting_from_headers(&none_headers).provider_cache_status,
            None
        );
    }

    #[test]
    fn rollup_aggregates_provider_cache_metrics_thrash_and_budget_helpers() {
        let d = tempfile::tempdir().unwrap();
        let log = SessionLog::new(d.path()).unwrap();

        let mut hit = log_line(RequestDeltaEstimate::Unmeasured);
        hit.model = Some("claude-sonnet-4-6");
        hit.cost_usd = Some(0.50);
        hit.provider_cache_read_tokens = Some(10_000);
        hit.provider_cache_write_tokens = Some(0);
        hit.provider_cache_status = Some("hit");
        hit.provider_cache_saved_usd = Some(0.027);
        log.append(&hit).unwrap();

        let mut write = log_line(RequestDeltaEstimate::Unmeasured);
        write.model = Some("claude-sonnet-4-6");
        write.cost_usd = Some(1.00);
        write.provider_cache_read_tokens = Some(0);
        write.provider_cache_write_tokens = Some(2_000);
        write.provider_cache_status = Some("write");
        write.provider_cache_saved_usd = Some(0.0);
        log.append(&write).unwrap();

        let mut thrash = log_line(RequestDeltaEstimate::Unmeasured);
        thrash.model = Some("claude-opus-4-8");
        thrash.cost_usd = Some(1.00);
        thrash.provider_cache_read_tokens = Some(500);
        thrash.provider_cache_write_tokens = Some(3_000);
        thrash.provider_cache_status = None; // inferred as thrash
        thrash.provider_cache_saved_usd = Some(0.001);
        log.append(&thrash).unwrap();

        log.record_budget_rejection();
        log.record_budget_rejection();

        let r = log.snapshot();
        assert_eq!(r.requests, 3);
        assert!((r.total_cost_usd - 2.50).abs() < 1e-12);
        assert_eq!(r.provider_cache_read_tokens, 10_500);
        assert_eq!(r.provider_cache_write_tokens, 5_000);
        assert_eq!(r.provider_cache_hits, 1);
        assert_eq!(r.provider_cache_writes, 1);
        assert_eq!(r.provider_cache_thrash_events, 1);
        assert!((r.provider_cache_saved_usd - 0.028).abs() < 1e-12);
        assert_eq!(r.last_provider_cache_status.as_deref(), Some("thrash"));
        assert_eq!(r.last_model.as_deref(), Some("claude-opus-4-8"));
        assert_eq!(r.budget_rejections, 2);

        let ratio = r.provider_cache_hit_ratio().unwrap();
        assert!((ratio - (10_500.0 / 15_500.0)).abs() < 1e-12);
        assert!((r.budget_utilization(5.0).unwrap() - 0.5).abs() < 1e-12);
        assert!((r.budget_remaining(5.0).unwrap() - 2.5).abs() < 1e-12);
        assert_eq!(r.budget_remaining(2.0), Some(0.0));
        assert_eq!(r.budget_utilization(0.0), None);
        assert_eq!(r.budget_remaining(-1.0), None);

        let body = std::fs::read_to_string(log.path()).unwrap();
        assert!(body.contains("\"provider_cache_read_tokens\":10000"));
        assert!(body.contains("\"provider_cache_status\":\"hit\""));
        assert!(body.contains("\"provider_cache_saved_usd\":0.027"));
    }

    #[test]
    fn stored_log_line_round_trips_serialized_log_line_and_defaults_partial_json() {
        let mut line = log_line(RequestDeltaEstimate::Measured {
            baseline_usd: 0.05,
            cost_usd: 0.02,
            provider_cache_saved_usd: 0.015,
            cache_bust_penalty_usd: 0.0,
            summarizer_tax_usd: 0.0,
            signed_usd: 0.015,
            positive_usd: 0.015,
            regression_usd: 0.0,
        });
        line.model = Some("claude-sonnet-4-6");
        line.provider_cache_read_tokens = Some(12_000);
        line.provider_cache_write_tokens = Some(1_024);
        line.provider_cache_status = Some("hit-and-write");
        line.provider_cache_saved_usd = Some(0.031);

        let serialized = serde_json::to_string(&line).unwrap();
        let stored: StoredLogLine = serde_json::from_str(&serialized).unwrap();
        assert_eq!(stored.timestamp, "ts");
        assert_eq!(stored.mode, "gateway");
        assert_eq!(stored.route, "POST /v1/messages");
        assert_eq!(stored.model.as_deref(), Some("claude-sonnet-4-6"));
        assert_eq!(stored.input_tokens, Some(10));
        assert_eq!(stored.output_tokens, Some(5));
        assert_eq!(stored.cost_usd, Some(0.0001));
        assert_eq!(stored.provider_cache_read_tokens, Some(12_000));
        assert_eq!(stored.provider_cache_write_tokens, Some(1_024));
        assert_eq!(
            stored.provider_cache_status.as_deref(),
            Some("hit-and-write")
        );
        assert_eq!(stored.provider_cache_saved_usd, Some(0.031));
        assert!(matches!(
            stored.request_delta_estimate,
            RequestDeltaEstimate::Measured { .. }
        ));

        let partial: StoredLogLine = serde_json::from_str(r#"{"cost_usd": 0.42}"#).unwrap();
        assert_eq!(partial.cost_usd, Some(0.42));
        assert_eq!(partial.route, "");
        assert_eq!(partial.model, None);
        assert_eq!(partial.cache_miss_cause, None);
        assert_eq!(partial.first_divergent_section, None);
        assert_eq!(
            partial.request_delta_estimate,
            RequestDeltaEstimate::Unmeasured
        );
    }

    #[test]
    fn jsonl_persists_value_free_cache_miss_cause_and_never_writes_snippet() {
        let d = tempfile::tempdir().unwrap();
        let log = SessionLog::new(d.path()).unwrap();

        let mut line = log_line(RequestDeltaEstimate::Unmeasured);
        line.provider_cache_read_tokens = Some(100);
        line.provider_cache_write_tokens = Some(4_000);
        line.provider_cache_status = Some("thrash");
        line.cache_miss_cause = Some("system_volatile_line".into());
        line.first_divergent_section = Some("system".into());
        log.record_prefix_diff(
            "system diverged at byte 42 (volatile line changed)".into(),
            Some(
                "- Current time: 2026-12-18T10:00:00Z\n+ Current time: 2026-12-18T10:01:00Z".into(),
            ),
        );
        log.append(&line).unwrap();

        let body = std::fs::read_to_string(log.path()).unwrap();
        assert!(body.contains("\"cache_miss_cause\":\"system_volatile_line\""));
        assert!(body.contains("\"first_divergent_section\":\"system\""));
        assert!(
            !body.contains("Current time"),
            "raw/redacted diff snippet must never be persisted to JSONL: {body}"
        );
        assert!(
            !body.contains("redacted_snippet"),
            "redacted_snippet must never be persisted to JSONL: {body}"
        );

        let stored: StoredLogLine = serde_json::from_str(body.trim()).unwrap();
        assert_eq!(
            stored.cache_miss_cause.as_deref(),
            Some("system_volatile_line")
        );
        assert_eq!(stored.first_divergent_section.as_deref(), Some("system"));

        // Legacy JSONL without the new fields remains 100% readable.
        let legacy_json = r#"{"timestamp":"2026-12-17T00:00:00Z","mode":"bypass","route":"POST /v1/messages","model":"claude-sonnet-4-6","cost_usd":0.12,"provider_cache_read_tokens":5000,"provider_cache_write_tokens":0,"provider_cache_status":"hit"}"#;
        let legacy: StoredLogLine = serde_json::from_str(legacy_json).unwrap();
        assert_eq!(legacy.cache_miss_cause, None);
        assert_eq!(legacy.first_divergent_section, None);
        assert_eq!(legacy.cache_write_surcharge_usd, None);
        assert_eq!(legacy.provider_cache_read_tokens, Some(5000));
    }

    #[test]
    fn rollup_tracks_thrash_surcharge_and_bounded_top_miss_cause() {
        let d = tempfile::tempdir().unwrap();
        let log = SessionLog::new(d.path()).unwrap();

        for i in 0..40 {
            let mut line = log_line(RequestDeltaEstimate::Unmeasured);
            line.provider_cache_read_tokens = Some(100);
            line.provider_cache_write_tokens = Some(2_000);
            line.provider_cache_status = Some("thrash");
            line.cache_write_surcharge_usd = Some(0.01);
            line.cache_miss_cause = Some(format!("cause_{i:02}\n\x1b[31m"));
            log.append(&line).unwrap();
        }
        // Increment two existing keys so they tie at 3; lexicographically smaller key wins.
        for cause in ["cause_05", "cause_05", "cause_02", "cause_02", "   ", "!!!"] {
            let mut line = log_line(RequestDeltaEstimate::Unmeasured);
            line.cache_miss_cause = Some(cause.to_owned());
            line.cache_write_surcharge_usd = Some(-1.0); // invalid negative ignored
            log.append(&line).unwrap();
        }

        let r = log.snapshot();
        assert!((r.thrash_write_surcharge_usd - 0.40).abs() < 1e-12);
        assert_eq!(
            r.cache_miss_cause_counts.len(),
            MAX_CACHE_MISS_CAUSE_KEYS,
            "miss cause map must be strictly bounded to 32 distinct keys"
        );
        // Existing keys `cause_02` and `cause_05` both received +2 (total 3 each);
        // deterministic lexicographical tiebreak selects `cause_02`.
        assert_eq!(r.top_miss_cause(), Some(("cause_02", 3)));
        assert!(
            r.cache_miss_cause_counts
                .keys()
                .all(|k| !k.contains('\n') && !k.contains('\x1b')),
            "sanitized keys must never contain control or ANSI bytes"
        );

        // Verify deterministic tiebreak directly on a clean Rollup too.
        let mut clean = Rollup::default();
        clean
            .cache_miss_cause_counts
            .insert("tools_reordered".into(), 3);
        clean
            .cache_miss_cause_counts
            .insert("system_volatile_line".into(), 3);
        clean
            .cache_miss_cause_counts
            .insert("prefix_rewritten".into(), 1);
        assert_eq!(clean.top_miss_cause(), Some(("system_volatile_line", 3)));
    }

    #[test]
    fn build_status_snapshot_is_value_free_and_excludes_secrets_and_snippets() {
        use crate::proxy::config::Mode;
        use std::net::{IpAddr, Ipv4Addr};

        let d = tempfile::tempdir().unwrap();
        let log = SessionLog::new(d.path()).unwrap();

        let mut line = log_line(RequestDeltaEstimate::Unmeasured);
        line.model = Some("claude-sonnet-4-6");
        line.cost_usd = Some(1.14);
        line.provider_cache_read_tokens = Some(1_800);
        line.provider_cache_write_tokens = Some(8_200);
        line.provider_cache_status = Some("thrash");
        line.provider_cache_saved_usd = Some(0.0);
        line.cache_write_surcharge_usd = Some(0.09);
        line.cache_miss_cause = Some("system_volatile_line".into());
        log.append(&line).unwrap();
        log.record_budget_rejection();
        log.record_prefix_diff(
            "system_volatile_line · block[0] @ byte 142".into(),
            Some("- SECRET_USER_PROMPT_VALUE=hunter2\n+ SECRET_USER_PROMPT_VALUE=hunter3".into()),
        );

        let cfg = Config::build(
            31415,
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            Mode::Bypass,
            Some("tt_live_super_secret_api_key_999".into()),
            true,
            true,
            Some(d.path().to_path_buf()),
        )
        .with_session_budget_usd(Some(5.0));

        let snap = log.status_snapshot(&cfg);
        assert!(snap.running);
        assert_eq!(snap.mode, "bypass");
        assert_eq!(snap.requests, 1);
        assert!((snap.total_cost_usd - 1.14).abs() < 1e-12);
        assert_eq!(snap.session_budget_usd, Some(5.0));
        assert!((snap.budget_utilization_pct.unwrap() - 22.8).abs() < 1e-9);
        assert!((snap.budget_remaining_usd.unwrap() - 3.86).abs() < 1e-9);
        assert_eq!(snap.budget_rejections, 1);
        assert_eq!(snap.provider_cache_read_tokens, 1_800);
        assert_eq!(snap.provider_cache_write_tokens, 8_200);
        assert!((snap.provider_cache_hit_ratio.unwrap() - 0.18).abs() < 1e-12);
        assert_eq!(snap.thrash_events, 1);
        assert!((snap.thrash_write_surcharge_usd - 0.09).abs() < 1e-12);
        assert_eq!(snap.last_provider_cache_status.as_deref(), Some("thrash"));
        assert_eq!(snap.last_model.as_deref(), Some("claude-sonnet-4-6"));
        assert_eq!(snap.top_miss_cause.as_deref(), Some("system_volatile_line"));
        assert_eq!(
            snap.last_prefix_diff_summary.as_deref(),
            Some("system_volatile_line · block[0] @ byte 142")
        );

        let serialized = serde_json::to_string(&snap).unwrap();
        assert!(!serialized.contains("SECRET_USER_PROMPT_VALUE"));
        assert!(!serialized.contains("hunter2"));
        assert!(!serialized.contains("tt_live_super_secret_api_key_999"));
        assert!(!serialized.contains("last_prefix_diff_snippet"));

        let round_trip: ProxyStatusSnapshot = serde_json::from_str(&serialized).unwrap();
        assert_eq!(round_trip.running, snap.running);
        assert_eq!(round_trip.mode, snap.mode);
        assert_eq!(round_trip.requests, snap.requests);
        assert!((round_trip.total_cost_usd - snap.total_cost_usd).abs() < 1e-12);
        assert_eq!(round_trip.session_budget_usd, snap.session_budget_usd);
        assert!(
            (round_trip.budget_utilization_pct.unwrap() - snap.budget_utilization_pct.unwrap())
                .abs()
                < 1e-12
        );
        assert!(
            (round_trip.budget_remaining_usd.unwrap() - snap.budget_remaining_usd.unwrap()).abs()
                < 1e-12
        );
        assert_eq!(round_trip.budget_rejections, snap.budget_rejections);
        assert_eq!(
            round_trip.provider_cache_read_tokens,
            snap.provider_cache_read_tokens
        );
        assert_eq!(
            round_trip.provider_cache_write_tokens,
            snap.provider_cache_write_tokens
        );
        assert_eq!(round_trip.thrash_events, snap.thrash_events);
        assert!(
            (round_trip.thrash_write_surcharge_usd - snap.thrash_write_surcharge_usd).abs() < 1e-12
        );
        assert_eq!(round_trip.top_miss_cause, snap.top_miss_cause);
        assert_eq!(
            round_trip.last_prefix_diff_summary,
            snap.last_prefix_diff_summary
        );
    }

    #[test]
    fn trace_out_mirrors_value_free_jsonl_and_builds_run_summary_json() {
        let d = tempfile::tempdir().unwrap();
        let trace_path = d.path().join("nested/traces/run.jsonl");
        let log = SessionLog::new_with_trace_out(d.path(), Some(trace_path.clone())).unwrap();
        assert_eq!(log.trace_path(), Some(trace_path.as_path()));
        assert!(trace_path.exists());

        let mut line = log_line(RequestDeltaEstimate::Unmeasured);
        line.model = Some("claude-sonnet-4-6");
        line.cost_usd = Some(0.35);
        line.provider_cache_read_tokens = Some(1_000);
        line.provider_cache_write_tokens = Some(4_000);
        line.provider_cache_status = Some("thrash");
        line.provider_cache_saved_usd = Some(0.01);
        line.cache_write_surcharge_usd = Some(0.04);
        line.cache_miss_cause = Some("tools_reordered".into());
        line.first_divergent_section = Some("tools".into());
        line.canonicalized_tools = Some(true);
        log.record_canonicalized_request();
        log.record_budget_rejection();
        log.record_prefix_diff(
            "tools_reordered".into(),
            Some("- SECRET_PROMPT_BODY".into()),
        );
        log.append(&line).unwrap();

        let daily_body = std::fs::read_to_string(log.path()).unwrap();
        let trace_body = std::fs::read_to_string(&trace_path).unwrap();
        assert_eq!(daily_body, trace_body);
        assert!(trace_body.contains("\"cache_miss_cause\":\"tools_reordered\""));
        assert!(trace_body.contains("\"canonicalized_tools\":true"));
        assert!(!trace_body.contains("SECRET_PROMPT_BODY"));

        let summary = build_run_summary_json(&log.snapshot(), 42, 1.75, log.trace_path());
        assert_eq!(summary.exit_code, 42);
        assert!((summary.duration_secs - 1.75).abs() < 1e-12);
        assert_eq!(summary.requests, 1);
        assert!((summary.total_cost_usd - 0.35).abs() < 1e-12);
        assert!((summary.provider_cache_hit_ratio.unwrap() - 0.2).abs() < 1e-12);
        assert!((summary.provider_cache_saved_usd - 0.01).abs() < 1e-12);
        assert_eq!(summary.thrash_events, 1);
        assert!((summary.thrash_write_surcharge_usd - 0.04).abs() < 1e-12);
        assert_eq!(summary.canonicalized_requests, 1);
        assert_eq!(summary.budget_rejections, 1);
        assert_eq!(summary.top_miss_cause.as_deref(), Some("tools_reordered"));
        assert_eq!(
            summary.trace_path.as_deref(),
            Some(trace_path.to_str().unwrap())
        );

        let serialized = serde_json::to_string(&summary).unwrap();
        assert!(!serialized.contains("SECRET_PROMPT_BODY"));
        let parsed: RunSummaryJson = serde_json::from_str(&serialized).unwrap();
        assert_eq!(parsed, summary);
    }
}
