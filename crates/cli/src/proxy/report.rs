//! `tt proxy report` — local coding-agent spend & prompt-cache analytics CLI.
//!
//! Reads bounded daily `YYYY-MM-DD.jsonl` session logs written by `tt proxy`
//! under `~/.tokentrimmer/sessions` (or `--session-log DIR`), aggregates spend,
//! model/route breakdowns, prompt-cache hit ratios, thrash counts, and
//! catalog-priced **provider-native prompt-cache savings** (explicitly distinct
//! from TokenTrimmer gateway fee savings), and renders `table`, `markdown`,
//! `json`, or self-contained zero-JS `html`.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs::File;
use std::io::{BufRead, BufReader, ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::str::FromStr;

use chrono::{Duration as ChronoDuration, NaiveDate, Utc};
use clap::ValueEnum;
use serde::Serialize;

use crate::proxy::prefix_diff::explain_miss_cause;
use crate::proxy::session::StoredLogLine;
use crate::proxy::stream_observe::lookup_model_pricing;
use crate::proxy::tui::format_compact_tokens;

/// Per-file byte cap when scanning daily `YYYY-MM-DD.jsonl` session logs so
/// unexpectedly large logs cannot exhaust memory.
pub const MAX_LOG_FILE_BYTES: u64 = 10 * 1024 * 1024;

/// Default trailing UTC day window for `tt proxy report`.
pub const DEFAULT_REPORT_DAYS: u32 = 7;

/// Minimum allowed trailing UTC day window.
pub const MIN_REPORT_DAYS: u32 = 1;

/// Maximum allowed trailing UTC day window.
pub const MAX_REPORT_DAYS: u32 = 365;

/// Minimum cache-creation token count on a zero-read turn to count as a
/// prompt-cache thrash request in `tt proxy report`.
pub const THRASH_MIN_CREATION_TOKENS: u64 = 1024;

const PROVIDER_CACHE_SAVINGS_NOTE: &str = "Estimated provider-native prompt-cache savings priced \
    from the embedded pricing catalog (not TokenTrimmer gateway fee savings).";

/// Output format for `tt proxy report`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum ReportFormat {
    Table,
    Markdown,
    Json,
    Html,
}

impl FromStr for ReportFormat {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "table" => Ok(Self::Table),
            "markdown" | "md" => Ok(Self::Markdown),
            "json" => Ok(Self::Json),
            "html" => Ok(Self::Html),
            other => Err(format!(
                "unknown report format '{other}' (expected: table, markdown, json, html)"
            )),
        }
    }
}

/// Per-day spend & prompt-cache summary.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DaySummary {
    pub date: String,
    pub requests: u64,
    pub cost_usd: f64,
    pub cache_read_tokens: u64,
    pub cache_creation_tokens: u64,
}

/// Per-model spend & prompt-cache summary (sorted descending by spend).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ModelSummary {
    pub model: String,
    pub requests: u64,
    pub cost_usd: f64,
    pub cache_read_tokens: u64,
    pub cache_creation_tokens: u64,
    pub estimated_provider_cache_saved_usd: f64,
}

/// Per-route spend & prompt-cache summary (normalized path, e.g. `/v1/messages`).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RouteSummary {
    pub route: String,
    pub requests: u64,
    pub cost_usd: f64,
    pub cache_read_tokens: u64,
    pub cache_creation_tokens: u64,
}

/// Aggregated prompt-cache miss / thrash root-cause summary (sorted descending
/// by occurrence count).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CacheMissCauseSummary {
    pub cause: String,
    pub count: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub top_divergent_section: Option<String>,
    pub title: String,
    pub explanation: String,
    pub fix_action: String,
}

/// Aggregated local `tt proxy` spend and prompt-cache report.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ProxyReport {
    pub days: u32,
    pub window_start: String,
    pub window_end: String,
    pub session_log_dir: String,
    pub log_files_found: usize,
    pub total_requests: u64,
    pub total_cost_usd: f64,
    pub by_day: Vec<DaySummary>,
    pub by_model: Vec<ModelSummary>,
    pub by_route: Vec<RouteSummary>,
    pub cache_read_tokens: u64,
    pub cache_creation_tokens: u64,
    pub cache_hit_ratio: Option<f64>,
    pub thrash_requests: u64,
    pub cache_miss_causes: Vec<CacheMissCauseSummary>,
    pub estimated_provider_cache_saved_usd: f64,
    pub provider_cache_savings_note: String,
    pub malformed_lines_skipped: u64,
    pub truncated_files: usize,
}

/// Resolve the default local session-log directory (`~/.tokentrimmer/sessions`).
#[must_use]
pub fn default_session_log_dir() -> PathBuf {
    dirs::home_dir()
        .map(|h| h.join(".tokentrimmer").join("sessions"))
        .unwrap_or_else(|| PathBuf::from("./sessions"))
}

/// Resolve the effective day window (`--today` wins as `1`; otherwise clamped
/// to `1..=365`).
#[must_use]
pub fn resolve_report_days(days: u32, today: bool) -> u32 {
    if today {
        1
    } else {
        days.clamp(MIN_REPORT_DAYS, MAX_REPORT_DAYS)
    }
}

fn finite_nonneg(value: f64) -> Option<f64> {
    (value.is_finite() && value >= 0.0).then_some(if value == 0.0 { 0.0 } else { value })
}

/// Normalize a logged route string (e.g. `"POST /v1/messages"` → `"/v1/messages"`,
/// `"POST /v1beta/models/gemini-3.5-flash:generateContent"` → `"/v1beta/models"`).
#[must_use]
pub fn normalize_route(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "(unknown)".to_string();
    }
    let path = match trimmed.split_once(' ') {
        Some(("GET" | "POST" | "PUT" | "PATCH" | "DELETE" | "HEAD" | "OPTIONS", rest)) => {
            rest.trim()
        }
        _ => trimmed,
    };
    let path = path.split('?').next().unwrap_or(path).trim();
    if path.is_empty() {
        "(unknown)".to_string()
    } else if path.starts_with("/v1beta/models") {
        "/v1beta/models".to_string()
    } else {
        path.to_string()
    }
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

/// Estimate **provider-native prompt-cache savings** (USD) for one log line
/// using the embedded pricing catalog (falling back to any recorded positive
/// `provider_cache_saved_usd` when the model is unknown to the catalog).
fn estimate_line_provider_cache_saved_usd(rec: &StoredLogLine, normalized_route: &str) -> f64 {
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

    rec.provider_cache_saved_usd
        .and_then(finite_nonneg)
        .unwrap_or(0.0)
}

#[derive(Default)]
struct ModelAcc {
    requests: u64,
    cost_usd: f64,
    cache_read_tokens: u64,
    cache_creation_tokens: u64,
    estimated_provider_cache_saved_usd: f64,
}

#[derive(Default)]
struct RouteAcc {
    requests: u64,
    cost_usd: f64,
    cache_read_tokens: u64,
    cache_creation_tokens: u64,
}

#[derive(Default)]
struct CauseAcc {
    count: u64,
    sections: BTreeMap<String, u64>,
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

/// Pure, bounded aggregator reading trailing `days` UTC daily `YYYY-MM-DD.jsonl`
/// session logs from `session_log_dir`.
#[must_use]
pub fn build_report(
    session_log_dir: &Path,
    today_utc: NaiveDate,
    days: u32,
    max_file_bytes: u64,
) -> ProxyReport {
    let clamped_days = days.clamp(MIN_REPORT_DAYS, MAX_REPORT_DAYS);
    let start_date = today_utc - ChronoDuration::days(i64::from(clamped_days - 1));

    let mut log_files_found: usize = 0;
    let mut total_requests: u64 = 0;
    let mut total_cost_usd: f64 = 0.0;
    let mut cache_read_tokens: u64 = 0;
    let mut cache_creation_tokens: u64 = 0;
    let mut thrash_requests: u64 = 0;
    let mut estimated_provider_cache_saved_usd: f64 = 0.0;
    let mut malformed_lines_skipped: u64 = 0;
    let mut truncated_files: usize = 0;

    let mut by_day: Vec<DaySummary> = Vec::new();
    let mut model_map: BTreeMap<String, ModelAcc> = BTreeMap::new();
    let mut route_map: BTreeMap<String, RouteAcc> = BTreeMap::new();
    let mut cause_map: BTreeMap<String, CauseAcc> = BTreeMap::new();

    // Iterate chronologically oldest -> newest so `by_day` is naturally sorted.
    for offset in 0..clamped_days {
        let date = start_date + ChronoDuration::days(i64::from(offset));
        let date_str = date.format("%Y-%m-%d").to_string();
        let path = session_log_dir.join(format!("{date_str}.jsonl"));

        let file = match File::open(&path) {
            Ok(f) => f,
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            Err(_) => continue,
        };
        if !file.metadata().is_ok_and(|m| m.is_file()) {
            continue;
        }
        log_files_found += 1;

        let mut day = DaySummary {
            date: date_str,
            requests: 0,
            cost_usd: 0.0,
            cache_read_tokens: 0,
            cache_creation_tokens: 0,
        };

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
                truncated_files += 1;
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
            let saved_usd = estimate_line_provider_cache_saved_usd(&rec, &route);

            total_requests += 1;
            total_cost_usd += cost;
            cache_read_tokens = cache_read_tokens.saturating_add(read_tok);
            cache_creation_tokens = cache_creation_tokens.saturating_add(write_tok);
            estimated_provider_cache_saved_usd += saved_usd;

            if write_tok > 0 && read_tok == 0 && write_tok >= THRASH_MIN_CREATION_TOKENS {
                thrash_requests += 1;
            }

            day.requests += 1;
            day.cost_usd += cost;
            day.cache_read_tokens = day.cache_read_tokens.saturating_add(read_tok);
            day.cache_creation_tokens = day.cache_creation_tokens.saturating_add(write_tok);

            let m_acc = model_map.entry(model).or_default();
            m_acc.requests += 1;
            m_acc.cost_usd += cost;
            m_acc.cache_read_tokens = m_acc.cache_read_tokens.saturating_add(read_tok);
            m_acc.cache_creation_tokens = m_acc.cache_creation_tokens.saturating_add(write_tok);
            m_acc.estimated_provider_cache_saved_usd += saved_usd;

            let r_acc = route_map.entry(route).or_default();
            r_acc.requests += 1;
            r_acc.cost_usd += cost;
            r_acc.cache_read_tokens = r_acc.cache_read_tokens.saturating_add(read_tok);
            r_acc.cache_creation_tokens = r_acc.cache_creation_tokens.saturating_add(write_tok);

            if let Some(cause) = sanitize_label(rec.cache_miss_cause.as_deref()) {
                let c_acc = cause_map.entry(cause).or_default();
                c_acc.count += 1;
                if let Some(section) = sanitize_label(rec.first_divergent_section.as_deref()) {
                    *c_acc.sections.entry(section).or_default() += 1;
                }
            }
        }

        if day.requests > 0 {
            by_day.push(day);
        }
    }

    let mut by_model: Vec<ModelSummary> = model_map
        .into_iter()
        .map(|(model, acc)| ModelSummary {
            model,
            requests: acc.requests,
            cost_usd: acc.cost_usd,
            cache_read_tokens: acc.cache_read_tokens,
            cache_creation_tokens: acc.cache_creation_tokens,
            estimated_provider_cache_saved_usd: acc.estimated_provider_cache_saved_usd,
        })
        .collect();
    by_model.sort_by(|a, b| {
        b.cost_usd
            .total_cmp(&a.cost_usd)
            .then_with(|| b.requests.cmp(&a.requests))
            .then_with(|| a.model.cmp(&b.model))
    });

    let mut by_route: Vec<RouteSummary> = route_map
        .into_iter()
        .map(|(route, acc)| RouteSummary {
            route,
            requests: acc.requests,
            cost_usd: acc.cost_usd,
            cache_read_tokens: acc.cache_read_tokens,
            cache_creation_tokens: acc.cache_creation_tokens,
        })
        .collect();
    by_route.sort_by(|a, b| {
        b.cost_usd
            .total_cmp(&a.cost_usd)
            .then_with(|| b.requests.cmp(&a.requests))
            .then_with(|| a.route.cmp(&b.route))
    });

    let mut cache_miss_causes: Vec<CacheMissCauseSummary> = cause_map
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
            CacheMissCauseSummary {
                cause,
                count: acc.count,
                top_divergent_section,
                title: guidance.title.to_owned(),
                explanation: guidance.plain_english.to_owned(),
                fix_action: guidance.fix_action.to_owned(),
            }
        })
        .collect();
    cache_miss_causes.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.cause.cmp(&b.cause)));

    let total_cache_tokens = cache_read_tokens.saturating_add(cache_creation_tokens);
    let cache_hit_ratio = if total_cache_tokens == 0 {
        None
    } else {
        Some(cache_read_tokens as f64 / total_cache_tokens as f64)
    };

    ProxyReport {
        days: clamped_days,
        window_start: start_date.format("%Y-%m-%d").to_string(),
        window_end: today_utc.format("%Y-%m-%d").to_string(),
        session_log_dir: session_log_dir.display().to_string(),
        log_files_found,
        total_requests,
        total_cost_usd,
        by_day,
        by_model,
        by_route,
        cache_read_tokens,
        cache_creation_tokens,
        cache_hit_ratio,
        thrash_requests,
        cache_miss_causes,
        estimated_provider_cache_saved_usd,
        provider_cache_savings_note: PROVIDER_CACHE_SAVINGS_NOTE.to_string(),
        malformed_lines_skipped,
        truncated_files,
    }
}

fn format_hit_ratio(ratio: Option<f64>) -> String {
    match ratio {
        Some(r) => format!("{:.1}%", r * 100.0),
        None => "n/a".to_string(),
    }
}

fn plural(count: u64, singular: &'static str, plural_word: &'static str) -> &'static str {
    if count == 1 {
        singular
    } else {
        plural_word
    }
}

fn resolve_cause_copy(c: &CacheMissCauseSummary) -> (&str, &str, &str) {
    let guidance = explain_miss_cause(&c.cause);
    let title = if c.title.is_empty() {
        guidance.title
    } else {
        c.title.as_str()
    };
    let explanation = if c.explanation.is_empty() {
        guidance.plain_english
    } else {
        c.explanation.as_str()
    };
    let fix_action = if c.fix_action.is_empty() {
        guidance.fix_action
    } else {
        c.fix_action.as_str()
    };
    (title, explanation, fix_action)
}

fn escape_markdown_cell(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '|' => out.push_str("\\|"),
            '\n' | '\r' => out.push(' '),
            other => out.push(other),
        }
    }
    out
}

/// Build a concise 1-2 sentence plain-English executive summary for Markdown
/// and HTML report headers. Returns `None` when no requests were recorded.
fn build_executive_summary(report: &ProxyReport) -> Option<String> {
    if report.total_requests == 0 {
        return None;
    }

    let req_word = plural(report.total_requests, "request", "requests");
    if report.thrash_requests > 0 || !report.cache_miss_causes.is_empty() {
        let hit_part = match report.cache_hit_ratio {
            Some(r) => format!(
                "Prompt-cache hit rate was {:.1}% across {} {req_word}",
                r * 100.0,
                report.total_requests
            ),
            None => format!(
                "Observed {} {req_word} with no provider prompt-cache hits yet",
                report.total_requests
            ),
        };
        if let Some(top) = report.cache_miss_causes.first() {
            let (title, _, _) = resolve_cause_copy(top);
            if report.thrash_requests > 0 {
                let thrash_word = plural(report.thrash_requests, "request", "requests");
                return Some(format!(
                    "{hit_part}, with {} thrash {thrash_word}. Top waste cause: {title} ({}, {}x).",
                    report.thrash_requests, top.cause, top.count
                ));
            }
            let logged_misses: u64 = report.cache_miss_causes.iter().map(|c| c.count).sum();
            let miss_word = plural(logged_misses, "event", "events");
            return Some(format!(
                "{hit_part}, with {logged_misses} logged cache-miss {miss_word}. Top waste cause: {title} ({}, {}x).",
                top.cause, top.count
            ));
        }
        let thrash_word = plural(report.thrash_requests, "request", "requests");
        return Some(format!(
            "{hit_part}, with {} thrash {thrash_word} and no cause labels logged yet. Re-run with `tt proxy --show-prefix-diff` to pinpoint the prefix change.",
            report.thrash_requests
        ));
    }

    match report.cache_hit_ratio {
        Some(r) if r >= 0.5 => Some(format!(
            "Prompt caching is healthy at {:.1}% hit rate across {} {req_word} with zero thrash events, saving an estimated ${:.4} in provider-native cache discounts.",
            r * 100.0,
            report.total_requests,
            report.estimated_provider_cache_saved_usd
        )),
        Some(r) => Some(format!(
            "Prompt-cache hit rate is {:.1}% across {} {req_word} with zero thrash events. Run `tt-inspect .` to check if more of your static prefix can be cached.",
            r * 100.0,
            report.total_requests
        )),
        None => Some(format!(
            "Captured {} {req_word} totaling ${:.4} with no provider prompt-cache activity or thrash events recorded yet.",
            report.total_requests, report.total_cost_usd
        )),
    }
}

/// Render a clean terminal table summary.
#[must_use]
pub fn render_table(report: &ProxyReport) -> String {
    let mut out = String::new();
    let day_label = if report.days == 1 { "day" } else { "days" };
    out.push_str(&format!(
        "TokenTrimmer Proxy Report — last {} {day_label} ({} .. {})\n",
        report.days, report.window_start, report.window_end
    ));
    out.push_str(&format!("Session logs: {}\n", report.session_log_dir));

    if report.total_requests == 0 {
        out.push_str("\nNo local `tt proxy` requests found in this window.\n");
        out.push_str(
            "Start `tt proxy` and point your coding agent at http://127.0.0.1:31415 to capture spend and prompt-cache metrics.\n",
        );
        if report.malformed_lines_skipped > 0 {
            out.push_str(&format!(
                "(Skipped {} malformed JSONL line(s).)\n",
                report.malformed_lines_skipped
            ));
        }
        return out;
    }

    out.push('\n');
    out.push_str(&format!(
        "  Requests:                               {}\n",
        report.total_requests
    ));
    out.push_str(&format!(
        "  Total spend:                            ${:.4}\n",
        report.total_cost_usd
    ));
    out.push_str(&format!(
        "  Provider-native prompt-cache savings:   ${:.4} (catalog estimate)\n",
        report.estimated_provider_cache_saved_usd
    ));
    out.push_str(&format!(
        "  Prompt-cache hit ratio:                 {} ({} read / {} created)\n",
        format_hit_ratio(report.cache_hit_ratio),
        format_compact_tokens(report.cache_read_tokens),
        format_compact_tokens(report.cache_creation_tokens),
    ));
    out.push_str(&format!(
        "  Cache thrash requests (>=1024w, 0r):    {}\n",
        report.thrash_requests
    ));

    if !report.by_day.is_empty() {
        out.push_str("\nBy Day (UTC)\n");
        out.push_str(&format!(
            "  {:<12} {:>8} {:>12} {:>12} {:>12}\n",
            "Date", "Reqs", "Spend", "Cache Read", "Cache Write"
        ));
        out.push_str(&format!("  {}\n", "-".repeat(60)));
        for d in &report.by_day {
            out.push_str(&format!(
                "  {:<12} {:>8} {:>12} {:>12} {:>12}\n",
                d.date,
                d.requests,
                format!("${:.4}", d.cost_usd),
                format_compact_tokens(d.cache_read_tokens),
                format_compact_tokens(d.cache_creation_tokens),
            ));
        }
    }

    if !report.by_model.is_empty() {
        out.push_str("\nTop Models (by spend)\n");
        out.push_str(&format!(
            "  {:<28} {:>8} {:>12} {:>14}\n",
            "Model", "Reqs", "Spend", "Cache Saved*"
        ));
        out.push_str(&format!("  {}\n", "-".repeat(66)));
        for m in &report.by_model {
            out.push_str(&format!(
                "  {:<28} {:>8} {:>12} {:>14}\n",
                m.model,
                m.requests,
                format!("${:.4}", m.cost_usd),
                format!("${:.4}", m.estimated_provider_cache_saved_usd),
            ));
        }
    }

    if !report.by_route.is_empty() {
        out.push_str("\nBy Route\n");
        out.push_str(&format!(
            "  {:<24} {:>8} {:>12} {:>12} {:>12}\n",
            "Route", "Reqs", "Spend", "Cache Read", "Cache Write"
        ));
        out.push_str(&format!("  {}\n", "-".repeat(72)));
        for r in &report.by_route {
            out.push_str(&format!(
                "  {:<24} {:>8} {:>12} {:>12} {:>12}\n",
                r.route,
                r.requests,
                format!("${:.4}", r.cost_usd),
                format_compact_tokens(r.cache_read_tokens),
                format_compact_tokens(r.cache_creation_tokens),
            ));
        }
    }

    if !report.cache_miss_causes.is_empty() {
        out.push_str("\nCache Miss Causes\n");
        out.push_str(&format!(
            "  {:<28} {:>8} {:<24}\n",
            "Cause", "Count", "Top Divergent Section"
        ));
        out.push_str(&format!("  {}\n", "-".repeat(62)));
        for c in &report.cache_miss_causes {
            let (_, explanation, fix_action) = resolve_cause_copy(c);
            out.push_str(&format!(
                "  {:<28} {:>8} {:<24}\n",
                c.cause,
                c.count,
                c.top_divergent_section.as_deref().unwrap_or("(unknown)"),
            ));
            out.push_str(&format!("    What happened: {explanation}\n"));
            out.push_str(&format!("    Fix: {fix_action}\n"));
        }
    }

    out.push_str("\n*Provider-native prompt-cache savings (estimated from embedded catalog; not TokenTrimmer gateway fee savings).\n");
    if report.malformed_lines_skipped > 0 {
        out.push_str(&format!(
            "Note: skipped {} malformed JSONL line(s).\n",
            report.malformed_lines_skipped
        ));
    }
    if report.truncated_files > 0 {
        out.push_str(&format!(
            "Note: {} session log file(s) exceeded the 10 MiB per-file scan cap and were truncated.\n",
            report.truncated_files
        ));
    }

    out
}

/// Render a copy-pasteable Markdown summary card for Slack, PRs, or X.
#[must_use]
pub fn render_markdown(report: &ProxyReport) -> String {
    let mut out = String::new();
    let day_label = if report.days == 1 { "day" } else { "days" };
    out.push_str(&format!(
        "### TokenTrimmer Local Proxy Spend & Cache Report ({} {day_label}: {} .. {})\n\n",
        report.days, report.window_start, report.window_end
    ));

    if report.total_requests == 0 {
        out.push_str("_No local `tt proxy` requests recorded in this window._\n");
        return out;
    }

    if let Some(summary) = build_executive_summary(report) {
        out.push_str(&format!("> {summary}\n\n"));
    }

    out.push_str(&format!("- **Requests:** {}\n", report.total_requests));
    out.push_str(&format!(
        "- **Total Spend:** `${:.4}`\n",
        report.total_cost_usd
    ));
    out.push_str(&format!(
        "- **Estimated Provider-Native Prompt-Cache Savings:** `${:.4}`\n",
        report.estimated_provider_cache_saved_usd
    ));
    out.push_str(&format!(
        "- **Prompt-Cache Hit Ratio:** `{}` (`{}` read / `{}` created)\n",
        format_hit_ratio(report.cache_hit_ratio),
        format_compact_tokens(report.cache_read_tokens),
        format_compact_tokens(report.cache_creation_tokens),
    ));
    out.push_str(&format!(
        "- **Cache Thrash Requests** (`>=1024` created, `0` read): `{}`\n",
        report.thrash_requests
    ));

    if !report.by_model.is_empty() {
        out.push_str("\n#### Top Models\n\n");
        out.push_str("| Model | Requests | Spend | Est. Provider Cache Saved |\n");
        out.push_str("| :--- | ---: | ---: | ---: |\n");
        for m in &report.by_model {
            out.push_str(&format!(
                "| `{}` | {} | `${:.4}` | `${:.4}` |\n",
                m.model, m.requests, m.cost_usd, m.estimated_provider_cache_saved_usd
            ));
        }
    }

    if !report.by_route.is_empty() {
        out.push_str("\n#### By Route\n\n");
        out.push_str("| Route | Requests | Spend | Cache Read | Cache Write |\n");
        out.push_str("| :--- | ---: | ---: | ---: | ---: |\n");
        for r in &report.by_route {
            out.push_str(&format!(
                "| `{}` | {} | `${:.4}` | {} | {} |\n",
                r.route,
                r.requests,
                r.cost_usd,
                format_compact_tokens(r.cache_read_tokens),
                format_compact_tokens(r.cache_creation_tokens),
            ));
        }
    }

    if !report.by_day.is_empty() {
        out.push_str("\n#### Daily Breakdown (UTC)\n\n");
        out.push_str("| Date | Requests | Spend | Cache Read | Cache Write |\n");
        out.push_str("| :--- | ---: | ---: | ---: | ---: |\n");
        for d in &report.by_day {
            out.push_str(&format!(
                "| {} | {} | `${:.4}` | {} | {} |\n",
                d.date,
                d.requests,
                d.cost_usd,
                format_compact_tokens(d.cache_read_tokens),
                format_compact_tokens(d.cache_creation_tokens),
            ));
        }
    }

    if !report.cache_miss_causes.is_empty() {
        out.push_str("\n#### Cache Miss Causes\n\n");
        out.push_str("| Cause | Count | Top Divergent Section | What Happened | Fix |\n");
        out.push_str("| :--- | ---: | :--- | :--- | :--- |\n");
        for c in &report.cache_miss_causes {
            let (title, explanation, fix_action) = resolve_cause_copy(c);
            let what_happened = escape_markdown_cell(&format!("**{title}**: {explanation}"));
            let fix_cell = escape_markdown_cell(fix_action);
            out.push_str(&format!(
                "| `{}` | {} | `{}` | {} | {} |\n",
                c.cause,
                c.count,
                c.top_divergent_section.as_deref().unwrap_or("(unknown)"),
                what_happened,
                fix_cell,
            ));
        }
    }

    out.push_str("\n_Note: Savings reflect estimated **provider-native prompt-cache savings** priced from the embedded catalog, not TokenTrimmer gateway fee savings._\n");
    out
}

/// Render machine-readable JSON.
pub fn render_json(report: &ProxyReport) -> anyhow::Result<String> {
    Ok(serde_json::to_string_pretty(report)?)
}

/// Escape text for safe inclusion in HTML / SVG text nodes and quoted attributes.
fn escape_html(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            other => out.push(other),
        }
    }
    out
}

fn render_daily_svg(by_day: &[DaySummary]) -> String {
    if by_day.is_empty() {
        return String::new();
    }

    let count = by_day.len();
    let left_pad: f64 = 62.0;
    let right_pad: f64 = 62.0;
    let top_pad: f64 = 40.0;
    let bottom_pad: f64 = 46.0;
    let plot_h: f64 = 160.0;
    let slot_w: f64 = (720.0 / (count as f64)).clamp(38.0, 96.0);
    let plot_w: f64 = (slot_w * (count as f64)).max(360.0);
    let svg_w: f64 = left_pad + plot_w + right_pad;
    let svg_h: f64 = top_pad + plot_h + bottom_pad;
    let baseline_y: f64 = top_pad + plot_h;

    let max_spend: f64 = by_day
        .iter()
        .map(|d| finite_nonneg(d.cost_usd).unwrap_or(0.0))
        .fold(0.0_f64, f64::max);
    let max_cache_read: u64 = by_day
        .iter()
        .map(|d| d.cache_read_tokens)
        .max()
        .unwrap_or(0);

    let mut svg = String::new();
    let _ = writeln!(
        svg,
        r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {svg_w:.1} {svg_h:.1}" class="daily-chart" role="img" aria-label="Daily spend and provider cache read tokens">"##
    );
    svg.push_str("  <title>Daily Spend (USD) and Provider Cache Read Tokens (UTC)</title>\n");

    // Legend
    let _ = writeln!(
        svg,
        r##"  <g font-family="ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, monospace" font-size="11" fill="#8b949e">"##
    );
    let _ = writeln!(
        svg,
        r##"    <rect x="{left_pad:.1}" y="12" width="10" height="10" rx="2" fill="#58a6ff"/>"##
    );
    let _ = writeln!(
        svg,
        r##"    <text x="{:.1}" y="21">Daily Spend (USD)</text>"##,
        left_pad + 16.0
    );
    let legend2_x = left_pad + 160.0;
    let _ = writeln!(
        svg,
        r##"    <rect x="{legend2_x:.1}" y="12" width="10" height="10" rx="2" fill="#3fb950"/>"##
    );
    let _ = writeln!(
        svg,
        r##"    <text x="{:.1}" y="21">Cache Read Tokens</text>"##,
        legend2_x + 16.0
    );
    svg.push_str("  </g>\n");

    // Horizontal gridlines + left (spend) and right (cache read) axis ticks
    let right_axis_x = left_pad + plot_w;
    for (idx, frac) in [0.0_f64, 0.5_f64, 1.0_f64].iter().enumerate() {
        let y = baseline_y - plot_h * frac;
        let dash = if idx == 0 {
            ""
        } else {
            r#" stroke-dasharray="3 3""#
        };
        let _ = writeln!(
            svg,
            r##"  <line x1="{left_pad:.1}" y1="{y:.1}" x2="{right_axis_x:.1}" y2="{y:.1}" stroke="#242c38" stroke-width="1"{dash}/>"##
        );
        let spend_tick = max_spend * frac;
        let spend_lbl = if max_spend == 0.0 && *frac > 0.0 {
            String::new()
        } else if spend_tick >= 10.0 {
            format!("${spend_tick:.1}")
        } else {
            format!("${spend_tick:.2}")
        };
        if !spend_lbl.is_empty() {
            let _ = writeln!(
                svg,
                r##"  <text x="{:.1}" y="{:.1}" text-anchor="end" font-family="ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, monospace" font-size="10" fill="#58a6ff">{spend_lbl}</text>"##,
                left_pad - 8.0,
                y + 3.5
            );
        }
        let read_tick = ((max_cache_read as f64) * frac).round() as u64;
        let read_lbl = if max_cache_read == 0 && *frac > 0.0 {
            String::new()
        } else {
            format_compact_tokens(read_tick)
        };
        if !read_lbl.is_empty() {
            let _ = writeln!(
                svg,
                r##"  <text x="{:.1}" y="{:.1}" text-anchor="start" font-family="ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, monospace" font-size="10" fill="#3fb950">{read_lbl}</text>"##,
                right_axis_x + 8.0,
                y + 3.5
            );
        }
    }

    // Bars per day
    let step_slot = plot_w / (count as f64);
    let pair_w = (step_slot * 0.64).clamp(16.0, 52.0);
    let bar_gap = 3.0_f64;
    let bar_w = ((pair_w - bar_gap) / 2.0).max(6.0);
    let label_stride = if count > 14 { count.div_ceil(10) } else { 1 };
    let show_bar_values = count <= 10;

    for (i, d) in by_day.iter().enumerate() {
        let center_x = left_pad + step_slot * (i as f64 + 0.5);
        let spend_x = center_x - pair_w / 2.0;
        let read_x = spend_x + bar_w + bar_gap;

        let spend_val = finite_nonneg(d.cost_usd).unwrap_or(0.0);
        let spend_h = if max_spend > 0.0 && spend_val > 0.0 {
            ((spend_val / max_spend) * (plot_h - 8.0)).clamp(2.0, plot_h - 8.0)
        } else {
            0.0
        };
        let spend_y = baseline_y - spend_h;

        let read_h = if max_cache_read > 0 && d.cache_read_tokens > 0 {
            ((d.cache_read_tokens as f64 / max_cache_read as f64) * (plot_h - 8.0))
                .clamp(2.0, plot_h - 8.0)
        } else {
            0.0
        };
        let read_y = baseline_y - read_h;

        let esc_date = escape_html(&d.date);
        let read_compact = format_compact_tokens(d.cache_read_tokens);
        let write_compact = format_compact_tokens(d.cache_creation_tokens);

        if spend_h > 0.0 {
            let _ = writeln!(
                svg,
                r##"  <rect x="{spend_x:.1}" y="{spend_y:.1}" width="{bar_w:.1}" height="{spend_h:.1}" rx="3" fill="#58a6ff"><title>{esc_date}: Spend ${spend_val:.4} ({} reqs)</title></rect>"##,
                d.requests
            );
            if show_bar_values {
                let _ = writeln!(
                    svg,
                    r##"  <text x="{:.1}" y="{:.1}" text-anchor="middle" font-family="ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, monospace" font-size="9" fill="#58a6ff">${spend_val:.2}</text>"##,
                    spend_x + bar_w / 2.0,
                    (spend_y - 4.0).max(top_pad + 4.0)
                );
            }
        }

        if read_h > 0.0 {
            let _ = writeln!(
                svg,
                r##"  <rect x="{read_x:.1}" y="{read_y:.1}" width="{bar_w:.1}" height="{read_h:.1}" rx="3" fill="#3fb950"><title>{esc_date}: Cache read {read_compact} / created {write_compact}</title></rect>"##
            );
            if show_bar_values {
                let _ = writeln!(
                    svg,
                    r##"  <text x="{:.1}" y="{:.1}" text-anchor="middle" font-family="ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, monospace" font-size="9" fill="#3fb950">{read_compact}</text>"##,
                    read_x + bar_w / 2.0,
                    (read_y - 4.0).max(top_pad + 4.0)
                );
            }
        }

        if i % label_stride == 0 || i + 1 == count {
            let short_date = if d.date.len() >= 10 && d.date.as_bytes()[4] == b'-' {
                &d.date[5..10]
            } else {
                d.date.as_str()
            };
            let esc_short = escape_html(short_date);
            let _ = writeln!(
                svg,
                r##"  <text x="{center_x:.1}" y="{:.1}" text-anchor="middle" font-family="ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, monospace" font-size="10" fill="#8b949e"><title>{esc_date}</title>{esc_short}</text>"##,
                baseline_y + 18.0
            );
        }
    }

    svg.push_str("</svg>\n");
    svg
}

/// Render a self-contained, zero-JavaScript, dark Instrument-styled HTML5
/// spend & prompt-cache report suitable for sharing in tickets, Slack, or CI
/// build artifacts.
///
/// Zero external assets, zero `<script>` tags, and full HTML escaping on every
/// model, route, cause, divergent section, and directory path.
#[must_use]
pub fn render_html(report: &ProxyReport) -> String {
    let day_label = if report.days == 1 { "day" } else { "days" };
    let esc_start = escape_html(&report.window_start);
    let esc_end = escape_html(&report.window_end);
    let esc_dir = escape_html(&report.session_log_dir);
    let esc_savings_note = escape_html(&report.provider_cache_savings_note);
    let hit_ratio_text = format_hit_ratio(report.cache_hit_ratio);
    let read_compact = format_compact_tokens(report.cache_read_tokens);
    let write_compact = format_compact_tokens(report.cache_creation_tokens);

    let (status_class, status_text) = if report.total_requests == 0 {
        ("status-idle", "NO DATA".to_string())
    } else if report.thrash_requests > 0 {
        (
            "status-fail",
            format!(
                "{} THRASH EVENT{}",
                report.thrash_requests,
                if report.thrash_requests == 1 { "" } else { "S" }
            ),
        )
    } else if report.cache_hit_ratio.is_some_and(|r| r >= 0.5) {
        ("status-pass", "HEALTHY CACHE".to_string())
    } else if report.cache_hit_ratio.is_some() {
        ("status-warn", "LOW CACHE HIT".to_string())
    } else {
        ("status-idle", "NO CACHE DATA".to_string())
    };

    let thrash_kpi_class = if report.thrash_requests > 0 {
        "kpi kpi-crit"
    } else {
        "kpi kpi-ok"
    };
    let ratio_kpi_class = match report.cache_hit_ratio {
        Some(r) if r >= 0.7 => "kpi kpi-ok",
        Some(r) if r >= 0.35 => "kpi kpi-med",
        Some(_) => "kpi kpi-high",
        None => "kpi",
    };

    let mut body_sections = String::new();

    if report.total_requests == 0 {
        body_sections.push_str(
            r#"    <section>
      <div class="empty-banner">
        <strong>No local <code>tt proxy</code> requests recorded in this window.</strong>
        <p>Start <code>tt proxy</code> and point your coding agent at <code>http://127.0.0.1:31415</code> to capture local spend, prompt-cache hit ratios, and thrash diagnostics.</p>
      </div>
    </section>
"#,
        );
    } else {
        // Daily chart + breakdown
        if !report.by_day.is_empty() {
            let chart_svg = render_daily_svg(&report.by_day);
            let mut day_rows = String::new();
            for d in &report.by_day {
                let esc_date = escape_html(&d.date);
                let _ = writeln!(
                    day_rows,
                    r#"              <tr><td><code>{esc_date}</code></td><td class="num">{}</td><td class="num">${:.4}</td><td class="num">{}</td><td class="num">{}</td></tr>"#,
                    d.requests,
                    d.cost_usd,
                    format_compact_tokens(d.cache_read_tokens),
                    format_compact_tokens(d.cache_creation_tokens),
                );
            }
            let _ = write!(
                body_sections,
                r#"    <section>
      <h2>Daily Spend &amp; Prompt-Cache Reads (UTC)</h2>
      <div class="chart-card">
{chart_svg}      </div>
      <div class="table-wrap table-spaced">
        <table>
          <thead><tr><th>Date (UTC)</th><th class="num">Requests</th><th class="num">Spend</th><th class="num">Cache Read</th><th class="num">Cache Write</th></tr></thead>
          <tbody>
{day_rows}          </tbody>
        </table>
      </div>
    </section>
"#
            );
        }

        // By-Model table
        if !report.by_model.is_empty() {
            let mut model_rows = String::new();
            for m in &report.by_model {
                let esc_model = escape_html(&m.model);
                let _ = writeln!(
                    model_rows,
                    r#"              <tr><td><code>{esc_model}</code></td><td class="num">{}</td><td class="num">${:.4}</td><td class="num">{}</td><td class="num">{}</td><td class="num ok-text">${:.4}</td></tr>"#,
                    m.requests,
                    m.cost_usd,
                    format_compact_tokens(m.cache_read_tokens),
                    format_compact_tokens(m.cache_creation_tokens),
                    m.estimated_provider_cache_saved_usd,
                );
            }
            let _ = write!(
                body_sections,
                r#"    <section>
      <h2>By Model (Sorted by Spend)</h2>
      <div class="table-wrap">
        <table>
          <thead><tr><th>Model</th><th class="num">Requests</th><th class="num">Spend</th><th class="num">Cache Read</th><th class="num">Cache Write</th><th class="num">Est. Provider Cache Saved*</th></tr></thead>
          <tbody>
{model_rows}          </tbody>
        </table>
      </div>
    </section>
"#
            );
        }

        // By-Route table
        if !report.by_route.is_empty() {
            let mut route_rows = String::new();
            for r in &report.by_route {
                let esc_route = escape_html(&r.route);
                let _ = writeln!(
                    route_rows,
                    r#"              <tr><td><code>{esc_route}</code></td><td class="num">{}</td><td class="num">${:.4}</td><td class="num">{}</td><td class="num">{}</td></tr>"#,
                    r.requests,
                    r.cost_usd,
                    format_compact_tokens(r.cache_read_tokens),
                    format_compact_tokens(r.cache_creation_tokens),
                );
            }
            let _ = write!(
                body_sections,
                r#"    <section>
      <h2>By Route</h2>
      <div class="table-wrap">
        <table>
          <thead><tr><th>Route</th><th class="num">Requests</th><th class="num">Spend</th><th class="num">Cache Read</th><th class="num">Cache Write</th></tr></thead>
          <tbody>
{route_rows}          </tbody>
        </table>
      </div>
    </section>
"#
            );
        }

        // Cache Miss & Thrash Causes section
        let mut causes_html = String::new();
        if !report.cache_miss_causes.is_empty() {
            causes_html.push_str(
                r#"      <div class="table-wrap">
        <table>
          <thead><tr><th>Cause</th><th class="num">Count</th><th>Top Divergent Section</th><th>What Happened &amp; Fix</th></tr></thead>
          <tbody>
"#,
            );
            for c in &report.cache_miss_causes {
                let (title, explanation, fix_action) = resolve_cause_copy(c);
                let esc_title = escape_html(title);
                let esc_cause = escape_html(&c.cause);
                let esc_section =
                    escape_html(c.top_divergent_section.as_deref().unwrap_or("(unknown)"));
                let esc_explanation = escape_html(explanation);
                let esc_fix = escape_html(fix_action);
                let _ = writeln!(
                    causes_html,
                    r#"            <tr><td><div class="cause-title">{esc_title}</div><span class="cause-pill">{esc_cause}</span></td><td class="num">{}</td><td><code>{esc_section}</code></td><td class="hint-cell"><div class="cause-explain">{esc_explanation}</div><div class="cause-fix"><strong>Fix:</strong> {esc_fix}</div></td></tr>"#,
                    c.count
                );
            }
            causes_html.push_str("          </tbody>\n        </table>\n      </div>\n");
        } else if report.thrash_requests > 0 {
            let _ = writeln!(
                causes_html,
                r#"      <div class="warn-banner"><strong>{} cache thrash request(s) detected</strong> (&gt;=1024 cache-creation tokens with 0 cache-read tokens), but no prefix-divergence cause labels were logged. Re-run with <code>tt proxy --show-prefix-diff</code> to inspect the exact diverging line.</div>"#,
                report.thrash_requests
            );
        } else {
            causes_html.push_str(
                r#"      <div class="clean-banner"><strong>No cache thrash or miss causes recorded</strong> in this reporting window.</div>"#,
            );
        }

        let _ = write!(
            body_sections,
            r#"    <section>
      <h2>Cache Miss &amp; Thrash Causes</h2>
{causes_html}      <div class="cmd-grid">
        <div class="cmd-card">
          <div class="cmd-title">Static Prompt-Cache Autofix</div>
          <code>tt-inspect . --fix</code>
          <div class="cmd-desc">Detect and autofix volatile system-prompt values, non-deterministic tool ordering, and missing cache breakpoints.</div>
        </div>
        <div class="cmd-card">
          <div class="cmd-title">Live Prefix-Diff Diagnostics</div>
          <code>tt proxy --show-prefix-diff</code>
          <div class="cmd-desc">Display compact, redacted prefix diffs beneath the local HUD whenever prompt-cache thrashing or unexpected misses occur.</div>
        </div>
      </div>
    </section>
"#
        );
    }

    let exec_summary_html = match build_executive_summary(report) {
        Some(summary) => {
            let summary_class =
                if report.thrash_requests > 0 || !report.cache_miss_causes.is_empty() {
                    "exec-summary summary-warn"
                } else if report.cache_hit_ratio.is_some_and(|r| r >= 0.5) {
                    "exec-summary summary-ok"
                } else {
                    "exec-summary summary-neutral"
                };
            let esc_summary = escape_html(&summary);
            format!(
                "    <div class=\"{summary_class}\"><strong>Summary:</strong> {esc_summary}</div>\n\n"
            )
        }
        None => String::new(),
    };

    let mut notes_html = String::new();
    if report.malformed_lines_skipped > 0 {
        let _ = writeln!(
            notes_html,
            r#"      <div class="footer-note">Note: skipped {} malformed JSONL line(s).</div>"#,
            report.malformed_lines_skipped
        );
    }
    if report.truncated_files > 0 {
        let _ = writeln!(
            notes_html,
            r#"      <div class="footer-note">Note: {} session log file(s) exceeded the 10 MiB per-file scan cap and were truncated.</div>"#,
            report.truncated_files
        );
    }

    format!(
        r##"<!DOCTYPE html>
<html lang="en">
<head>
  <meta charset="utf-8">
  <meta name="viewport" content="width=device-width, initial-scale=1">
  <title>TokenTrimmer Proxy Spend &amp; Prompt-Cache Report ({esc_start} .. {esc_end})</title>
  <style>
    :root {{
      --bg: #0b0d10;
      --surface: #12161c;
      --surface-2: #181d25;
      --border: #242c38;
      --fg: #e6edf3;
      --muted: #8b949e;
      --crit: #f85149;
      --high: #f0883e;
      --med: #d29922;
      --low: #58a6ff;
      --ok: #3fb950;
      --mono: ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, "Liberation Mono", monospace;
      --sans: -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, Helvetica, Arial, sans-serif;
    }}
    * {{ box-sizing: border-box; }}
    body {{
      margin: 0;
      padding: 32px 20px 64px;
      background: var(--bg);
      color: var(--fg);
      font-family: var(--sans);
      line-height: 1.5;
    }}
    .wrap {{ max-width: 1120px; margin: 0 auto; }}
    header {{
      display: flex;
      flex-wrap: wrap;
      align-items: center;
      justify-content: space-between;
      gap: 16px;
      padding-bottom: 20px;
      border-bottom: 1px solid var(--border);
      margin-bottom: 24px;
    }}
    .brand h1 {{ margin: 0; font-size: 20px; font-weight: 600; letter-spacing: -0.01em; }}
    .brand p {{ margin: 4px 0 0; color: var(--muted); font-size: 12px; font-family: var(--mono); word-break: break-all; }}
    .status-pill {{
      font-family: var(--mono);
      font-size: 12px;
      font-weight: 700;
      letter-spacing: 0.06em;
      padding: 6px 12px;
      border-radius: 999px;
      border: 1px solid transparent;
    }}
    .status-pass {{ color: var(--ok); background: rgba(63, 185, 80, 0.12); border-color: rgba(63, 185, 80, 0.35); }}
    .status-warn {{ color: var(--med); background: rgba(210, 153, 34, 0.12); border-color: rgba(210, 153, 34, 0.35); }}
    .status-fail {{ color: var(--crit); background: rgba(248, 81, 73, 0.12); border-color: rgba(248, 81, 73, 0.35); }}
    .status-idle {{ color: var(--muted); background: var(--surface-2); border-color: var(--border); }}
    .kpi-grid {{
      display: grid;
      grid-template-columns: repeat(auto-fit, minmax(190px, 1fr));
      gap: 12px;
      margin-bottom: 16px;
    }}
    .kpi {{
      background: var(--surface);
      border: 1px solid var(--border);
      border-radius: 10px;
      padding: 14px 16px;
    }}
    .kpi-label {{ font-size: 11px; text-transform: uppercase; letter-spacing: 0.08em; color: var(--muted); font-family: var(--mono); }}
    .kpi-val {{ font-size: 24px; font-weight: 700; font-family: var(--mono); margin-top: 6px; }}
    .kpi-sub {{ font-size: 11px; color: var(--muted); margin-top: 4px; font-family: var(--mono); }}
    .kpi-low .kpi-val {{ color: var(--low); }}
    .kpi-ok .kpi-val {{ color: var(--ok); }}
    .kpi-med .kpi-val {{ color: var(--med); }}
    .kpi-high .kpi-val {{ color: var(--high); }}
    .kpi-crit .kpi-val {{ color: var(--crit); }}
    .accounting-note {{
      background: var(--surface);
      border: 1px solid var(--border);
      border-left: 3px solid var(--low);
      border-radius: 8px;
      padding: 10px 14px;
      font-size: 12px;
      color: var(--muted);
      margin-bottom: 24px;
    }}
    .accounting-note strong {{ color: var(--fg); }}
    section {{ margin-top: 28px; }}
    h2 {{
      font-size: 13px;
      text-transform: uppercase;
      letter-spacing: 0.08em;
      color: var(--muted);
      font-family: var(--mono);
      margin: 0 0 12px;
    }}
    .chart-card {{
      background: var(--surface);
      border: 1px solid var(--border);
      border-radius: 10px;
      padding: 16px;
      overflow-x: auto;
    }}
    .daily-chart {{ display: block; width: 100%; height: auto; max-height: 280px; }}
    .table-wrap {{
      background: var(--surface);
      border: 1px solid var(--border);
      border-radius: 10px;
      overflow-x: auto;
    }}
    .table-spaced {{ margin-top: 12px; }}
    table {{ width: 100%; border-collapse: collapse; font-size: 13px; }}
    th, td {{ text-align: left; padding: 10px 14px; border-bottom: 1px solid var(--border); vertical-align: top; }}
    th {{
      font-family: var(--mono);
      font-size: 11px;
      text-transform: uppercase;
      letter-spacing: 0.06em;
      color: var(--muted);
      background: var(--surface-2);
    }}
    tbody tr:last-child td {{ border-bottom: none; }}
    code {{ font-family: var(--mono); font-size: 12px; }}
    .num {{ text-align: right; font-family: var(--mono); font-weight: 600; white-space: nowrap; }}
    .ok-text {{ color: var(--ok); }}
    .cause-title {{
      font-weight: 600;
      color: var(--fg);
      margin-bottom: 4px;
    }}
    .cause-pill {{
      display: inline-block;
      font-family: var(--mono);
      font-size: 11px;
      font-weight: 700;
      padding: 2px 8px;
      border-radius: 4px;
      color: var(--high);
      background: rgba(240, 136, 62, 0.14);
    }}
    .hint-cell {{ font-size: 12px; color: var(--muted); }}
    .cause-explain {{ color: var(--fg); margin-bottom: 6px; }}
    .cause-fix {{ color: var(--muted); }}
    .cause-fix strong {{ color: var(--ok); }}
    .exec-summary {{
      background: var(--surface);
      border: 1px solid var(--border);
      border-left: 3px solid var(--low);
      border-radius: 8px;
      padding: 12px 16px;
      font-size: 13px;
      color: var(--fg);
      margin-bottom: 18px;
    }}
    .summary-ok {{ border-left-color: var(--ok); }}
    .summary-warn {{ border-left-color: var(--high); }}
    .summary-neutral {{ border-left-color: var(--low); }}
    .cmd-grid {{
      display: grid;
      grid-template-columns: repeat(auto-fit, minmax(280px, 1fr));
      gap: 12px;
      margin-top: 14px;
    }}
    .cmd-card {{
      background: var(--surface);
      border: 1px solid var(--border);
      border-radius: 10px;
      padding: 14px 16px;
    }}
    .cmd-title {{
      font-family: var(--mono);
      font-size: 11px;
      text-transform: uppercase;
      letter-spacing: 0.06em;
      color: var(--muted);
      margin-bottom: 6px;
    }}
    .cmd-card code {{
      display: inline-block;
      background: var(--surface-2);
      border: 1px solid var(--border);
      border-radius: 6px;
      padding: 4px 8px;
      color: var(--ok);
      font-size: 12px;
      user-select: all;
    }}
    .cmd-desc {{ font-size: 12px; color: var(--muted); margin-top: 8px; }}
    .clean-banner {{
      background: rgba(63, 185, 80, 0.08);
      border: 1px solid rgba(63, 185, 80, 0.35);
      color: var(--fg);
      border-radius: 10px;
      padding: 16px 18px;
      font-size: 13px;
    }}
    .warn-banner {{
      background: rgba(240, 136, 62, 0.10);
      border: 1px solid rgba(240, 136, 62, 0.35);
      color: var(--fg);
      border-radius: 10px;
      padding: 16px 18px;
      font-size: 13px;
    }}
    .empty-banner {{
      background: var(--surface);
      border: 1px solid var(--border);
      border-radius: 10px;
      padding: 20px;
      font-size: 14px;
    }}
    .empty-banner p {{ margin: 8px 0 0; color: var(--muted); font-size: 13px; }}
    footer {{
      margin-top: 36px;
      padding-top: 16px;
      border-top: 1px solid var(--border);
      color: var(--muted);
      font-size: 12px;
      font-family: var(--mono);
    }}
    .footer-note {{ margin-top: 6px; }}
  </style>
</head>
<body>
  <div class="wrap">
    <header>
      <div class="brand">
        <h1>TokenTrimmer Proxy &mdash; Spend &amp; Prompt-Cache Report</h1>
        <p>Last {} {day_label} ({esc_start} .. {esc_end}) &middot; {} log file(s) &middot; {esc_dir}</p>
      </div>
      <div class="status-pill {status_class}">{status_text}</div>
    </header>

{exec_summary_html}    <div class="kpi-grid">
      <div class="kpi kpi-low">
        <div class="kpi-label">Total Spend</div>
        <div class="kpi-val">${:.4}</div>
        <div class="kpi-sub">Local proxy observed spend</div>
      </div>
      <div class="kpi">
        <div class="kpi-label">Requests</div>
        <div class="kpi-val">{}</div>
        <div class="kpi-sub">{} log file(s) scanned</div>
      </div>
      <div class="{ratio_kpi_class}">
        <div class="kpi-label">Cache Hit Ratio</div>
        <div class="kpi-val">{hit_ratio_text}</div>
        <div class="kpi-sub">{read_compact} read / {write_compact} created</div>
      </div>
      <div class="{thrash_kpi_class}">
        <div class="kpi-label">Thrash Events</div>
        <div class="kpi-val">{}</div>
        <div class="kpi-sub">&gt;=1024 created, 0 read</div>
      </div>
      <div class="kpi kpi-ok">
        <div class="kpi-label">Est. Provider Cache Saved*</div>
        <div class="kpi-val">${:.4}</div>
        <div class="kpi-sub">Catalog estimate (provider-native)</div>
      </div>
    </div>

    <div class="accounting-note">
      <strong>Accounting separation:</strong> Catalog-estimated <em>provider-native prompt-cache savings</em> are priced from the embedded catalog and kept explicitly separate from TokenTrimmer gateway fee savings and authoritative upstream provider invoices.
    </div>

{body_sections}    <footer>
      <div>* {esc_savings_note}</div>
{notes_html}      <div class="footer-note">Generated offline by TokenTrimmer CLI (tt proxy report --format html) &middot; zero external dependencies &middot; zero JavaScript</div>
    </footer>
  </div>
</body>
</html>
"##,
        report.days,
        report.log_files_found,
        report.total_cost_usd,
        report.total_requests,
        report.log_files_found,
        report.thrash_requests,
        report.estimated_provider_cache_saved_usd,
    )
}

/// Render `report` in the requested [`ReportFormat`].
pub fn render(report: &ProxyReport, format: ReportFormat) -> anyhow::Result<String> {
    match format {
        ReportFormat::Table => Ok(render_table(report)),
        ReportFormat::Markdown => Ok(render_markdown(report)),
        ReportFormat::Json => render_json(report),
        ReportFormat::Html => Ok(render_html(report)),
    }
}

/// CLI entrypoint for `tt proxy report`, writing either to stdout (`output: None`
/// or `"-"`), or to a file path.
pub fn run_to_output(
    days: u32,
    today: bool,
    format: ReportFormat,
    session_log: Option<PathBuf>,
    output: Option<PathBuf>,
) -> anyhow::Result<()> {
    let dir = session_log.unwrap_or_else(default_session_log_dir);
    let effective_days = resolve_report_days(days, today);
    let report = build_report(
        &dir,
        Utc::now().date_naive(),
        effective_days,
        MAX_LOG_FILE_BYTES,
    );
    let rendered = render(&report, format)?;
    match output {
        Some(path) if path != Path::new("-") => {
            if let Some(parent) = path.parent() {
                if !parent.as_os_str().is_empty() {
                    std::fs::create_dir_all(parent)?;
                }
            }
            std::fs::write(&path, rendered)?;
        }
        _ => {
            print!("{rendered}");
            if !rendered.ends_with('\n') {
                println!();
            }
        }
    }
    Ok(())
}

/// CLI entrypoint for `tt proxy report`.
pub fn run(
    days: u32,
    today: bool,
    format: ReportFormat,
    session_log: Option<PathBuf>,
) -> anyhow::Result<()> {
    run_to_output(days, today, format, session_log, None)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_day_jsonl(dir: &Path, date: &str, lines: &[&str]) {
        std::fs::write(dir.join(format!("{date}.jsonl")), lines.join("\n") + "\n").unwrap();
    }

    #[test]
    fn empty_directory_produces_clean_zero_report_and_renders_all_formats() {
        let dir = tempfile::tempdir().unwrap();
        let today = NaiveDate::from_ymd_opt(2026, 12, 18).unwrap();

        let report = build_report(dir.path(), today, 7, MAX_LOG_FILE_BYTES);
        assert_eq!(report.days, 7);
        assert_eq!(report.window_start, "2026-12-12");
        assert_eq!(report.window_end, "2026-12-18");
        assert_eq!(report.log_files_found, 0);
        assert_eq!(report.total_requests, 0);
        assert_eq!(report.total_cost_usd, 0.0);
        assert!(report.by_day.is_empty());
        assert!(report.by_model.is_empty());
        assert!(report.by_route.is_empty());
        assert_eq!(report.cache_hit_ratio, None);
        assert_eq!(report.thrash_requests, 0);
        assert_eq!(report.estimated_provider_cache_saved_usd, 0.0);
        assert_eq!(report.malformed_lines_skipped, 0);

        let table = render_table(&report);
        assert!(
            table.contains("No local `tt proxy` requests found"),
            "{table}"
        );

        let md = render_markdown(&report);
        assert!(md.contains("No local `tt proxy` requests recorded"), "{md}");

        let json_str = render_json(&report).unwrap();
        let val: serde_json::Value = serde_json::from_str(&json_str).unwrap();
        assert_eq!(val["total_requests"], 0);
        assert_eq!(val["days"], 7);
    }

    #[test]
    fn multi_day_aggregation_malformed_resilience_thrash_and_catalog_pricing() {
        let dir = tempfile::tempdir().unwrap();
        let today = NaiveDate::from_ymd_opt(2026, 12, 18).unwrap();

        // Day 1 (2026-12-17): Claude cache hit + Claude thrash (>=1024 write, 0 read) + malformed line
        write_day_jsonl(
            dir.path(),
            "2026-12-17",
            &[
                r#"{"timestamp":"2026-12-17T10:00:00Z","mode":"bypass","route":"POST /v1/messages","model":"claude-sonnet-4-6","cost_usd":0.10,"provider_cache_read_tokens":10000,"provider_cache_write_tokens":0}"#,
                r#"{"timestamp":"2026-12-17T10:05:00Z","mode":"bypass","route":"POST /v1/messages","model":"claude-sonnet-4-6","cost_usd":0.15,"provider_cache_read_tokens":0,"provider_cache_write_tokens":2048}"#,
                r#"{"timestamp":"2026-12-17T10:06:00Z","mode":"bypass","route":"POST /v1/messages","model":"claude-sonnet-4-6","cost_usd":0.02,"provider_cache_read_tokens":0,"provider_cache_write_tokens":512}"#,
                "corrupted { not json",
                "",
            ],
        );

        // Day 2 (2026-12-18): OpenAI Responses cache hit + Gemini native cache hit + OpenAI chat
        write_day_jsonl(
            dir.path(),
            "2026-12-18",
            &[
                r#"{"timestamp":"2026-12-18T09:00:00Z","mode":"bypass","route":"POST /v1/responses","model":"gpt-5.4","cost_usd":0.40,"provider_cache_read_tokens":20000,"provider_cache_write_tokens":0}"#,
                r#"{"timestamp":"2026-12-18T09:15:00Z","mode":"bypass","route":"POST /v1beta/models","model":"gemini-3.5-flash","cost_usd":0.05,"provider_cache_read_tokens":10000,"provider_cache_write_tokens":0}"#,
                r#"{"timestamp":"2026-12-18T09:30:00Z","mode":"gateway","route":"POST /v1/chat/completions","model":"gpt-5.4","cost_usd":0.10}"#,
            ],
        );

        // Out-of-window log (2026-12-01) must be excluded when days = 7.
        write_day_jsonl(
            dir.path(),
            "2026-12-01",
            &[
                r#"{"timestamp":"2026-12-01T00:00:00Z","mode":"bypass","route":"POST /v1/messages","model":"claude-sonnet-4-6","cost_usd":99.0}"#,
            ],
        );

        let report = build_report(dir.path(), today, 7, MAX_LOG_FILE_BYTES);
        assert_eq!(report.log_files_found, 2);
        assert_eq!(report.total_requests, 6);
        assert_eq!(report.malformed_lines_skipped, 1);
        assert!((report.total_cost_usd - 0.82).abs() < 1e-12);

        // Cache tokens: read = 10_000 + 20_000 + 10_000 = 40_000; write = 2_048 + 512 = 2_560.
        assert_eq!(report.cache_read_tokens, 40_000);
        assert_eq!(report.cache_creation_tokens, 2_560);
        let expected_ratio = 40_000.0 / 42_560.0;
        assert!((report.cache_hit_ratio.unwrap() - expected_ratio).abs() < 1e-12);

        // Only the 2048-write / 0-read line counts as thrash (512 < 1024 does not).
        assert_eq!(report.thrash_requests, 1);

        // Catalog-priced provider-native prompt-cache savings:
        // - claude-sonnet-4-6: 10_000 * (3.00 - 0.30) / 1e6 = 0.0270
        // - gpt-5.4:           20_000 * (2.50 - 0.25) / 1e6 = 0.0450
        // - gemini-3.5-flash:  10_000 * (1.50 - 0.15) / 1e6 = 0.0135
        // Total = 0.0855
        assert!(
            (report.estimated_provider_cache_saved_usd - 0.0855).abs() < 1e-12,
            "got {}",
            report.estimated_provider_cache_saved_usd
        );

        // by_day is chronological ascending (2026-12-17 then 2026-12-18).
        assert_eq!(report.by_day.len(), 2);
        assert_eq!(report.by_day[0].date, "2026-12-17");
        assert_eq!(report.by_day[0].requests, 3);
        assert_eq!(report.by_day[1].date, "2026-12-18");
        assert_eq!(report.by_day[1].requests, 3);

        // by_model is sorted descending by spend: gpt-5.4 ($0.50) > claude-sonnet-4-6 ($0.27) > gemini-3.5-flash ($0.05).
        assert_eq!(report.by_model.len(), 3);
        assert_eq!(report.by_model[0].model, "gpt-5.4");
        assert!((report.by_model[0].cost_usd - 0.50).abs() < 1e-12);
        assert_eq!(report.by_model[1].model, "claude-sonnet-4-6");
        assert!((report.by_model[1].cost_usd - 0.27).abs() < 1e-12);
        assert_eq!(report.by_model[2].model, "gemini-3.5-flash");
        assert!((report.by_model[2].cost_usd - 0.05).abs() < 1e-12);

        // by_route normalizes all 4 routes cleanly.
        let routes: Vec<&str> = report.by_route.iter().map(|r| r.route.as_str()).collect();
        assert_eq!(
            routes,
            vec![
                "/v1/responses",
                "/v1/messages",
                "/v1/chat/completions",
                "/v1beta/models"
            ]
        );

        // Verify all 3 output formats include explicit provider-native prompt-cache savings framing.
        let table = render_table(&report);
        assert!(
            table.contains("Provider-native prompt-cache savings"),
            "{table}"
        );
        assert!(
            table.contains("not TokenTrimmer gateway fee savings"),
            "{table}"
        );
        assert!(table.contains("gpt-5.4"), "{table}");
        assert!(table.contains("/v1beta/models"), "{table}");

        let md = render_markdown(&report);
        assert!(
            md.contains("Estimated Provider-Native Prompt-Cache Savings"),
            "{md}"
        );
        assert!(md.contains("not TokenTrimmer gateway fee savings"), "{md}");
        assert!(md.contains("| `claude-sonnet-4-6` |"), "{md}");
        assert!(md.contains("| `/v1/responses` |"), "{md}");

        let json_str = render_json(&report).unwrap();
        let val: serde_json::Value = serde_json::from_str(&json_str).unwrap();
        assert_eq!(val["total_requests"], 6);
        assert_eq!(val["thrash_requests"], 1);
        assert_eq!(val["cache_read_tokens"], 40_000);
        assert_eq!(val["cache_creation_tokens"], 2_560);
        assert!(val["provider_cache_savings_note"]
            .as_str()
            .unwrap()
            .contains("provider-native prompt-cache savings"));
    }

    #[test]
    fn resolve_report_days_clamps_and_honors_today() {
        assert_eq!(resolve_report_days(7, true), 1);
        assert_eq!(resolve_report_days(30, true), 1);
        assert_eq!(resolve_report_days(0, false), 1);
        assert_eq!(resolve_report_days(1, false), 1);
        assert_eq!(resolve_report_days(7, false), 7);
        assert_eq!(resolve_report_days(30, false), 30);
        assert_eq!(resolve_report_days(999, false), 365);
    }

    #[test]
    fn normalize_route_handles_methods_and_gemini_paths() {
        assert_eq!(normalize_route("POST /v1/messages"), "/v1/messages");
        assert_eq!(normalize_route("POST /v1/responses"), "/v1/responses");
        assert_eq!(
            normalize_route("POST /v1/chat/completions"),
            "/v1/chat/completions"
        );
        assert_eq!(
            normalize_route("POST /v1beta/models/gemini-3.5-flash:streamGenerateContent?alt=sse"),
            "/v1beta/models"
        );
        assert_eq!(normalize_route(""), "(unknown)");
    }

    #[test]
    fn aggregates_and_renders_cache_miss_causes_across_table_markdown_and_json() {
        let dir = tempfile::tempdir().unwrap();
        let today = NaiveDate::from_ymd_opt(2026, 12, 18).unwrap();

        write_day_jsonl(
            dir.path(),
            "2026-12-18",
            &[
                r#"{"timestamp":"2026-12-18T10:00:00Z","mode":"bypass","route":"POST /v1/messages","model":"claude-sonnet-4-6","cost_usd":0.10,"provider_cache_read_tokens":200,"provider_cache_write_tokens":3000,"cache_miss_cause":"system_volatile_line","first_divergent_section":"system"}"#,
                r#"{"timestamp":"2026-12-18T10:01:00Z","mode":"bypass","route":"POST /v1/messages","model":"claude-sonnet-4-6","cost_usd":0.10,"provider_cache_read_tokens":200,"provider_cache_write_tokens":3000,"cache_miss_cause":"system_volatile_line","first_divergent_section":"system"}"#,
                r#"{"timestamp":"2026-12-18T10:02:00Z","mode":"bypass","route":"POST /v1beta/models","model":"gemini-3.5-flash","cost_usd":0.05,"provider_cache_read_tokens":0,"provider_cache_write_tokens":0,"cache_miss_cause":"system_volatile_line","first_divergent_section":"systemInstruction"}"#,
                r#"{"timestamp":"2026-12-18T10:03:00Z","mode":"bypass","route":"POST /v1/messages","model":"claude-sonnet-4-6","cost_usd":0.12,"provider_cache_read_tokens":0,"provider_cache_write_tokens":4000,"cache_miss_cause":"tools_reordered","first_divergent_section":"tools"}"#,
                // Legacy entry with no cache_miss_cause must be handled cleanly.
                r#"{"timestamp":"2026-12-18T10:04:00Z","mode":"bypass","route":"POST /v1/messages","model":"claude-sonnet-4-6","cost_usd":0.03,"provider_cache_read_tokens":8000,"provider_cache_write_tokens":0}"#,
            ],
        );

        let report = build_report(dir.path(), today, 1, MAX_LOG_FILE_BYTES);
        assert_eq!(report.cache_miss_causes.len(), 2);
        assert_eq!(report.cache_miss_causes[0].cause, "system_volatile_line");
        assert_eq!(report.cache_miss_causes[0].count, 3);
        assert_eq!(
            report.cache_miss_causes[0].top_divergent_section.as_deref(),
            Some("system")
        );
        assert_eq!(report.cache_miss_causes[1].cause, "tools_reordered");
        assert_eq!(report.cache_miss_causes[1].count, 1);
        assert_eq!(
            report.cache_miss_causes[1].top_divergent_section.as_deref(),
            Some("tools")
        );

        let table = render_table(&report);
        assert!(table.contains("Cache Miss Causes"), "{table}");
        assert!(table.contains("system_volatile_line"), "{table}");
        assert!(table.contains("tools_reordered"), "{table}");
        assert!(table.contains("Top Divergent Section"), "{table}");

        let md = render_markdown(&report);
        assert!(md.contains("#### Cache Miss Causes"), "{md}");
        assert!(
            md.contains("| `system_volatile_line` | 3 | `system` |"),
            "{md}"
        );
        assert!(md.contains("| `tools_reordered` | 1 | `tools` |"), "{md}");

        let json_str = render_json(&report).unwrap();
        let val: serde_json::Value = serde_json::from_str(&json_str).unwrap();
        let causes = val["cache_miss_causes"].as_array().unwrap();
        assert_eq!(causes.len(), 2);
        assert_eq!(causes[0]["cause"], "system_volatile_line");
        assert_eq!(causes[0]["count"], 3);
        assert_eq!(causes[0]["top_divergent_section"], "system");
        assert_eq!(causes[1]["cause"], "tools_reordered");
        assert_eq!(causes[1]["count"], 1);
        assert_eq!(causes[1]["top_divergent_section"], "tools");
    }

    #[test]
    fn report_format_from_str_parses_html_and_existing_formats() {
        assert_eq!(
            "table".parse::<ReportFormat>().unwrap(),
            ReportFormat::Table
        );
        assert_eq!(
            "markdown".parse::<ReportFormat>().unwrap(),
            ReportFormat::Markdown
        );
        assert_eq!(
            "md".parse::<ReportFormat>().unwrap(),
            ReportFormat::Markdown
        );
        assert_eq!("json".parse::<ReportFormat>().unwrap(), ReportFormat::Json);
        assert_eq!("html".parse::<ReportFormat>().unwrap(), ReportFormat::Html);
        assert_eq!(
            "  HTML ".parse::<ReportFormat>().unwrap(),
            ReportFormat::Html
        );
        assert!("xml".parse::<ReportFormat>().is_err());
    }

    #[test]
    fn html_report_renders_kpis_inline_svg_tables_causes_and_zero_js() {
        let dir = tempfile::tempdir().unwrap();
        let today = NaiveDate::from_ymd_opt(2026, 12, 18).unwrap();

        write_day_jsonl(
            dir.path(),
            "2026-12-17",
            &[
                r#"{"timestamp":"2026-12-17T10:00:00Z","mode":"bypass","route":"POST /v1/messages","model":"claude-sonnet-4-6","cost_usd":0.10,"provider_cache_read_tokens":12000,"provider_cache_write_tokens":0}"#,
                r#"{"timestamp":"2026-12-17T10:05:00Z","mode":"bypass","route":"POST /v1/messages","model":"claude-sonnet-4-6","cost_usd":0.15,"provider_cache_read_tokens":0,"provider_cache_write_tokens":2048,"cache_miss_cause":"system_volatile_line","first_divergent_section":"system"}"#,
            ],
        );
        write_day_jsonl(
            dir.path(),
            "2026-12-18",
            &[
                r#"{"timestamp":"2026-12-18T09:00:00Z","mode":"bypass","route":"POST /v1/responses","model":"gpt-5.4","cost_usd":0.40,"provider_cache_read_tokens":20000,"provider_cache_write_tokens":0}"#,
                r#"{"timestamp":"2026-12-18T09:15:00Z","mode":"bypass","route":"POST /v1beta/models","model":"gemini-3.5-flash","cost_usd":0.05,"provider_cache_read_tokens":8000,"provider_cache_write_tokens":0,"cache_miss_cause":"tools_reordered","first_divergent_section":"tools"}"#,
            ],
        );

        let report = build_report(dir.path(), today, 7, MAX_LOG_FILE_BYTES);
        let html = render(&report, ReportFormat::Html).unwrap();

        assert!(html.starts_with("<!DOCTYPE html>"));
        assert!(html.trim_end().ends_with("</html>"));
        // Strictly zero JavaScript and zero external stylesheet/script links.
        assert!(!html.to_ascii_lowercase().contains("<script"));
        assert!(!html.contains("<link rel="));
        assert!(!html.contains("NaN"));
        assert!(!html.contains("inf"));

        // KPI summary cards & explicit accounting separation.
        assert!(html.contains("Total Spend"));
        assert!(html.contains("$0.7000"));
        assert!(html.contains("Cache Hit Ratio"));
        assert!(html.contains("Thrash Events"));
        assert!(html.contains("1 THRASH EVENT"));
        assert!(html.contains("Est. Provider Cache Saved*"));
        assert!(html.contains("provider-native prompt-cache savings"));
        assert!(html.contains("gateway fee savings"));
        assert!(html.contains("provider invoices"));

        // Inline SVG daily spend & cache-read bar chart.
        assert!(html.contains(r#"<svg xmlns="http://www.w3.org/2000/svg""#));
        assert!(html.contains("</svg>"));
        assert!(html.contains("Daily Spend (USD)"));
        assert!(html.contains("Cache Read Tokens"));
        assert!(html.contains("12-17"));
        assert!(html.contains("12-18"));

        // Model, route, and cache-miss cause tables + remediation hints.
        assert!(html.contains("claude-sonnet-4-6"));
        assert!(html.contains("gpt-5.4"));
        assert!(html.contains("gemini-3.5-flash"));
        assert!(html.contains("/v1/messages"));
        assert!(html.contains("/v1/responses"));
        assert!(html.contains("/v1beta/models"));
        assert!(html.contains("system_volatile_line"));
        assert!(html.contains("tools_reordered"));
        assert!(html.contains("tt-inspect . --fix"));
        assert!(html.contains("tt proxy --show-prefix-diff"));
    }

    #[test]
    fn html_report_escapes_xss_in_model_route_cause_section_and_dir() {
        let report = ProxyReport {
            days: 1,
            window_start: "2026-12-18".to_string(),
            window_end: "2026-12-18".to_string(),
            session_log_dir: r#"/tmp/<script>alert("dir")</script>"#.to_string(),
            log_files_found: 1,
            total_requests: 2,
            total_cost_usd: 0.25,
            by_day: vec![DaySummary {
                date: r#"2026-12-18"'><svg>"#.to_string(),
                requests: 2,
                cost_usd: 0.25,
                cache_read_tokens: 4000,
                cache_creation_tokens: 2048,
            }],
            by_model: vec![ModelSummary {
                model: r#"<script>alert('model')</script>"#.to_string(),
                requests: 2,
                cost_usd: 0.25,
                cache_read_tokens: 4000,
                cache_creation_tokens: 2048,
                estimated_provider_cache_saved_usd: 0.01,
            }],
            by_route: vec![RouteSummary {
                route: r#"/v1/<img src=x onerror="alert(1)">"#.to_string(),
                requests: 2,
                cost_usd: 0.25,
                cache_read_tokens: 4000,
                cache_creation_tokens: 2048,
            }],
            cache_read_tokens: 4000,
            cache_creation_tokens: 2048,
            cache_hit_ratio: Some(4000.0 / 6048.0),
            thrash_requests: 1,
            cache_miss_causes: vec![CacheMissCauseSummary {
                cause: r#"cause<svg/onload=alert(1)>"#.to_string(),
                count: 1,
                top_divergent_section: Some(r#"sys&"'><script>"#.to_string()),
                title: r#"Title<script>alert('t')</script>"#.to_string(),
                explanation: r#"Explain <img src=x onerror="alert(2)">"#.to_string(),
                fix_action: r#"Fix & <svg/onload=alert(3)>"#.to_string(),
            }],
            estimated_provider_cache_saved_usd: 0.01,
            provider_cache_savings_note: PROVIDER_CACHE_SAVINGS_NOTE.to_string(),
            malformed_lines_skipped: 0,
            truncated_files: 0,
        };

        let html = render_html(&report);
        assert!(!html.to_ascii_lowercase().contains("<script"));
        assert!(!html.contains("<img src=x"));
        assert!(!html.contains("<svg/onload"));
        assert!(html.contains("&lt;script&gt;alert(&#39;model&#39;)&lt;/script&gt;"));
        assert!(html.contains("/v1/&lt;img src=x onerror=&quot;alert(1)&quot;&gt;"));
        assert!(html.contains("cause&lt;svg/onload=alert(1)&gt;"));
        assert!(html.contains("sys&amp;&quot;&#39;&gt;&lt;script&gt;"));
        assert!(html.contains("/tmp/&lt;script&gt;alert(&quot;dir&quot;)&lt;/script&gt;"));
        assert!(html.contains("Title&lt;script&gt;alert(&#39;t&#39;)&lt;/script&gt;"));
        assert!(html.contains("Explain &lt;img src=x onerror=&quot;alert(2)&quot;&gt;"));
        assert!(html.contains("Fix &amp; &lt;svg/onload=alert(3)&gt;"));
    }

    #[test]
    fn plain_english_cause_guidance_and_executive_summary_render_across_all_formats() {
        let dir = tempfile::tempdir().unwrap();
        let today = NaiveDate::from_ymd_opt(2026, 12, 18).unwrap();

        write_day_jsonl(
            dir.path(),
            "2026-12-18",
            &[
                r#"{"timestamp":"2026-12-18T10:00:00Z","mode":"bypass","route":"POST /v1/messages","model":"claude-sonnet-4-6","cost_usd":0.10,"provider_cache_read_tokens":200,"provider_cache_write_tokens":3000,"cache_miss_cause":"system_volatile_line","first_divergent_section":"system"}"#,
                r#"{"timestamp":"2026-12-18T10:01:00Z","mode":"bypass","route":"POST /v1/messages","model":"claude-sonnet-4-6","cost_usd":0.12,"provider_cache_read_tokens":0,"provider_cache_write_tokens":4000,"cache_miss_cause":"tools_reordered","first_divergent_section":"tools"}"#,
            ],
        );

        let report = build_report(dir.path(), today, 1, MAX_LOG_FILE_BYTES);
        let sys_guidance = explain_miss_cause("system_volatile_line");
        let tools_guidance = explain_miss_cause("tools_reordered");

        assert_eq!(report.cache_miss_causes[0].title, sys_guidance.title);
        assert_eq!(
            report.cache_miss_causes[0].explanation,
            sys_guidance.plain_english
        );
        assert_eq!(
            report.cache_miss_causes[0].fix_action,
            sys_guidance.fix_action
        );

        // Table renders indented What happened + Fix lines beneath each cause.
        let table = render_table(&report);
        assert!(
            table.contains(&format!(
                "    What happened: {}",
                sys_guidance.plain_english
            )),
            "{table}"
        );
        assert!(
            table.contains(&format!("    Fix: {}", sys_guidance.fix_action)),
            "{table}"
        );
        assert!(
            table.contains(&format!(
                "    What happened: {}",
                tools_guidance.plain_english
            )),
            "{table}"
        );

        // Markdown renders executive summary + expanded What Happened / Fix columns.
        let md = render_markdown(&report);
        assert!(md.contains("> Prompt-cache hit rate was"), "{md}");
        assert!(md.contains("Top waste cause:"), "{md}");
        assert!(
            md.contains("| Cause | Count | Top Divergent Section | What Happened | Fix |"),
            "{md}"
        );
        assert!(md.contains(sys_guidance.title), "{md}");
        assert!(md.contains(sys_guidance.plain_english), "{md}");
        assert!(md.contains(sys_guidance.fix_action), "{md}");

        // HTML renders executive summary + human title + code pill + explanation + fix with zero JS.
        let html = render_html(&report);
        assert!(!html.to_ascii_lowercase().contains("<script"));
        assert!(!html.contains("NaN"));
        assert!(!html.contains("inf"));
        assert!(html.contains("exec-summary summary-warn"), "{html}");
        assert!(html.contains("Top waste cause:"), "{html}");
        assert!(
            html.contains(&format!(
                r#"<div class="cause-title">{}</div>"#,
                escape_html(sys_guidance.title)
            )),
            "{html}"
        );
        assert!(
            html.contains(r#"<span class="cause-pill">system_volatile_line</span>"#),
            "{html}"
        );
        assert!(
            html.contains(&escape_html(sys_guidance.plain_english)),
            "{html}"
        );
        assert!(
            html.contains(&escape_html(sys_guidance.fix_action)),
            "{html}"
        );

        // JSON includes additive title, explanation, and fix_action fields.
        let json_str = render_json(&report).unwrap();
        let val: serde_json::Value = serde_json::from_str(&json_str).unwrap();
        let causes = val["cache_miss_causes"].as_array().unwrap();
        assert_eq!(causes[0]["title"], sys_guidance.title);
        assert_eq!(causes[0]["explanation"], sys_guidance.plain_english);
        assert_eq!(causes[0]["fix_action"], sys_guidance.fix_action);
        assert_eq!(causes[1]["title"], tools_guidance.title);

        // Clean healthy report produces healthy executive summary in Markdown and HTML.
        let clean_dir = tempfile::tempdir().unwrap();
        write_day_jsonl(
            clean_dir.path(),
            "2026-12-18",
            &[
                r#"{"timestamp":"2026-12-18T10:00:00Z","mode":"bypass","route":"POST /v1/messages","model":"claude-sonnet-4-6","cost_usd":0.05,"provider_cache_read_tokens":9000,"provider_cache_write_tokens":500}"#,
            ],
        );
        let clean_report = build_report(clean_dir.path(), today, 1, MAX_LOG_FILE_BYTES);
        let clean_md = render_markdown(&clean_report);
        assert!(
            clean_md.contains("> Prompt caching is healthy at"),
            "{clean_md}"
        );
        let clean_html = render_html(&clean_report);
        assert!(
            clean_html.contains("exec-summary summary-ok"),
            "{clean_html}"
        );
        assert!(
            clean_html.contains("Prompt caching is healthy at"),
            "{clean_html}"
        );
        assert!(!clean_html.contains("inf"));
    }

    #[test]
    fn html_report_handles_empty_session_and_writes_output_file() {
        let dir = tempfile::tempdir().unwrap();
        let today = NaiveDate::from_ymd_opt(2026, 12, 18).unwrap();

        let report = build_report(dir.path(), today, 7, MAX_LOG_FILE_BYTES);
        let html = render_html(&report);

        assert!(html.starts_with("<!DOCTYPE html>"));
        assert!(html.trim_end().ends_with("</html>"));
        assert!(!html.to_ascii_lowercase().contains("<script"));
        assert!(html.contains("NO DATA"));
        assert!(html.contains("No local <code>tt proxy</code> requests recorded"));
        assert!(!html.contains("<svg"));

        let out_file = dir.path().join("nested").join("proxy-report.html");
        run_to_output(
            7,
            false,
            ReportFormat::Html,
            Some(dir.path().to_path_buf()),
            Some(out_file.clone()),
        )
        .unwrap();
        let written = std::fs::read_to_string(&out_file).unwrap();
        assert!(written.starts_with("<!DOCTYPE html>"));
        assert!(written.contains("NO DATA"));
    }
}
