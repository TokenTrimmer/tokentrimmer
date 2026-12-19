//! `tt proxy report` — local coding-agent spend & prompt-cache analytics CLI.
//!
//! Reads bounded daily `YYYY-MM-DD.jsonl` session logs written by `tt proxy`
//! under `~/.tokentrimmer/sessions` (or `--session-log DIR`), aggregates spend,
//! model/route breakdowns, prompt-cache hit ratios, thrash counts, and
//! catalog-priced **provider-native prompt-cache savings** (explicitly distinct
//! from TokenTrimmer gateway fee savings), and renders `table`, `markdown`, or
//! `json`.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufRead, BufReader, ErrorKind, Read};
use std::path::{Path, PathBuf};

use chrono::{Duration as ChronoDuration, NaiveDate, Utc};
use clap::ValueEnum;
use serde::Serialize;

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
            CacheMissCauseSummary {
                cause,
                count: acc.count,
                top_divergent_section,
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
            out.push_str(&format!(
                "  {:<28} {:>8} {:<24}\n",
                c.cause,
                c.count,
                c.top_divergent_section.as_deref().unwrap_or("(unknown)"),
            ));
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
        out.push_str("| Cause | Count | Top Divergent Section |\n");
        out.push_str("| :--- | ---: | :--- |\n");
        for c in &report.cache_miss_causes {
            out.push_str(&format!(
                "| `{}` | {} | `{}` |\n",
                c.cause,
                c.count,
                c.top_divergent_section.as_deref().unwrap_or("(unknown)"),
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

/// Render `report` in the requested [`ReportFormat`].
pub fn render(report: &ProxyReport, format: ReportFormat) -> anyhow::Result<String> {
    match format {
        ReportFormat::Table => Ok(render_table(report)),
        ReportFormat::Markdown => Ok(render_markdown(report)),
        ReportFormat::Json => render_json(report),
    }
}

/// CLI entrypoint for `tt proxy report`.
pub fn run(
    days: u32,
    today: bool,
    format: ReportFormat,
    session_log: Option<PathBuf>,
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
    print!("{rendered}");
    if !rendered.ends_with('\n') {
        println!();
    }
    Ok(())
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
}
