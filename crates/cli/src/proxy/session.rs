//! Per-session cost rollup. Appends one JSONL line per response; aggregates
//! totals for the Ctrl-C banner.

use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use axum::http::HeaderMap;
use chrono::Utc;
use serde::{Deserialize, Serialize};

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

#[derive(Debug, Default, Clone)]
pub struct Rollup {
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
    pub last_provider_cache_status: Option<String>,
    pub last_model: Option<String>,
    pub budget_rejections: u32,
    pub last_prefix_diff_summary: Option<String>,
    pub last_prefix_diff_snippet: Option<String>,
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
    pub cache_miss_cause: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub first_divergent_section: Option<String>,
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
    pub cache_miss_cause: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_divergent_section: Option<String>,
}

pub struct SessionLog {
    path: PathBuf,
    rollup: Mutex<Rollup>,
}

impl SessionLog {
    pub fn new(dir: &Path) -> std::io::Result<Self> {
        std::fs::create_dir_all(dir)?;
        let date = Utc::now().format("%Y-%m-%d").to_string();
        Ok(Self {
            path: dir.join(format!("{date}.jsonl")),
            rollup: Mutex::new(Rollup::default()),
        })
    }

    pub fn append(&self, line: &LogLine<'_>) -> std::io::Result<()> {
        let mut f = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)?;
        let json = serde_json::to_string(line).unwrap();
        writeln!(f, "{json}")?;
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
        if let Some(model) = line.model.map(str::trim).filter(|m| !m.is_empty()) {
            r.last_model = Some(model.to_owned());
        }
        Ok(())
    }

    pub fn record_budget_rejection(&self) {
        let mut r = self.rollup.lock().unwrap();
        r.budget_rejections += 1;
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

    pub fn path(&self) -> &Path {
        &self.path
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
            cache_miss_cause: None,
            first_divergent_section: None,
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
        assert_eq!(legacy.provider_cache_read_tokens, Some(5000));
    }
}
