//! `tt proxy analyze <TRACE_PATH>` — bounded offline analyzer for value-free
//! `tt proxy` JSONL trace files and daily session logs.
//!
//! Computes cost & prompt-cache summaries, turn-by-turn token growth curves
//! (detecting quadratic context blowup), consecutive thrash streaks, rapid-retry
//! loops, and plain-English root-cause remediation via
//! [`crate::proxy::prefix_diff::explain_miss_cause`]. Supports CI gating via
//! `--max-cost-usd` and `--fail-on-thrash`.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs::File;
use std::io::{BufRead, BufReader, Read};
use std::path::Path;
use std::str::FromStr;

use anyhow::{bail, Context, Result};
use chrono::{DateTime, FixedOffset};
use clap::ValueEnum;
use serde::Serialize;

use crate::proxy::prefix_diff::explain_miss_cause;
use crate::proxy::report::{normalize_route, MAX_LOG_FILE_BYTES, THRASH_MIN_CREATION_TOKENS};
use crate::proxy::session::{
    classify_provider_cache_status, normalize_provider_cache_status, StoredLogLine,
};
use crate::proxy::stream_observe::lookup_model_pricing;
use crate::proxy::tui::format_compact_tokens;

/// Minimum consecutive thrashing turns to trigger a thrash-streak warning.
pub const THRASH_STREAK_THRESHOLD: u64 = 3;

/// Minimum consecutive identical `(route, model)` calls for a tight-interval or
/// stalled retry-loop burst.
pub const RAPID_RETRY_MIN_BURST: u64 = 3;

/// Maximum adjacent gap (seconds) for consecutive identical calls to count as a
/// tight rapid-retry burst.
const RAPID_RETRY_ADJACENT_MAX_SECS: f64 = 2.0;

/// Minimum consecutive identical calls within [`RAPID_RETRY_WINDOW_MAX_SECS`]
/// to count as a windowed rapid-retry burst.
const RAPID_RETRY_WINDOW_MIN_CALLS: u64 = 5;
const RAPID_RETRY_WINDOW_MAX_SECS: f64 = 10.0;

/// Output format for `tt proxy analyze`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum AnalyzeFormat {
    Table,
    Markdown,
    Json,
}

impl FromStr for AnalyzeFormat {
    type Err = String;

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "table" => Ok(Self::Table),
            "markdown" | "md" => Ok(Self::Markdown),
            "json" => Ok(Self::Json),
            other => Err(format!(
                "unknown analyze format '{other}' (expected: table, markdown, json)"
            )),
        }
    }
}

/// Turn-by-turn input token growth metrics and quadratic context-blowup signal.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TokenGrowthCurve {
    pub turns_with_input_tokens: u64,
    pub first_input_tokens: Option<u64>,
    pub last_input_tokens: Option<u64>,
    pub peak_input_tokens: Option<u64>,
    pub growth_ratio: Option<f64>,
    pub per_turn_input_tokens: Vec<u64>,
    pub quadratic_blowup_warning: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warning_message: Option<String>,
}

/// One detected burst of repeated identical `(route, model)` calls indicative
/// of a rapid retry or stuck tool loop.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RetryLoopBurst {
    pub route: String,
    pub model: String,
    pub count: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub span_secs: Option<f64>,
    pub reason: String,
}

/// Consecutive thrash-streak and rapid-retry loop diagnostics.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct LoopDiagnostics {
    pub max_consecutive_thrash_streak: u64,
    pub thrash_streak_warning: bool,
    pub rapid_retry_bursts: Vec<RetryLoopBurst>,
    pub warnings: Vec<String>,
}

/// Plain-English prompt-cache miss / thrash root-cause summary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TraceMissCauseSummary {
    pub cause: String,
    pub count: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub top_divergent_section: Option<String>,
    pub title: String,
    pub explanation: String,
    pub fix_action: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub inspect_rule: Option<String>,
}

/// Per-model totals in a trace.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TraceModelSummary {
    pub model: String,
    pub requests: u64,
    pub cost_usd: f64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub thrash_events: u64,
}

/// Per-route totals in a trace.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TraceRouteSummary {
    pub route: String,
    pub requests: u64,
    pub cost_usd: f64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
}

/// Complete offline analysis of a single JSONL trace file.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TraceAnalysis {
    pub trace_path: String,
    pub total_requests: u64,
    pub total_cost_usd: f64,
    pub total_input_tokens: u64,
    pub total_output_tokens: u64,
    pub provider_cache_read_tokens: u64,
    pub provider_cache_write_tokens: u64,
    pub provider_cache_hit_ratio: Option<f64>,
    pub provider_cache_saved_usd: f64,
    pub thrash_events: u64,
    pub thrash_write_surcharge_usd: f64,
    pub canonicalized_requests: u64,
    pub budget_rejections: u64,
    pub token_growth: TokenGrowthCurve,
    pub loop_diagnostics: LoopDiagnostics,
    pub cache_miss_causes: Vec<TraceMissCauseSummary>,
    pub by_model: Vec<TraceModelSummary>,
    pub by_route: Vec<TraceRouteSummary>,
    pub malformed_lines_skipped: u64,
    pub truncated: bool,
}

#[derive(Default)]
struct ModelAcc {
    requests: u64,
    cost_usd: f64,
    cache_read_tokens: u64,
    cache_write_tokens: u64,
    thrash_events: u64,
}

#[derive(Default)]
struct RouteAcc {
    requests: u64,
    cost_usd: f64,
    cache_read_tokens: u64,
    cache_write_tokens: u64,
}

#[derive(Default)]
struct CauseAcc {
    count: u64,
    sections: BTreeMap<String, u64>,
}

struct TurnObservation {
    route: String,
    model: String,
    timestamp: Option<DateTime<FixedOffset>>,
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
}

fn finite_nonneg(value: f64) -> Option<f64> {
    (value.is_finite() && value >= 0.0).then_some(if value == 0.0 { 0.0 } else { value })
}

fn sanitize_label(raw: Option<&str>) -> Option<String> {
    let trimmed = raw?.trim();
    if trimmed.is_empty() || trimmed.len() > 64 {
        return None;
    }
    if trimmed.chars().any(char::is_control) {
        return None;
    }
    Some(trimmed.to_owned())
}

fn infer_provider_hint(route: &str, model: &str) -> &'static str {
    let lower_model = model.trim().to_ascii_lowercase();
    if route == "/v1/messages" || lower_model.starts_with("claude") {
        "anthropic"
    } else if route == "/v1beta/models" || lower_model.starts_with("gemini") {
        "gemini"
    } else {
        "openai"
    }
}

fn resolve_line_cache_saved_usd(rec: &StoredLogLine, normalized_route: &str) -> f64 {
    if let Some(recorded) = rec.provider_cache_saved_usd.and_then(finite_nonneg) {
        return recorded;
    }
    let read_tokens = rec.provider_cache_read_tokens.unwrap_or(0);
    let write_tokens = rec.provider_cache_write_tokens.unwrap_or(0);
    if read_tokens > 0 {
        if let Some(model) = rec
            .model
            .as_deref()
            .map(str::trim)
            .filter(|m| !m.is_empty())
        {
            let provider_hint = infer_provider_hint(normalized_route, model);
            if let Some(pricing) = lookup_model_pricing(provider_hint, model) {
                if let Some(cached_rate) = pricing.cached_input_per_million {
                    let read_discount =
                        (read_tokens as f64) * (pricing.input_per_million - cached_rate).max(0.0);
                    let write_surcharge = pricing
                        .cache_write_per_million
                        .map(|w| (write_tokens as f64) * (w - pricing.input_per_million).max(0.0))
                        .unwrap_or(0.0);
                    let net = ((read_discount - write_surcharge) / 1_000_000.0).max(0.0);
                    if net.is_finite() {
                        return if net == 0.0 { 0.0 } else { net };
                    }
                }
            }
        }
    }
    0.0
}

fn compute_token_growth(per_turn_input_tokens: Vec<u64>) -> TokenGrowthCurve {
    let turns_with_input_tokens = per_turn_input_tokens.len() as u64;
    let first_input_tokens = per_turn_input_tokens.first().copied();
    let last_input_tokens = per_turn_input_tokens.last().copied();
    let peak_input_tokens = per_turn_input_tokens.iter().copied().max();
    let growth_ratio = match (first_input_tokens, peak_input_tokens) {
        (Some(first), Some(peak)) if first > 0 => Some(peak as f64 / first as f64),
        _ => None,
    };

    let mut quadratic_blowup_warning = false;
    let mut warning_message = None;

    if let (Some(first), Some(peak), Some(last)) =
        (first_input_tokens, peak_input_tokens, last_input_tokens)
    {
        if per_turn_input_tokens.len() >= 4 && first > 0 && peak >= first.saturating_mul(3) {
            let total_steps = per_turn_input_tokens.len() - 1;
            let mut non_decreasing = 0usize;
            let mut strictly_increasing = 0usize;
            for pair in per_turn_input_tokens.windows(2) {
                if pair[1] >= pair[0] {
                    non_decreasing += 1;
                }
                if pair[1] > pair[0] {
                    strictly_increasing += 1;
                }
            }
            if non_decreasing * 4 >= total_steps * 3
                && strictly_increasing >= 2
                && last >= first.saturating_mul(2)
            {
                let ratio = peak as f64 / first as f64;
                quadratic_blowup_warning = true;
                warning_message = Some(format!(
                    "Quadratic context-blowup detected across {turns_with_input_tokens} turns: \
                     input grew {ratio:.1}x from {} to peak {} tokens. Bound conversation history \
                     (sliding window / compaction) or stabilize prompt caching.",
                    format_compact_tokens(first),
                    format_compact_tokens(peak),
                ));
            }
        }
    }

    TokenGrowthCurve {
        turns_with_input_tokens,
        first_input_tokens,
        last_input_tokens,
        peak_input_tokens,
        growth_ratio,
        per_turn_input_tokens,
        quadratic_blowup_warning,
        warning_message,
    }
}

fn detect_rapid_retry_bursts(turns: &[TurnObservation]) -> Vec<RetryLoopBurst> {
    let mut bursts = Vec::new();
    let mut i = 0usize;

    while i < turns.len() {
        let route = &turns[i].route;
        let model = &turns[i].model;
        let mut j = i + 1;
        while j < turns.len() && turns[j].route == *route && turns[j].model == *model {
            j += 1;
        }
        let run = &turns[i..j];
        if (run.len() as u64) >= RAPID_RETRY_MIN_BURST {
            if let Some(burst) = classify_run_as_retry_burst(route, model, run) {
                bursts.push(burst);
            }
        }
        i = j;
    }

    bursts
}

fn classify_run_as_retry_burst(
    route: &str,
    model: &str,
    run: &[TurnObservation],
) -> Option<RetryLoopBurst> {
    // 1. Tight timestamp burst: >= 3 consecutive identical (route, model) calls
    //    with adjacent interval <= 2.0s.
    let mut best_tight_len: u64 = 1;
    let mut best_tight_span: f64 = 0.0;
    let mut cur_len: u64 = 1;
    let mut cur_start_ts: Option<DateTime<FixedOffset>> = run[0].timestamp;

    for idx in 1..run.len() {
        let gap_secs = match (run[idx - 1].timestamp, run[idx].timestamp) {
            (Some(prev), Some(curr)) => {
                let delta_ms = curr.signed_duration_since(prev).num_milliseconds();
                (delta_ms >= 0).then_some(delta_ms as f64 / 1000.0)
            }
            _ => None,
        };
        if let Some(gap) = gap_secs {
            if gap <= RAPID_RETRY_ADJACENT_MAX_SECS {
                cur_len += 1;
                let span = cur_start_ts
                    .and_then(|start| {
                        run[idx].timestamp.map(|end| {
                            end.signed_duration_since(start).num_milliseconds() as f64 / 1000.0
                        })
                    })
                    .unwrap_or(0.0);
                if cur_len > best_tight_len {
                    best_tight_len = cur_len;
                    best_tight_span = span.max(0.0);
                }
            } else {
                cur_len = 1;
                cur_start_ts = run[idx].timestamp;
            }
        } else {
            cur_len = 1;
            cur_start_ts = run[idx].timestamp;
        }
    }

    if best_tight_len >= RAPID_RETRY_MIN_BURST {
        return Some(RetryLoopBurst {
            route: route.to_owned(),
            model: model.to_owned(),
            count: best_tight_len,
            span_secs: Some(best_tight_span),
            reason: format!(
                "{best_tight_len} consecutive identical {route} ({model}) calls within {best_tight_span:.1}s (<= {RAPID_RETRY_ADJACENT_MAX_SECS:.0}s apart)"
            ),
        });
    }

    // 2. Windowed burst: >= 5 consecutive identical (route, model) calls within <= 10s.
    let ts_points: Vec<DateTime<FixedOffset>> = run.iter().filter_map(|t| t.timestamp).collect();
    if ts_points.len() == run.len() && (run.len() as u64) >= RAPID_RETRY_WINDOW_MIN_CALLS {
        let mut left = 0usize;
        let mut best_window: u64 = 0;
        let mut best_span: f64 = 0.0;
        for right in 0..ts_points.len() {
            while left < right {
                let span = ts_points[right]
                    .signed_duration_since(ts_points[left])
                    .num_milliseconds() as f64
                    / 1000.0;
                if span > RAPID_RETRY_WINDOW_MAX_SECS {
                    left += 1;
                } else {
                    break;
                }
            }
            let count = (right - left + 1) as u64;
            if count > best_window {
                best_window = count;
                best_span = (ts_points[right]
                    .signed_duration_since(ts_points[left])
                    .num_milliseconds() as f64
                    / 1000.0)
                    .max(0.0);
            }
        }
        if best_window >= RAPID_RETRY_WINDOW_MIN_CALLS {
            return Some(RetryLoopBurst {
                route: route.to_owned(),
                model: model.to_owned(),
                count: best_window,
                span_secs: Some(best_span),
                reason: format!(
                    "{best_window} consecutive identical {route} ({model}) calls within {best_span:.1}s"
                ),
            });
        }
    }

    // 3. Stalled identical-token retry loop (even without timestamps or with backoff):
    //    >= 3 consecutive calls with identical input_tokens and zero/missing/identical output_tokens.
    let mut stalled_len: u64 = 1;
    let mut best_stalled: u64 = 1;
    for idx in 1..run.len() {
        let same_in =
            run[idx].input_tokens.is_some() && run[idx].input_tokens == run[idx - 1].input_tokens;
        let stalled_out = match (run[idx - 1].output_tokens, run[idx].output_tokens) {
            (None | Some(0), None | Some(0)) => true,
            (Some(a), Some(b)) => a == b,
            _ => false,
        };
        if same_in && stalled_out {
            stalled_len += 1;
            best_stalled = best_stalled.max(stalled_len);
        } else {
            stalled_len = 1;
        }
    }

    if best_stalled >= RAPID_RETRY_MIN_BURST {
        return Some(RetryLoopBurst {
            route: route.to_owned(),
            model: model.to_owned(),
            count: best_stalled,
            span_secs: None,
            reason: format!(
                "{best_stalled} consecutive stalled {route} ({model}) calls with identical input/output token counts"
            ),
        });
    }

    None
}

/// Bounded offline analyzer for a JSONL trace file written by `tt proxy --trace-out`
/// or a daily `~/.tokentrimmer/sessions/YYYY-MM-DD.jsonl` log.
pub fn analyze_trace_file(path: &Path, max_file_bytes: u64) -> Result<TraceAnalysis> {
    let file = File::open(path)
        .with_context(|| format!("failed to open trace file {}", path.display()))?;
    let meta = file
        .metadata()
        .with_context(|| format!("failed to stat trace file {}", path.display()))?;
    if !meta.is_file() {
        bail!("trace path {} is not a regular file", path.display());
    }

    let mut total_requests: u64 = 0;
    let mut total_cost_usd: f64 = 0.0;
    let mut total_input_tokens: u64 = 0;
    let mut total_output_tokens: u64 = 0;
    let mut provider_cache_read_tokens: u64 = 0;
    let mut provider_cache_write_tokens: u64 = 0;
    let mut provider_cache_saved_usd: f64 = 0.0;
    let mut thrash_events: u64 = 0;
    let mut thrash_write_surcharge_usd: f64 = 0.0;
    let mut canonicalized_requests: u64 = 0;
    let mut budget_rejections: u64 = 0;
    let mut malformed_lines_skipped: u64 = 0;
    let mut truncated = false;

    let mut current_thrash_streak: u64 = 0;
    let mut max_consecutive_thrash_streak: u64 = 0;

    let mut seen_cached_buckets: BTreeSet<(String, String)> = BTreeSet::new();
    let mut per_turn_input_tokens: Vec<u64> = Vec::new();
    let mut turn_observations: Vec<TurnObservation> = Vec::new();
    let mut model_map: BTreeMap<String, ModelAcc> = BTreeMap::new();
    let mut route_map: BTreeMap<String, RouteAcc> = BTreeMap::new();
    let mut cause_map: BTreeMap<String, CauseAcc> = BTreeMap::new();

    let mut reader = BufReader::new(file.take(max_file_bytes.saturating_add(1)));
    let mut bytes_read: u64 = 0;
    let mut raw_line: Vec<u8> = Vec::new();

    loop {
        raw_line.clear();
        let n = match reader.read_until(b'\n', &mut raw_line) {
            Ok(0) => break,
            Ok(n) => n as u64,
            Err(_) => {
                malformed_lines_skipped += 1;
                break;
            }
        };
        if bytes_read.saturating_add(n) > max_file_bytes {
            truncated = true;
            break;
        }
        bytes_read += n;

        let Ok(line) = std::str::from_utf8(&raw_line) else {
            malformed_lines_skipped += 1;
            continue;
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(rec) = serde_json::from_str::<StoredLogLine>(trimmed) else {
            malformed_lines_skipped += 1;
            continue;
        };

        let cost = rec.cost_usd.and_then(finite_nonneg).unwrap_or(0.0);
        let read_tok = rec.provider_cache_read_tokens.unwrap_or(0);
        let write_tok = rec.provider_cache_write_tokens.unwrap_or(0);
        let route = normalize_route(&rec.route);
        let model = rec
            .model
            .as_deref()
            .map(str::trim)
            .filter(|m| !m.is_empty())
            .unwrap_or("(unknown)")
            .to_string();

        let effective_input: Option<u64> = rec
            .input_tokens
            .map(u64::from)
            .filter(|&v| v > 0)
            .or_else(|| {
                let c = read_tok.saturating_add(write_tok);
                (c > 0).then_some(c)
            });
        let effective_output: Option<u64> = rec.output_tokens.map(u64::from);

        let is_budget_rejected = rec.budget_rejected == Some(true)
            || rec.cache_layer.as_deref() == Some("budget-rejected");
        if is_budget_rejected {
            budget_rejections += 1;
        }
        if rec.canonicalized_tools == Some(true) {
            canonicalized_requests += 1;
        }

        total_requests += 1;
        total_cost_usd += cost;
        total_input_tokens = total_input_tokens.saturating_add(effective_input.unwrap_or(0));
        total_output_tokens = total_output_tokens.saturating_add(effective_output.unwrap_or(0));
        provider_cache_read_tokens = provider_cache_read_tokens.saturating_add(read_tok);
        provider_cache_write_tokens = provider_cache_write_tokens.saturating_add(write_tok);
        provider_cache_saved_usd += resolve_line_cache_saved_usd(&rec, &route);
        if let Some(surcharge) = rec
            .cache_write_surcharge_usd
            .filter(|v| v.is_finite() && *v > 0.0)
        {
            thrash_write_surcharge_usd += surcharge;
        }

        let bucket_key = (route.clone(), model.clone());
        let prior_bucket_cached = seen_cached_buckets.contains(&bucket_key);
        let status = rec
            .provider_cache_status
            .as_deref()
            .and_then(normalize_provider_cache_status)
            .or_else(|| classify_provider_cache_status(read_tok, write_tok));

        let is_thrash = status == Some("thrash")
            || (prior_bucket_cached && read_tok == 0 && write_tok >= THRASH_MIN_CREATION_TOKENS);

        if read_tok > 0 || write_tok > 0 {
            seen_cached_buckets.insert(bucket_key);
        }

        if is_thrash {
            thrash_events += 1;
            current_thrash_streak += 1;
            max_consecutive_thrash_streak =
                max_consecutive_thrash_streak.max(current_thrash_streak);
        } else {
            current_thrash_streak = 0;
        }

        if let Some(inp_tok) = effective_input {
            per_turn_input_tokens.push(inp_tok);
        }

        let parsed_ts = DateTime::parse_from_rfc3339(rec.timestamp.trim()).ok();
        turn_observations.push(TurnObservation {
            route: route.clone(),
            model: model.clone(),
            timestamp: parsed_ts,
            input_tokens: effective_input,
            output_tokens: effective_output,
        });

        let m_acc = model_map.entry(model).or_default();
        m_acc.requests += 1;
        m_acc.cost_usd += cost;
        m_acc.cache_read_tokens = m_acc.cache_read_tokens.saturating_add(read_tok);
        m_acc.cache_write_tokens = m_acc.cache_write_tokens.saturating_add(write_tok);
        if is_thrash {
            m_acc.thrash_events += 1;
        }

        let r_acc = route_map.entry(route).or_default();
        r_acc.requests += 1;
        r_acc.cost_usd += cost;
        r_acc.cache_read_tokens = r_acc.cache_read_tokens.saturating_add(read_tok);
        r_acc.cache_write_tokens = r_acc.cache_write_tokens.saturating_add(write_tok);

        if let Some(cause) = sanitize_label(rec.cache_miss_cause.as_deref()) {
            let c_acc = cause_map.entry(cause).or_default();
            c_acc.count += 1;
            if let Some(section) = sanitize_label(rec.first_divergent_section.as_deref()) {
                *c_acc.sections.entry(section).or_default() += 1;
            }
        }
    }

    let total_cache_tokens = provider_cache_read_tokens.saturating_add(provider_cache_write_tokens);
    let provider_cache_hit_ratio = if total_cache_tokens == 0 {
        None
    } else {
        Some(provider_cache_read_tokens as f64 / total_cache_tokens as f64)
    };

    let token_growth = compute_token_growth(per_turn_input_tokens);
    let rapid_retry_bursts = detect_rapid_retry_bursts(&turn_observations);
    let thrash_streak_warning = max_consecutive_thrash_streak >= THRASH_STREAK_THRESHOLD;

    let mut warnings = Vec::new();
    if let Some(ref msg) = token_growth.warning_message {
        warnings.push(msg.clone());
    }
    if thrash_streak_warning {
        warnings.push(format!(
            "Consecutive prompt-cache thrash streak of {max_consecutive_thrash_streak} turns detected \
             (threshold >= {THRASH_STREAK_THRESHOLD}). Stabilize system prompts / tool order or pass \
             `--canonicalize-tools` / `--show-prefix-diff`."
        ));
    }
    for burst in &rapid_retry_bursts {
        warnings.push(format!(
            "Rapid retry / stuck loop detected: {}",
            burst.reason
        ));
    }

    let mut cache_miss_causes: Vec<TraceMissCauseSummary> = cause_map
        .into_iter()
        .map(|(cause, acc)| {
            let top_divergent_section = acc
                .sections
                .into_iter()
                .max_by(|(sec_a, cnt_a), (sec_b, cnt_b)| {
                    cnt_a.cmp(cnt_b).then_with(|| sec_b.cmp(sec_a))
                })
                .map(|(sec, _)| sec);
            let guidance = explain_miss_cause(&cause);
            TraceMissCauseSummary {
                cause,
                count: acc.count,
                top_divergent_section,
                title: guidance.title.to_owned(),
                explanation: guidance.plain_english.to_owned(),
                fix_action: guidance.fix_action.to_owned(),
                inspect_rule: guidance.inspect_rule.map(str::to_owned),
            }
        })
        .collect();
    cache_miss_causes.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.cause.cmp(&b.cause)));

    let mut by_model: Vec<TraceModelSummary> = model_map
        .into_iter()
        .map(|(model, acc)| TraceModelSummary {
            model,
            requests: acc.requests,
            cost_usd: acc.cost_usd,
            cache_read_tokens: acc.cache_read_tokens,
            cache_write_tokens: acc.cache_write_tokens,
            thrash_events: acc.thrash_events,
        })
        .collect();
    by_model.sort_by(|a, b| {
        b.cost_usd
            .total_cmp(&a.cost_usd)
            .then_with(|| b.requests.cmp(&a.requests))
            .then_with(|| a.model.cmp(&b.model))
    });

    let mut by_route: Vec<TraceRouteSummary> = route_map
        .into_iter()
        .map(|(route, acc)| TraceRouteSummary {
            route,
            requests: acc.requests,
            cost_usd: acc.cost_usd,
            cache_read_tokens: acc.cache_read_tokens,
            cache_write_tokens: acc.cache_write_tokens,
        })
        .collect();
    by_route.sort_by(|a, b| {
        b.cost_usd
            .total_cmp(&a.cost_usd)
            .then_with(|| b.requests.cmp(&a.requests))
            .then_with(|| a.route.cmp(&b.route))
    });

    Ok(TraceAnalysis {
        trace_path: path.display().to_string(),
        total_requests,
        total_cost_usd,
        total_input_tokens,
        total_output_tokens,
        provider_cache_read_tokens,
        provider_cache_write_tokens,
        provider_cache_hit_ratio,
        provider_cache_saved_usd,
        thrash_events,
        thrash_write_surcharge_usd,
        canonicalized_requests,
        budget_rejections,
        token_growth,
        loop_diagnostics: LoopDiagnostics {
            max_consecutive_thrash_streak,
            thrash_streak_warning,
            rapid_retry_bursts,
            warnings,
        },
        cache_miss_causes,
        by_model,
        by_route,
        malformed_lines_skipped,
        truncated,
    })
}

fn format_hit_ratio(ratio: Option<f64>) -> String {
    match ratio {
        Some(r) => format!("{:.1}%", r * 100.0),
        None => "n/a".to_string(),
    }
}

/// Render a clean human-readable terminal table for `tt proxy analyze`.
#[must_use]
pub fn render_table(a: &TraceAnalysis) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "TokenTrimmer Proxy Trace Analysis — {}", a.trace_path);

    if a.total_requests == 0 {
        out.push_str("\nNo requests recorded in this trace file.\n");
        if a.malformed_lines_skipped > 0 {
            let _ = writeln!(
                out,
                "(Skipped {} malformed JSONL line(s).)",
                a.malformed_lines_skipped
            );
        }
        return out;
    }

    out.push('\n');
    let _ = writeln!(
        out,
        "  Requests:                        {}",
        a.total_requests
    );
    let _ = writeln!(
        out,
        "  Total cost:                      ${:.4}",
        a.total_cost_usd
    );
    let _ = writeln!(
        out,
        "  Tokens (in / out):               {} / {}",
        format_compact_tokens(a.total_input_tokens),
        format_compact_tokens(a.total_output_tokens),
    );
    let _ = writeln!(
        out,
        "  Provider cache hit ratio:        {} ({} read / {} write)",
        format_hit_ratio(a.provider_cache_hit_ratio),
        format_compact_tokens(a.provider_cache_read_tokens),
        format_compact_tokens(a.provider_cache_write_tokens),
    );
    let _ = writeln!(
        out,
        "  Provider cache saved:            ${:.4}",
        a.provider_cache_saved_usd
    );
    let _ = writeln!(
        out,
        "  Thrash events / write surcharge: {} (${:.4})",
        a.thrash_events, a.thrash_write_surcharge_usd
    );
    let _ = writeln!(
        out,
        "  Max consecutive thrash streak:   {}",
        a.loop_diagnostics.max_consecutive_thrash_streak
    );
    if a.canonicalized_requests > 0 {
        let _ = writeln!(
            out,
            "  Canonicalized tool requests:     {}",
            a.canonicalized_requests
        );
    }
    if a.budget_rejections > 0 {
        let _ = writeln!(
            out,
            "  Budget rejections (402):         {}",
            a.budget_rejections
        );
    }

    if let (Some(first), Some(peak)) = (
        a.token_growth.first_input_tokens,
        a.token_growth.peak_input_tokens,
    ) {
        let ratio_str = a
            .token_growth
            .growth_ratio
            .map(|r| format!("{r:.1}x"))
            .unwrap_or_else(|| "n/a".to_string());
        let _ = writeln!(
            out,
            "  Input token growth (first→peak): {} → {} ({ratio_str} over {} turns)",
            format_compact_tokens(first),
            format_compact_tokens(peak),
            a.token_growth.turns_with_input_tokens,
        );
    }

    if !a.loop_diagnostics.warnings.is_empty() {
        out.push_str("\nWarnings\n");
        for w in &a.loop_diagnostics.warnings {
            let _ = writeln!(out, "  ! {w}");
        }
    }

    if !a.by_model.is_empty() {
        out.push_str("\nBy Model\n");
        let _ = writeln!(
            out,
            "  {:<28} {:>8} {:>12} {:>12} {:>12} {:>8}",
            "Model", "Reqs", "Spend", "Cache Read", "Cache Write", "Thrash"
        );
        let _ = writeln!(out, "  {}", "-".repeat(86));
        for m in &a.by_model {
            let _ = writeln!(
                out,
                "  {:<28} {:>8} {:>12} {:>12} {:>12} {:>8}",
                m.model,
                m.requests,
                format!("${:.4}", m.cost_usd),
                format_compact_tokens(m.cache_read_tokens),
                format_compact_tokens(m.cache_write_tokens),
                m.thrash_events,
            );
        }
    }

    if !a.cache_miss_causes.is_empty() {
        out.push_str("\nCache Miss Root Causes\n");
        for c in &a.cache_miss_causes {
            let section = c.top_divergent_section.as_deref().unwrap_or("(unknown)");
            let _ = writeln!(
                out,
                "  - {} ({}, ×{}, section: {section})",
                c.title, c.cause, c.count
            );
            let _ = writeln!(out, "    What happened: {}", c.explanation);
            let _ = writeln!(out, "    Fix: {}", c.fix_action);
        }
    }

    if a.malformed_lines_skipped > 0 {
        let _ = writeln!(
            out,
            "\nNote: skipped {} malformed JSONL line(s).",
            a.malformed_lines_skipped
        );
    }
    if a.truncated {
        out.push_str("\nNote: trace file exceeded the 10 MiB scan cap and was truncated.\n");
    }

    out
}

/// Render a copy-pasteable Markdown summary for PRs, issues, or CI job summaries.
#[must_use]
pub fn render_markdown(a: &TraceAnalysis) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "### TokenTrimmer Proxy Trace Analysis (`{}`)\n",
        a.trace_path
    );

    if a.total_requests == 0 {
        out.push_str("_No requests recorded in this trace file._\n");
        return out;
    }

    let _ = writeln!(out, "- **Requests:** {}", a.total_requests);
    let _ = writeln!(out, "- **Total Cost:** `${:.4}`", a.total_cost_usd);
    let _ = writeln!(
        out,
        "- **Provider Cache Hit Ratio:** `{}` (`{}` read / `{}` write)",
        format_hit_ratio(a.provider_cache_hit_ratio),
        format_compact_tokens(a.provider_cache_read_tokens),
        format_compact_tokens(a.provider_cache_write_tokens),
    );
    let _ = writeln!(
        out,
        "- **Provider Cache Saved:** `${:.4}`",
        a.provider_cache_saved_usd
    );
    let _ = writeln!(
        out,
        "- **Thrash Events:** `{}` (write surcharge `${:.4}`, max streak `{}`)",
        a.thrash_events,
        a.thrash_write_surcharge_usd,
        a.loop_diagnostics.max_consecutive_thrash_streak,
    );
    if a.canonicalized_requests > 0 {
        let _ = writeln!(
            out,
            "- **Canonicalized Tool Requests:** `{}`",
            a.canonicalized_requests
        );
    }
    if a.budget_rejections > 0 {
        let _ = writeln!(
            out,
            "- **Budget Rejections (402):** `{}`",
            a.budget_rejections
        );
    }
    if let (Some(first), Some(peak)) = (
        a.token_growth.first_input_tokens,
        a.token_growth.peak_input_tokens,
    ) {
        let ratio = a
            .token_growth
            .growth_ratio
            .map(|r| format!("{r:.1}x"))
            .unwrap_or_else(|| "n/a".to_string());
        let _ = writeln!(
            out,
            "- **Input Token Growth:** `{}` → `{}` (`{ratio}` across {} turns)",
            format_compact_tokens(first),
            format_compact_tokens(peak),
            a.token_growth.turns_with_input_tokens,
        );
    }

    if !a.loop_diagnostics.warnings.is_empty() {
        out.push_str("\n#### Warnings\n\n");
        for w in &a.loop_diagnostics.warnings {
            let _ = writeln!(out, "- **Warning:** {w}");
        }
    }

    if !a.by_model.is_empty() {
        out.push_str("\n#### By Model\n\n");
        out.push_str("| Model | Requests | Spend | Cache Read | Cache Write | Thrash |\n");
        out.push_str("| :--- | ---: | ---: | ---: | ---: | ---: |\n");
        for m in &a.by_model {
            let _ = writeln!(
                out,
                "| `{}` | {} | `${:.4}` | `{}` | `{}` | {} |",
                m.model,
                m.requests,
                m.cost_usd,
                format_compact_tokens(m.cache_read_tokens),
                format_compact_tokens(m.cache_write_tokens),
                m.thrash_events,
            );
        }
    }

    if !a.cache_miss_causes.is_empty() {
        out.push_str("\n#### Cache Miss Root Causes\n\n");
        for c in &a.cache_miss_causes {
            let _ = writeln!(
                out,
                "- **{}** (`{}`, {}x): {} **Fix:** {}",
                c.title, c.cause, c.count, c.explanation, c.fix_action
            );
        }
    }

    out
}

/// Render pretty JSON output for `tt proxy analyze --format json`.
#[must_use]
pub fn render_json(a: &TraceAnalysis) -> String {
    let mut s = serde_json::to_string_pretty(a)
        .unwrap_or_else(|e| format!("{{\"error\":\"serialize trace analysis: {e}\"}}"));
    s.push('\n');
    s
}

/// Validate `--max-cost-usd` and evaluate exit-code gates against `analysis`.
/// Returns a list of tripped gate messages (empty = pass).
pub fn evaluate_gates(
    analysis: &TraceAnalysis,
    max_cost_usd: Option<f64>,
    fail_on_thrash: bool,
) -> Result<Vec<String>> {
    if let Some(cap) = max_cost_usd {
        if !cap.is_finite() || cap < 0.0 {
            bail!("--max-cost-usd must be a finite non-negative number (got {cap})");
        }
    }
    let mut failures = Vec::new();
    if let Some(cap) = max_cost_usd {
        if analysis.total_cost_usd > cap {
            failures.push(format!(
                "trace cost ${:.4} exceeded --max-cost-usd ${cap:.4}",
                analysis.total_cost_usd
            ));
        }
    }
    if fail_on_thrash && analysis.thrash_events > 0 {
        failures.push(format!(
            "trace recorded {} prompt-cache thrash event(s) (--fail-on-thrash)",
            analysis.thrash_events
        ));
    }
    Ok(failures)
}

/// Execute `tt proxy analyze <TRACE_PATH>` end-to-end: analyze bounded trace,
/// print formatted report to stdout, and fail with a clear stderr message when
/// `--max-cost-usd` or `--fail-on-thrash` gates trip.
pub fn run_analyze(
    trace_path: &Path,
    format: AnalyzeFormat,
    max_cost_usd: Option<f64>,
    fail_on_thrash: bool,
) -> Result<()> {
    if let Some(cap) = max_cost_usd {
        if !cap.is_finite() || cap < 0.0 {
            bail!("--max-cost-usd must be a finite non-negative number (got {cap})");
        }
    }

    let analysis = analyze_trace_file(trace_path, MAX_LOG_FILE_BYTES)?;
    let rendered = match format {
        AnalyzeFormat::Table => render_table(&analysis),
        AnalyzeFormat::Markdown => render_markdown(&analysis),
        AnalyzeFormat::Json => render_json(&analysis),
    };
    print!("{rendered}");

    let gate_failures = evaluate_gates(&analysis, max_cost_usd, fail_on_thrash)?;
    if !gate_failures.is_empty() {
        for msg in &gate_failures {
            eprintln!("tt proxy analyze: FAIL — {msg}");
        }
        bail!("trace analysis gate failed: {}", gate_failures.join("; "));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_trace(lines: &[&str]) -> tempfile::NamedTempFile {
        let mut f = tempfile::NamedTempFile::new().unwrap();
        use std::io::Write as _;
        for line in lines {
            writeln!(f, "{line}").unwrap();
        }
        f.flush().unwrap();
        f
    }

    #[test]
    fn healthy_session_passes_gates_with_zero_warnings() {
        let trace = write_trace(&[
            r#"{"timestamp":"2026-12-20T00:00:00Z","mode":"bypass","route":"POST /v1/messages","model":"claude-sonnet-4-6","input_tokens":4000,"output_tokens":300,"cost_usd":0.02,"provider_cache_read_tokens":0,"provider_cache_write_tokens":4000,"provider_cache_status":"write","provider_cache_saved_usd":0.0,"canonicalized_tools":true}"#,
            r#"{"timestamp":"2026-12-20T00:00:15Z","mode":"bypass","route":"POST /v1/messages","model":"claude-sonnet-4-6","input_tokens":4800,"output_tokens":350,"cost_usd":0.01,"provider_cache_read_tokens":4000,"provider_cache_write_tokens":800,"provider_cache_status":"hit-and-write","provider_cache_saved_usd":0.0108}"#,
            r#"{"timestamp":"2026-12-20T00:00:32Z","mode":"bypass","route":"POST /v1/messages","model":"claude-sonnet-4-6","input_tokens":5600,"output_tokens":280,"cost_usd":0.01,"provider_cache_read_tokens":4800,"provider_cache_write_tokens":800,"provider_cache_status":"hit-and-write","provider_cache_saved_usd":0.0130}"#,
            r#"{"timestamp":"2026-12-20T00:00:50Z","mode":"bypass","route":"POST /v1/messages","model":"claude-sonnet-4-6","input_tokens":6400,"output_tokens":250,"cost_usd":0.01,"provider_cache_read_tokens":5600,"provider_cache_write_tokens":800,"provider_cache_status":"hit-and-write","provider_cache_saved_usd":0.0151}"#,
        ]);

        let a = analyze_trace_file(trace.path(), MAX_LOG_FILE_BYTES).unwrap();
        assert_eq!(a.total_requests, 4);
        assert!((a.total_cost_usd - 0.05).abs() < 1e-12);
        assert_eq!(a.thrash_events, 0);
        assert_eq!(a.canonicalized_requests, 1);
        assert_eq!(a.budget_rejections, 0);
        assert_eq!(a.loop_diagnostics.max_consecutive_thrash_streak, 0);
        assert!(!a.loop_diagnostics.thrash_streak_warning);
        assert!(a.loop_diagnostics.rapid_retry_bursts.is_empty());
        assert!(!a.token_growth.quadratic_blowup_warning);
        assert!(a.loop_diagnostics.warnings.is_empty());

        let gates = evaluate_gates(&a, Some(0.10), true).unwrap();
        assert!(gates.is_empty());

        let table = render_table(&a);
        assert!(table.contains("Requests:"));
        assert!(table.contains("Canonicalized tool requests:"));
        let md = render_markdown(&a);
        assert!(md.contains("### TokenTrimmer Proxy Trace Analysis"));
        let json_str = render_json(&a);
        let parsed: serde_json::Value = serde_json::from_str(&json_str).unwrap();
        assert_eq!(parsed["total_requests"], 4);
    }

    #[test]
    fn detects_quadratic_context_blowup_and_ignores_single_outlier_spike() {
        // Monotonic steep growth across 5 turns: 2k -> 4.5k -> 7.5k -> 11k -> 15k (7.5x).
        let blowup = write_trace(&[
            r#"{"timestamp":"2026-12-20T00:00:00Z","mode":"bypass","route":"POST /v1/messages","model":"claude-sonnet-4-6","input_tokens":2000,"output_tokens":400,"cost_usd":0.01}"#,
            r#"{"timestamp":"2026-12-20T00:00:15Z","mode":"bypass","route":"POST /v1/messages","model":"claude-sonnet-4-6","input_tokens":4500,"output_tokens":400,"cost_usd":0.02}"#,
            r#"{"timestamp":"2026-12-20T00:00:30Z","mode":"bypass","route":"POST /v1/messages","model":"claude-sonnet-4-6","input_tokens":7500,"output_tokens":400,"cost_usd":0.03}"#,
            r#"{"timestamp":"2026-12-20T00:00:45Z","mode":"bypass","route":"POST /v1/messages","model":"claude-sonnet-4-6","input_tokens":11000,"output_tokens":400,"cost_usd":0.04}"#,
            r#"{"timestamp":"2026-12-20T00:01:00Z","mode":"bypass","route":"POST /v1/messages","model":"claude-sonnet-4-6","input_tokens":15000,"output_tokens":400,"cost_usd":0.05}"#,
        ]);

        let a = analyze_trace_file(blowup.path(), MAX_LOG_FILE_BYTES).unwrap();
        assert_eq!(a.token_growth.first_input_tokens, Some(2_000));
        assert_eq!(a.token_growth.peak_input_tokens, Some(15_000));
        assert!((a.token_growth.growth_ratio.unwrap() - 7.5).abs() < 1e-9);
        assert!(a.token_growth.quadratic_blowup_warning);
        assert!(a
            .loop_diagnostics
            .warnings
            .iter()
            .any(|w| w.contains("Quadratic context-blowup")));

        // Single one-off spike on turn 2 that drops back to baseline does NOT trigger blowup.
        let spike = write_trace(&[
            r#"{"timestamp":"2026-12-20T00:00:00Z","mode":"bypass","route":"POST /v1/messages","model":"claude-sonnet-4-6","input_tokens":2000,"output_tokens":200,"cost_usd":0.01}"#,
            r#"{"timestamp":"2026-12-20T00:00:20Z","mode":"bypass","route":"POST /v1/messages","model":"claude-sonnet-4-6","input_tokens":10000,"output_tokens":200,"cost_usd":0.03}"#,
            r#"{"timestamp":"2026-12-20T00:00:40Z","mode":"bypass","route":"POST /v1/messages","model":"claude-sonnet-4-6","input_tokens":2100,"output_tokens":200,"cost_usd":0.01}"#,
            r#"{"timestamp":"2026-12-20T00:01:00Z","mode":"bypass","route":"POST /v1/messages","model":"claude-sonnet-4-6","input_tokens":2050,"output_tokens":200,"cost_usd":0.01}"#,
        ]);
        let s = analyze_trace_file(spike.path(), MAX_LOG_FILE_BYTES).unwrap();
        assert!(!s.token_growth.quadratic_blowup_warning);
    }

    #[test]
    fn detects_thrash_streak_root_causes_rapid_retries_and_gating_failures() {
        let trace = write_trace(&[
            r#"{"timestamp":"2026-12-20T00:00:00Z","mode":"bypass","route":"POST /v1/messages","model":"claude-sonnet-4-6","input_tokens":5000,"output_tokens":100,"cost_usd":0.10,"provider_cache_read_tokens":200,"provider_cache_write_tokens":4800,"provider_cache_status":"thrash","cache_write_surcharge_usd":0.015,"cache_miss_cause":"system_volatile_line","first_divergent_section":"system"}"#,
            r#"{"timestamp":"2026-12-20T00:00:01Z","mode":"bypass","route":"POST /v1/messages","model":"claude-sonnet-4-6","input_tokens":5200,"output_tokens":100,"cost_usd":0.10,"provider_cache_read_tokens":200,"provider_cache_write_tokens":5000,"provider_cache_status":"thrash","cache_write_surcharge_usd":0.016,"cache_miss_cause":"system_volatile_line","first_divergent_section":"system"}"#,
            r#"{"timestamp":"2026-12-20T00:00:02Z","mode":"bypass","route":"POST /v1/messages","model":"claude-sonnet-4-6","input_tokens":5400,"output_tokens":100,"cost_usd":0.10,"provider_cache_read_tokens":200,"provider_cache_write_tokens":5200,"provider_cache_status":"thrash","cache_write_surcharge_usd":0.017,"cache_miss_cause":"tools_reordered","first_divergent_section":"tools"}"#,
            r#"{"timestamp":"2026-12-20T00:00:03Z","mode":"bypass","route":"POST /v1/messages","model":"claude-sonnet-4-6","input_tokens":5400,"output_tokens":0,"cost_usd":0.0,"budget_rejected":true}"#,
        ]);

        let a = analyze_trace_file(trace.path(), MAX_LOG_FILE_BYTES).unwrap();
        assert_eq!(a.total_requests, 4);
        assert_eq!(a.thrash_events, 3);
        assert!((a.thrash_write_surcharge_usd - 0.048).abs() < 1e-12);
        assert_eq!(a.budget_rejections, 1);
        assert_eq!(a.loop_diagnostics.max_consecutive_thrash_streak, 3);
        assert!(a.loop_diagnostics.thrash_streak_warning);
        assert_eq!(a.loop_diagnostics.rapid_retry_bursts.len(), 1);
        assert_eq!(a.loop_diagnostics.rapid_retry_bursts[0].count, 4);

        // Plain-English root-cause breakdown via explain_miss_cause.
        assert_eq!(a.cache_miss_causes.len(), 2);
        assert_eq!(a.cache_miss_causes[0].cause, "system_volatile_line");
        assert_eq!(a.cache_miss_causes[0].count, 2);
        assert_eq!(
            a.cache_miss_causes[0].title,
            "Changing text inside the system prompt"
        );
        assert_eq!(
            a.cache_miss_causes[0].inspect_rule.as_deref(),
            Some("prompt-volatile-in-system-prompt")
        );

        // Both gates trip cleanly.
        let gate_failures = evaluate_gates(&a, Some(0.25), true).unwrap();
        assert_eq!(gate_failures.len(), 2);
        assert!(gate_failures[0].contains("exceeded --max-cost-usd"));
        assert!(gate_failures[1].contains("--fail-on-thrash"));

        // Invalid negative --max-cost-usd fails closed.
        assert!(evaluate_gates(&a, Some(-1.0), false).is_err());

        let md = render_markdown(&a);
        assert!(md.contains("Changing text inside the system prompt"));
        assert!(md.contains("Rapid retry / stuck loop detected"));
    }

    #[test]
    fn bounded_reader_truncates_oversized_file_and_skips_malformed_lines() {
        let trace = write_trace(&[
            r#"{"timestamp":"2026-12-20T00:00:00Z","mode":"bypass","route":"POST /v1/chat/completions","model":"gpt-5.4","input_tokens":1000,"output_tokens":100,"cost_usd":0.01}"#,
            "not valid json",
            r#"{"timestamp":"2026-12-20T00:00:10Z","mode":"bypass","route":"POST /v1/chat/completions","model":"gpt-5.4","input_tokens":1200,"output_tokens":100,"cost_usd":0.02}"#,
        ]);

        let full = analyze_trace_file(trace.path(), MAX_LOG_FILE_BYTES).unwrap();
        assert_eq!(full.total_requests, 2);
        assert_eq!(full.malformed_lines_skipped, 1);
        assert!(!full.truncated);

        // Cap right after line 1 -> truncates cleanly.
        let line1_len = std::fs::read_to_string(trace.path())
            .unwrap()
            .lines()
            .next()
            .unwrap()
            .len() as u64
            + 1;
        let capped = analyze_trace_file(trace.path(), line1_len).unwrap();
        assert_eq!(capped.total_requests, 1);
        assert!(capped.truncated);
    }

    #[test]
    fn detects_stalled_identical_token_retry_loop_without_timestamps() {
        let trace = write_trace(&[
            r#"{"mode":"bypass","route":"POST /v1/chat/completions","model":"gpt-5.4","input_tokens":4000,"output_tokens":0,"cost_usd":0.01}"#,
            r#"{"mode":"bypass","route":"POST /v1/chat/completions","model":"gpt-5.4","input_tokens":4000,"output_tokens":0,"cost_usd":0.01}"#,
            r#"{"mode":"bypass","route":"POST /v1/chat/completions","model":"gpt-5.4","input_tokens":4000,"output_tokens":0,"cost_usd":0.01}"#,
        ]);
        let a = analyze_trace_file(trace.path(), MAX_LOG_FILE_BYTES).unwrap();
        assert_eq!(a.loop_diagnostics.rapid_retry_bursts.len(), 1);
        assert_eq!(a.loop_diagnostics.rapid_retry_bursts[0].count, 3);
        assert!(a.loop_diagnostics.rapid_retry_bursts[0]
            .reason
            .contains("stalled"));
    }
}
