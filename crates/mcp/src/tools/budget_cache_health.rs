//! `get_budget_and_cache_health` — read-only self-regulation diagnostic for
//! coding agents (Claude Code, Cursor, Codex, etc.).
//!
//! Combines two strictly read-only, server-configured data sources:
//! 1. **Gateway spend & monthly budget headroom** via `GET {gateway_base}/v1/spend`
//!    using the server's bound operator key and a tight 3-second timeout.
//!    Degrades cleanly to `configured: false` with an honest `reason` when
//!    unconfigured or unreachable — never fabricates `$0` as real spend.
//! 2. **Local `tt proxy` session logs** from the server-configured
//!    `session_log_dir` (default `~/.tokentrimmer/sessions/`) for the last
//!    `days` UTC dates (`1..=7`, default `1`), capped at 10 MiB per file.
//!
//! Security boundary: callers NEVER supply filesystem paths, gateway URLs, API
//! keys, or `org_id` values — only safe bounded numeric/boolean options
//! (`days`, `session_budget_usd`, `include_gateway`).

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{BufRead, BufReader, ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{Duration as ChronoDuration, NaiveDate, Utc};
use reqwest::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::error::McpError;
use crate::protocol::ToolDef;
use crate::tools::Tool;

const DEFAULT_DAYS: u32 = 1;
const MIN_DAYS: u32 = 1;
const MAX_DAYS: u32 = 7;

/// Per-file byte ceiling when scanning local `tt proxy` JSONL session logs so
/// unexpectedly huge logs cannot OOM the MCP server.
pub const MAX_LOG_FILE_BYTES: u64 = 10 * 1024 * 1024;

/// Tight HTTP timeout for `GET /v1/spend` so a slow or unreachable gateway
/// never stalls a coding agent's diagnostic turn.
pub const DEFAULT_GATEWAY_TIMEOUT: Duration = Duration::from_secs(3);

/// Real spend snapshot returned by the gateway's `GET /v1/spend`.
#[derive(Debug, Clone, PartialEq)]
pub struct GatewaySpendSnapshot {
    pub spent_today_usd: f64,
    pub spend_mtd_usd: f64,
    pub monthly_cap_usd: Option<f64>,
    pub remaining_usd: Option<f64>,
}

/// Outcome of querying the gateway's spend endpoint.
#[derive(Debug, Clone, PartialEq)]
pub enum GatewaySpendOutcome {
    /// Real spend figures retrieved from the gateway.
    Available(GatewaySpendSnapshot),
    /// Gateway is unconfigured, disabled, or unreachable — never fabricated as `$0`.
    Unavailable { reason: String },
}

/// Pluggable seam for fetching gateway spend/headroom so tests can run 100%
/// offline without binding any network sockets.
#[async_trait]
pub trait GatewaySpendClient: Send + Sync {
    async fn fetch_spend(&self) -> GatewaySpendOutcome;
}

/// Default offline client when no gateway credentials are configured.
#[derive(Debug, Default, Clone, Copy)]
pub struct UnconfiguredGatewaySpend;

#[async_trait]
impl GatewaySpendClient for UnconfiguredGatewaySpend {
    async fn fetch_spend(&self) -> GatewaySpendOutcome {
        GatewaySpendOutcome::Unavailable {
            reason: "gateway spend client is not configured (run `tt login` or set TT_API_KEY)"
                .into(),
        }
    }
}

/// Live HTTP client querying `GET {gateway_base}/v1/spend` using the server's
/// bound operator API key and a bounded timeout.
#[derive(Debug, Clone)]
pub struct HttpGatewaySpend {
    pub gateway_base: String,
    pub api_key: String,
    pub http: reqwest::Client,
    pub timeout: Duration,
}

impl HttpGatewaySpend {
    pub fn new(
        gateway_base: impl Into<String>,
        api_key: impl Into<String>,
        http: reqwest::Client,
    ) -> Self {
        Self {
            gateway_base: gateway_base.into(),
            api_key: api_key.into(),
            http,
            timeout: DEFAULT_GATEWAY_TIMEOUT,
        }
    }

    #[must_use]
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }
}

#[derive(Debug, Deserialize)]
struct SpendApiResponse {
    spent_today_usd: f64,
    spend_mtd_usd: f64,
    #[serde(default)]
    monthly_cap_usd: Option<f64>,
    #[serde(default)]
    remaining_usd: Option<f64>,
}

fn finite_nonneg(v: f64) -> Option<f64> {
    (v.is_finite() && v >= 0.0).then_some(if v == 0.0 { 0.0 } else { v })
}

#[async_trait]
impl GatewaySpendClient for HttpGatewaySpend {
    async fn fetch_spend(&self) -> GatewaySpendOutcome {
        let base = self.gateway_base.trim().trim_end_matches('/');
        let key = self.api_key.trim();
        if base.is_empty() || key.is_empty() {
            return GatewaySpendOutcome::Unavailable {
                reason: "gateway URL or API key not configured (run `tt login` or set TT_API_KEY)"
                    .into(),
            };
        }

        let url = format!("{base}/v1/spend");
        let resp = match self
            .http
            .get(&url)
            .bearer_auth(key)
            .timeout(self.timeout)
            .send()
            .await
        {
            Ok(r) => r,
            Err(e) => {
                return GatewaySpendOutcome::Unavailable {
                    reason: format!("gateway unreachable or timed out: {e}"),
                };
            }
        };

        let status = resp.status();
        if !status.is_success() {
            let reason = match status {
                StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
                    format!("gateway rejected operator API key ({status})")
                }
                StatusCode::SERVICE_UNAVAILABLE => {
                    "gateway spend reporting is not enabled on this server (503)".into()
                }
                _ => format!("gateway spend endpoint returned HTTP {status}"),
            };
            return GatewaySpendOutcome::Unavailable { reason };
        }

        let body: SpendApiResponse = match resp.json().await {
            Ok(b) => b,
            Err(e) => {
                return GatewaySpendOutcome::Unavailable {
                    reason: format!("invalid gateway spend JSON response: {e}"),
                };
            }
        };

        let (Some(spent_today_usd), Some(spend_mtd_usd)) = (
            finite_nonneg(body.spent_today_usd),
            finite_nonneg(body.spend_mtd_usd),
        ) else {
            return GatewaySpendOutcome::Unavailable {
                reason: "gateway spend response contained non-finite or negative spend values"
                    .into(),
            };
        };

        let monthly_cap_usd = match body.monthly_cap_usd {
            Some(c) => match finite_nonneg(c) {
                Some(valid) => Some(valid),
                None => {
                    return GatewaySpendOutcome::Unavailable {
                        reason: "gateway spend response contained invalid monthly_cap_usd".into(),
                    };
                }
            },
            None => None,
        };

        let remaining_usd = match body.remaining_usd {
            Some(r) => match finite_nonneg(r) {
                Some(valid) => Some(valid),
                None => {
                    return GatewaySpendOutcome::Unavailable {
                        reason: "gateway spend response contained invalid remaining_usd".into(),
                    };
                }
            },
            None => monthly_cap_usd.map(|cap| (cap - spend_mtd_usd).max(0.0)),
        };

        GatewaySpendOutcome::Available(GatewaySpendSnapshot {
            spent_today_usd,
            spend_mtd_usd,
            monthly_cap_usd,
            remaining_usd,
        })
    }
}

/// Read-only MCP tool returning combined gateway spend headroom and local
/// `tt proxy` session prompt-cache health.
pub struct GetBudgetAndCacheHealthTool {
    session_log_dir: PathBuf,
    gateway: Arc<dyn GatewaySpendClient>,
    max_file_bytes: u64,
    today_override: Option<NaiveDate>,
}

impl GetBudgetAndCacheHealthTool {
    pub fn new(session_log_dir: PathBuf, gateway: Arc<dyn GatewaySpendClient>) -> Self {
        Self {
            session_log_dir,
            gateway,
            max_file_bytes: MAX_LOG_FILE_BYTES,
            today_override: None,
        }
    }

    pub fn local_only(session_log_dir: PathBuf) -> Self {
        Self::new(session_log_dir, Arc::new(UnconfiguredGatewaySpend))
    }

    pub fn with_http_gateway(
        session_log_dir: PathBuf,
        gateway_base: impl Into<String>,
        api_key: impl Into<String>,
        http: reqwest::Client,
    ) -> Self {
        Self::new(
            session_log_dir,
            Arc::new(HttpGatewaySpend::new(gateway_base, api_key, http)),
        )
    }

    #[cfg(test)]
    fn with_today_utc(mut self, today: NaiveDate) -> Self {
        self.today_override = Some(today);
        self
    }

    #[cfg(test)]
    fn with_max_file_bytes(mut self, max_file_bytes: u64) -> Self {
        self.max_file_bytes = max_file_bytes;
        self
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    #[serde(default)]
    days: Option<u32>,
    #[serde(default)]
    session_budget_usd: Option<f64>,
    #[serde(default)]
    include_gateway: Option<bool>,
}

#[derive(Debug, Clone, Serialize)]
pub struct GatewayBudgetHealth {
    pub configured: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub spent_today_usd: Option<f64>,
    pub spend_mtd_usd: Option<f64>,
    pub monthly_cap_usd: Option<f64>,
    pub remaining_usd: Option<f64>,
    pub utilization_pct: Option<f64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct LocalSessionHealth {
    pub days: u32,
    pub dates_checked: Vec<String>,
    pub log_files_found: usize,
    pub requests: u64,
    pub spend_usd: f64,
    pub session_budget_usd: Option<f64>,
    pub remaining_usd: Option<f64>,
    pub utilization_pct: Option<f64>,
    pub l1_l2_cache_hits: u64,
    pub provider_cache_read_tokens: u64,
    pub provider_cache_write_tokens: u64,
    pub provider_cache_saved_usd: f64,
    pub provider_cache_hit_events: u64,
    pub provider_cache_write_events: u64,
    pub provider_cache_thrash_events: u64,
    pub provider_cache_hit_ratio: Option<f64>,
    pub models_seen: Vec<String>,
    pub malformed_lines_skipped: u64,
    pub truncated: bool,
}

/// Aggregated prompt-cache miss / thrash cause read from local `tt proxy`
/// session JSONL logs, paired with a targeted remediation hint so coding agents
/// can self-diagnose why their prefix is thrashing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CacheMissCauseCount {
    pub cause: String,
    pub count: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub top_divergent_section: Option<String>,
    pub remediation_hint: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct BudgetAndCacheHealthOutput {
    pub overall_status: &'static str,
    pub cache_status: &'static str,
    pub gateway: GatewayBudgetHealth,
    pub local_session: LocalSessionHealth,
    pub recent_cache_miss_causes: Vec<CacheMissCauseCount>,
    pub recommendations: Vec<String>,
}

#[derive(Debug, Default, Deserialize)]
struct SessionLogRecord {
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    cost_usd: Option<f64>,
    #[serde(default)]
    cache_layer: Option<String>,
    #[serde(default)]
    provider_cache_read_tokens: Option<u64>,
    #[serde(default)]
    provider_cache_write_tokens: Option<u64>,
    #[serde(default)]
    provider_cache_status: Option<String>,
    #[serde(default)]
    provider_cache_saved_usd: Option<f64>,
    #[serde(default)]
    cache_miss_cause: Option<String>,
    #[serde(default)]
    first_divergent_section: Option<String>,
}

#[derive(Default)]
struct CauseAcc {
    count: u64,
    sections: BTreeMap<String, u64>,
}

fn sanitize_cause(raw: Option<&str>) -> Option<String> {
    let trimmed = raw?.trim();
    if trimmed.is_empty() || trimmed.len() > 64 {
        return None;
    }
    if !trimmed
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
    {
        return None;
    }
    Some(trimmed.to_owned())
}

fn sanitize_section(raw: Option<&str>) -> Option<String> {
    let trimmed = raw?.trim();
    if trimmed.is_empty() || trimmed.len() > 64 {
        return None;
    }
    if !trimmed
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '[' | ']' | '.'))
    {
        return None;
    }
    Some(trimmed.to_owned())
}

/// Targeted remediation hint for each canonical `tt proxy` prefix-diff cause.
fn remediation_hint_for_cause(cause: &str) -> &'static str {
    match cause {
        "tools_reordered" => {
            "Sort tool definitions canonically by name before every request (or call `fix_prompt_cache_payload`) so tool array order never invalidates the cached prefix."
        }
        "tools_mutated" => {
            "Keep tool schemas and descriptions static across turns; avoid dynamically adding, removing, or rewriting tool definitions mid-session."
        }
        "system_volatile_line" => {
            "Move volatile values (timestamps, UUIDs, turn counters, request/session IDs) out of the static system prompt and into the final user message (or run `inspect_prompt_cache` / `tt-inspect --fix`)."
        }
        "cache_control_moved" => {
            "Keep Anthropic `cache_control` breakpoint positions and TTLs pinned on stable prefix boundaries (tools/system/static turns) rather than shifting or changing TTLs between turns."
        }
        "prompt_cache_key_changed" => {
            "Reuse a stable OpenAI `prompt_cache_key` per conversation/session instead of rotating or regenerating the key on each turn."
        }
        "history_head_evicted" => {
            "Avoid sliding-window head eviction of leading conversation turns; preserve early turns intact or compact into a stable prefix boundary."
        }
        "prefix_rewritten" => {
            "Keep leading prompt sections (`cachedContent`, system instructions, and early turns) byte-identical across turns and append new context at the tail."
        }
        "unknown_cold_start" => {
            "Prefix appeared unchanged across turns — the miss likely reflects provider cache TTL expiration (e.g. 5m Anthropic TTL) or cache eviction; consider a 1h TTL or tighter turn cadence."
        }
        _ => {
            "Run `inspect_prompt_cache` or `tt-inspect --fix` to stabilize leading prompt sections and restore prompt-cache hits."
        }
    }
}

/// Canonical provider-cache status vocabulary matching `tt proxy` (`session.rs`).
fn normalize_provider_cache_status(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "hit" => Some("hit"),
        "hit-and-write" => Some("hit-and-write"),
        "write" => Some("write"),
        "thrash" => Some("thrash"),
        _ => None,
    }
}

/// Deterministic fallback status classification matching `tt proxy` (`session.rs`).
fn classify_provider_cache_status(read_tokens: u64, write_tokens: u64) -> Option<&'static str> {
    match (read_tokens, write_tokens) {
        (0, 0) => None,
        (r, 0) if r > 0 => Some("hit"),
        (0, w) if w > 0 => Some("write"),
        (r, w) if r >= w => Some("hit-and-write"),
        _ => Some("thrash"),
    }
}

fn read_local_session_logs(
    dir: &Path,
    today_utc: NaiveDate,
    days: u32,
    session_budget_usd: Option<f64>,
    max_file_bytes: u64,
) -> (LocalSessionHealth, Vec<CacheMissCauseCount>) {
    let mut dates_checked = Vec::with_capacity(days as usize);
    let mut log_files_found: usize = 0;
    let mut requests: u64 = 0;
    let mut spend_usd: f64 = 0.0;
    let mut l1_l2_cache_hits: u64 = 0;
    let mut provider_cache_read_tokens: u64 = 0;
    let mut provider_cache_write_tokens: u64 = 0;
    let mut provider_cache_saved_usd: f64 = 0.0;
    let mut provider_cache_hit_events: u64 = 0;
    let mut provider_cache_write_events: u64 = 0;
    let mut provider_cache_thrash_events: u64 = 0;
    let mut models_seen: BTreeSet<String> = BTreeSet::new();
    let mut cause_map: BTreeMap<String, CauseAcc> = BTreeMap::new();
    let mut malformed_lines_skipped: u64 = 0;
    let mut truncated = false;

    for offset in 0..days {
        let date = today_utc - ChronoDuration::days(i64::from(offset));
        let date_str = date.format("%Y-%m-%d").to_string();
        dates_checked.push(date_str.clone());

        let path = dir.join(format!("{date_str}.jsonl"));
        let file = match File::open(&path) {
            Ok(f) => f,
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            Err(_) => continue,
        };
        if !file.metadata().is_ok_and(|m| m.is_file()) {
            continue;
        }
        log_files_found += 1;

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

            let Ok(rec) = serde_json::from_str::<SessionLogRecord>(trimmed) else {
                malformed_lines_skipped += 1;
                continue;
            };

            requests += 1;
            if let Some(cost) = rec.cost_usd.and_then(finite_nonneg) {
                spend_usd += cost;
            }
            if let Some(layer) = rec.cache_layer.as_deref() {
                let lower = layer.trim().to_ascii_lowercase();
                if matches!(lower.as_str(), "hit-l1" | "hit-l2") {
                    l1_l2_cache_hits += 1;
                }
            }

            let read_tokens = rec.provider_cache_read_tokens.unwrap_or(0);
            let write_tokens = rec.provider_cache_write_tokens.unwrap_or(0);
            provider_cache_read_tokens = provider_cache_read_tokens.saturating_add(read_tokens);
            provider_cache_write_tokens = provider_cache_write_tokens.saturating_add(write_tokens);

            if let Some(saved) = rec.provider_cache_saved_usd.and_then(finite_nonneg) {
                provider_cache_saved_usd += saved;
            }

            if let Some(status) = rec
                .provider_cache_status
                .as_deref()
                .and_then(normalize_provider_cache_status)
                .or_else(|| classify_provider_cache_status(read_tokens, write_tokens))
            {
                match status {
                    "hit" | "hit-and-write" => provider_cache_hit_events += 1,
                    "write" => provider_cache_write_events += 1,
                    "thrash" => provider_cache_thrash_events += 1,
                    _ => {}
                }
            }

            if let Some(model) = rec
                .model
                .as_deref()
                .map(str::trim)
                .filter(|m| !m.is_empty())
            {
                models_seen.insert(model.to_string());
            }

            if let Some(cause) = sanitize_cause(rec.cache_miss_cause.as_deref()) {
                let acc = cause_map.entry(cause).or_default();
                acc.count += 1;
                if let Some(section) = sanitize_section(rec.first_divergent_section.as_deref()) {
                    *acc.sections.entry(section).or_default() += 1;
                }
            }
        }
    }

    let mut recent_cache_miss_causes: Vec<CacheMissCauseCount> = cause_map
        .into_iter()
        .map(|(cause, acc)| {
            let top_divergent_section = acc
                .sections
                .into_iter()
                .max_by(|(sec_a, cnt_a), (sec_b, cnt_b)| {
                    cnt_a.cmp(cnt_b).then_with(|| sec_b.cmp(sec_a))
                })
                .map(|(sec, _)| sec);
            let remediation_hint = remediation_hint_for_cause(&cause).to_owned();
            CacheMissCauseCount {
                cause,
                count: acc.count,
                top_divergent_section,
                remediation_hint,
            }
        })
        .collect();
    recent_cache_miss_causes
        .sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.cause.cmp(&b.cause)));

    let total_cache_tokens = provider_cache_read_tokens.saturating_add(provider_cache_write_tokens);
    let provider_cache_hit_ratio = if total_cache_tokens == 0 {
        None
    } else {
        Some(provider_cache_read_tokens as f64 / total_cache_tokens as f64)
    };

    let (remaining_usd, utilization_pct) = match session_budget_usd {
        Some(budget) => (
            Some((budget - spend_usd).max(0.0)),
            Some((spend_usd / budget * 100.0).max(0.0)),
        ),
        None => (None, None),
    };

    let health = LocalSessionHealth {
        days,
        dates_checked,
        log_files_found,
        requests,
        spend_usd,
        session_budget_usd,
        remaining_usd,
        utilization_pct,
        l1_l2_cache_hits,
        provider_cache_read_tokens,
        provider_cache_write_tokens,
        provider_cache_saved_usd,
        provider_cache_hit_events,
        provider_cache_write_events,
        provider_cache_thrash_events,
        provider_cache_hit_ratio,
        models_seen: models_seen.into_iter().collect(),
        malformed_lines_skipped,
        truncated,
    };

    (health, recent_cache_miss_causes)
}

fn gateway_health_from_outcome(outcome: GatewaySpendOutcome) -> GatewayBudgetHealth {
    match outcome {
        GatewaySpendOutcome::Available(snap) => {
            let remaining_usd = snap.remaining_usd.or_else(|| {
                snap.monthly_cap_usd
                    .map(|cap| (cap - snap.spend_mtd_usd).max(0.0))
            });
            let utilization_pct = snap.monthly_cap_usd.map(|cap| {
                if cap <= 0.0 {
                    if snap.spend_mtd_usd > 0.0 {
                        100.0
                    } else {
                        0.0
                    }
                } else {
                    (snap.spend_mtd_usd / cap * 100.0).max(0.0)
                }
            });
            GatewayBudgetHealth {
                configured: true,
                reason: None,
                spent_today_usd: Some(snap.spent_today_usd),
                spend_mtd_usd: Some(snap.spend_mtd_usd),
                monthly_cap_usd: snap.monthly_cap_usd,
                remaining_usd,
                utilization_pct,
            }
        }
        GatewaySpendOutcome::Unavailable { reason } => GatewayBudgetHealth {
            configured: false,
            reason: Some(reason),
            spent_today_usd: None,
            spend_mtd_usd: None,
            monthly_cap_usd: None,
            remaining_usd: None,
            utilization_pct: None,
        },
    }
}

fn synthesize_status_and_recommendations(
    gateway: &GatewayBudgetHealth,
    local: &LocalSessionHealth,
    recent_cache_miss_causes: &[CacheMissCauseCount],
    include_gateway: bool,
) -> (&'static str, &'static str, Vec<String>) {
    let total_cache_tokens = local
        .provider_cache_read_tokens
        .saturating_add(local.provider_cache_write_tokens);
    let cache_status = if local.provider_cache_thrash_events > 0 {
        "thrashing"
    } else if local.provider_cache_hit_ratio.is_some_and(|r| r >= 0.5) {
        "healthy"
    } else if total_cache_tokens > 0 {
        "warming"
    } else {
        "no_data"
    };

    let max_util = [gateway.utilization_pct, local.utilization_pct]
        .into_iter()
        .flatten()
        .reduce(f64::max);

    let thrash_critical = local.provider_cache_thrash_events >= 3
        && local.provider_cache_hit_ratio.is_none_or(|r| r < 0.3);

    let overall_status = if max_util.is_some_and(|u| u >= 95.0) || thrash_critical {
        "critical"
    } else if max_util.is_some_and(|u| u >= 80.0) || local.provider_cache_thrash_events > 0 {
        "warning"
    } else if gateway.configured || local.requests > 0 {
        "healthy"
    } else {
        "no_data"
    };

    let mut recommendations = Vec::new();

    if let Some(top) = recent_cache_miss_causes.first() {
        let section_suffix = top
            .top_divergent_section
            .as_deref()
            .map(|s| format!(", top divergent section: `{s}`"))
            .unwrap_or_default();
        recommendations.push(format!(
            "Top recent prompt-cache miss cause is `{}` ({}×{section_suffix}): {}",
            top.cause, top.count, top.remediation_hint
        ));
    }

    if local.provider_cache_thrash_events > 0 {
        recommendations.push(format!(
            "Detected {} prompt-cache thrash event(s): run `inspect_prompt_cache` or \
             `tt-inspect --fix` to remove volatile system-prompt values (timestamps, UUIDs, \
             request/session IDs) and canonically sort tool schemas.",
            local.provider_cache_thrash_events
        ));
    } else if cache_status == "warming" {
        recommendations.push(
            "Prompt cache is still warming (cache writes exceed reads so far): keep the static \
             system prompt and tool definitions byte-identical across subsequent turns to realize \
             cached-read discounts."
                .into(),
        );
    }

    if let Some(util) = max_util {
        if util >= 95.0 {
            recommendations.push(format!(
                "Budget utilization is critical ({util:.1}%): pause non-essential turns, confirm \
                 before running expensive tool loops, or switch routine work to a cheaper model \
                 via `find_route_for`."
            ));
        } else if util >= 80.0 {
            recommendations.push(format!(
                "Budget utilization is elevated ({util:.1}%): cap `max_tokens`, summarize older \
                 conversation turns, and route routine subtasks to smaller models."
            ));
        }
    }

    if include_gateway && !gateway.configured {
        if local.requests == 0 {
            recommendations.push(
                "Gateway spend headroom is unavailable and no local `tt proxy` logs were found: \
                 run `tt login` (or set `TT_API_KEY`) for gateway budget visibility and start \
                 `tt proxy` for local session spend and prompt-cache tracking."
                    .into(),
            );
        } else {
            recommendations.push(
                "Gateway spend headroom is unavailable: run `tt login` or set `TT_API_KEY` (and \
                 verify gateway reachability) to include monthly org budget caps."
                    .into(),
            );
        }
    } else if local.requests == 0 {
        recommendations.push(
            "No local `tt proxy` session logs found for the requested UTC window: run your coding \
             agent through `tt proxy` to track per-turn spend and prompt-cache hit/thrash rates."
                .into(),
        );
    }

    (overall_status, cache_status, recommendations)
}

#[async_trait]
impl Tool for GetBudgetAndCacheHealthTool {
    fn def(&self) -> ToolDef {
        ToolDef {
            name: "get_budget_and_cache_health",
            description: "Return a unified read-only diagnostic combining gateway spend & monthly \
                budget headroom (from the server-configured operator key) with local `tt proxy` \
                session spend, prompt-cache hit/write/thrash telemetry, and recent live \
                prefix-diff cache-miss root causes (`recent_cache_miss_causes`). Synthesizes \
                `overall_status`, `cache_status`, and concrete self-regulation recommendations so \
                coding agents can detect cache thrashing or approaching budget ceilings early. \
                Never fabricates $0 spend when the gateway is unconfigured or unreachable.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "days": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 7,
                        "default": 1,
                        "description": "Number of recent UTC dates of local `tt proxy` JSONL session logs to aggregate (1..=7, default 1 for today)."
                    },
                    "session_budget_usd": {
                        "type": "number",
                        "exclusiveMinimum": 0,
                        "description": "Optional target local session spend ceiling in USD used to compute local remaining headroom and utilization percentage."
                    },
                    "include_gateway": {
                        "type": "boolean",
                        "default": true,
                        "description": "Whether to query the gateway `GET /v1/spend` endpoint (default true; set false for an instant local-only check without HTTP)."
                    }
                },
                "additionalProperties": false
            }),
        }
    }

    async fn call(&self, params: Value) -> Result<Value, McpError> {
        let inp: Input =
            serde_json::from_value(params).map_err(|e| McpError::InvalidParams(e.to_string()))?;

        let days = match inp.days {
            None => DEFAULT_DAYS,
            Some(d) if (MIN_DAYS..=MAX_DAYS).contains(&d) => d,
            Some(d) => {
                return Err(McpError::InvalidParams(format!(
                    "days must be an integer between {MIN_DAYS} and {MAX_DAYS} (got {d})"
                )));
            }
        };

        if let Some(budget) = inp.session_budget_usd {
            if !budget.is_finite() || budget <= 0.0 {
                return Err(McpError::InvalidParams(format!(
                    "session_budget_usd must be a finite number greater than 0.0 (got {budget})"
                )));
            }
        }

        let include_gateway = inp.include_gateway.unwrap_or(true);
        let session_budget_usd = inp.session_budget_usd;
        let today_utc = self
            .today_override
            .unwrap_or_else(|| Utc::now().date_naive());
        let dir = self.session_log_dir.clone();
        let max_file_bytes = self.max_file_bytes;

        let local_fut = tokio::task::spawn_blocking(move || {
            read_local_session_logs(&dir, today_utc, days, session_budget_usd, max_file_bytes)
        });

        let gateway_outcome = if include_gateway {
            self.gateway.fetch_spend().await
        } else {
            GatewaySpendOutcome::Unavailable {
                reason: "skipped (include_gateway=false)".into(),
            }
        };

        let (local_session, recent_cache_miss_causes) = local_fut
            .await
            .map_err(|e| McpError::Internal(format!("read session logs task failed: {e}")))?;
        let gateway = gateway_health_from_outcome(gateway_outcome);

        let (overall_status, cache_status, recommendations) = synthesize_status_and_recommendations(
            &gateway,
            &local_session,
            &recent_cache_miss_causes,
            include_gateway,
        );

        let out = BudgetAndCacheHealthOutput {
            overall_status,
            cache_status,
            gateway,
            local_session,
            recent_cache_miss_causes,
            recommendations,
        };

        serde_json::to_value(out).map_err(|e| {
            McpError::Internal(format!("serialize get_budget_and_cache_health output: {e}"))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{methods, JsonRpcRequest};
    use crate::Server;

    struct FakeGatewaySpend {
        outcome: GatewaySpendOutcome,
    }

    #[async_trait]
    impl GatewaySpendClient for FakeGatewaySpend {
        async fn fetch_spend(&self) -> GatewaySpendOutcome {
            self.outcome.clone()
        }
    }

    fn write_jsonl(dir: &Path, date: &str, lines: &[&str]) {
        let content = lines.join("\n") + "\n";
        std::fs::write(dir.join(format!("{date}.jsonl")), content).unwrap();
    }

    #[test]
    fn schema_declares_object_with_additional_properties_false_and_no_path_args() {
        let tool = GetBudgetAndCacheHealthTool::local_only(PathBuf::from("/nonexistent"));
        let def = tool.def();
        assert_eq!(def.name, "get_budget_and_cache_health");
        assert_eq!(def.input_schema["type"], "object");
        assert_eq!(def.input_schema["additionalProperties"], false);
        let props = def.input_schema["properties"].as_object().unwrap();
        assert!(props.contains_key("days"));
        assert!(props.contains_key("session_budget_usd"));
        assert!(props.contains_key("include_gateway"));
        // Security boundary: never expose path/dir/org arguments to callers.
        assert!(!props.contains_key("session_log_dir"));
        assert!(!props.contains_key("path"));
        assert!(!props.contains_key("org_id"));
    }

    #[tokio::test]
    async fn aggregates_multi_day_jsonl_logs_and_ignores_malformed_lines() {
        let dir = tempfile::tempdir().unwrap();
        let today = NaiveDate::from_ymd_opt(2026, 12, 18).unwrap();

        // Day 0 (2026-12-18): 2 valid lines + 1 malformed JSON line + 1 non-object line.
        write_jsonl(
            dir.path(),
            "2026-12-18",
            &[
                r#"{"timestamp":"2026-12-18T10:00:00Z","mode":"gateway","route":"POST /v1/messages","model":"claude-sonnet-4-6","cost_usd":0.40,"cache_layer":"hit-l1","provider_cache_read_tokens":10000,"provider_cache_write_tokens":0,"provider_cache_status":"hit","provider_cache_saved_usd":0.027}"#,
                "{this is broken json",
                r#"["not","an","object"]"#,
                r#"{"timestamp":"2026-12-18T10:01:00Z","mode":"gateway","route":"POST /v1/messages","model":"claude-opus-4-8","cost_usd":0.60,"cache_layer":"miss","provider_cache_read_tokens":4000,"provider_cache_write_tokens":1000,"provider_cache_status":"hit-and-write","provider_cache_saved_usd":0.018}"#,
            ],
        );
        // Day -1 (2026-12-17): 1 write event (inferred without explicit status).
        write_jsonl(
            dir.path(),
            "2026-12-17",
            &[
                r#"{"timestamp":"2026-12-17T09:00:00Z","mode":"gateway","route":"POST /v1/messages","model":"claude-sonnet-4-6","cost_usd":0.50,"cache_layer":"hit-l2","provider_cache_read_tokens":0,"provider_cache_write_tokens":2000,"provider_cache_saved_usd":0.0}"#,
            ],
        );
        // Day -2 (2026-12-16): 1 request with no cache tokens.
        write_jsonl(
            dir.path(),
            "2026-12-16",
            &[
                r#"{"timestamp":"2026-12-16T08:00:00Z","mode":"bypass","route":"POST /v1/chat/completions","model":"gpt-5.4","cost_usd":0.25}"#,
            ],
        );
        // Day -3 (2026-12-15): outside days=3 window; must NOT be included!
        write_jsonl(
            dir.path(),
            "2026-12-15",
            &[
                r#"{"timestamp":"2026-12-15T08:00:00Z","mode":"gateway","route":"POST /v1/messages","model":"should-not-appear","cost_usd":99.0}"#,
            ],
        );

        let tool =
            GetBudgetAndCacheHealthTool::local_only(dir.path().to_path_buf()).with_today_utc(today);

        // Today only (default days=1).
        let out_1d = tool
            .call(json!({ "include_gateway": false }))
            .await
            .unwrap();
        assert_eq!(out_1d["local_session"]["days"], 1);
        assert_eq!(out_1d["local_session"]["log_files_found"], 1);
        assert_eq!(out_1d["local_session"]["requests"], 2);
        assert!((out_1d["local_session"]["spend_usd"].as_f64().unwrap() - 1.00).abs() < 1e-12);
        assert_eq!(out_1d["local_session"]["malformed_lines_skipped"], 2);

        // Multi-day (days=3).
        let out_3d = tool
            .call(json!({ "days": 3, "include_gateway": false }))
            .await
            .unwrap();
        let ls = &out_3d["local_session"];
        assert_eq!(ls["days"], 3);
        assert_eq!(
            ls["dates_checked"],
            json!(["2026-12-18", "2026-12-17", "2026-12-16"])
        );
        assert_eq!(ls["log_files_found"], 3);
        assert_eq!(ls["requests"], 4);
        assert!((ls["spend_usd"].as_f64().unwrap() - 1.75).abs() < 1e-12);
        assert_eq!(ls["l1_l2_cache_hits"], 2);
        assert_eq!(ls["provider_cache_read_tokens"], 14_000);
        assert_eq!(ls["provider_cache_write_tokens"], 3_000);
        assert!((ls["provider_cache_saved_usd"].as_f64().unwrap() - 0.045).abs() < 1e-12);
        assert_eq!(ls["provider_cache_hit_events"], 2);
        assert_eq!(ls["provider_cache_write_events"], 1);
        assert_eq!(ls["provider_cache_thrash_events"], 0);
        let ratio = ls["provider_cache_hit_ratio"].as_f64().unwrap();
        assert!((ratio - (14_000.0 / 17_000.0)).abs() < 1e-12);
        assert_eq!(
            ls["models_seen"],
            json!(["claude-opus-4-8", "claude-sonnet-4-6", "gpt-5.4"])
        );
        assert_eq!(ls["malformed_lines_skipped"], 2);
        assert_eq!(out_3d["cache_status"], "healthy");
        assert_eq!(out_3d["overall_status"], "healthy");
    }

    #[tokio::test]
    async fn computes_session_budget_warning_and_critical_statuses() {
        let dir = tempfile::tempdir().unwrap();
        let today = NaiveDate::from_ymd_opt(2026, 12, 18).unwrap();
        write_jsonl(
            dir.path(),
            "2026-12-18",
            &[
                r#"{"model":"claude-sonnet-4-6","cost_usd":8.50,"provider_cache_read_tokens":8000,"provider_cache_write_tokens":2000,"provider_cache_status":"hit-and-write"}"#,
            ],
        );

        let tool =
            GetBudgetAndCacheHealthTool::local_only(dir.path().to_path_buf()).with_today_utc(today);

        // 8.50 / 10.00 = 85% -> warning.
        let warn = tool
            .call(json!({ "session_budget_usd": 10.0, "include_gateway": false }))
            .await
            .unwrap();
        assert_eq!(warn["overall_status"], "warning");
        assert!((warn["local_session"]["remaining_usd"].as_f64().unwrap() - 1.50).abs() < 1e-12);
        assert!((warn["local_session"]["utilization_pct"].as_f64().unwrap() - 85.0).abs() < 1e-12);
        let recs: Vec<&str> = warn["recommendations"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert!(
            recs.iter().any(|r| r.contains("max_tokens")),
            "expected budget warning recommendation, got {recs:?}"
        );

        // 8.50 / 8.80 = 96.59% -> critical.
        let crit = tool
            .call(json!({ "session_budget_usd": 8.80, "include_gateway": false }))
            .await
            .unwrap();
        assert_eq!(crit["overall_status"], "critical");
        assert!(
            crit["recommendations"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(Value::as_str)
                .any(|r| r.contains("pause non-essential turns")),
            "expected critical recommendation, got {}",
            crit["recommendations"]
        );
    }

    #[tokio::test]
    async fn detects_cache_thrashing_warning_and_critical_and_recommends_remediation() {
        let dir = tempfile::tempdir().unwrap();
        let today = NaiveDate::from_ymd_opt(2026, 12, 18).unwrap();

        // Single thrash event -> warning + cache_status=thrashing.
        write_jsonl(
            dir.path(),
            "2026-12-18",
            &[
                r#"{"model":"claude-sonnet-4-6","cost_usd":0.20,"provider_cache_read_tokens":500,"provider_cache_write_tokens":4000}"#,
            ],
        );
        let tool =
            GetBudgetAndCacheHealthTool::local_only(dir.path().to_path_buf()).with_today_utc(today);
        let out = tool
            .call(json!({ "include_gateway": false }))
            .await
            .unwrap();
        assert_eq!(out["cache_status"], "thrashing");
        assert_eq!(out["overall_status"], "warning");
        assert_eq!(out["local_session"]["provider_cache_thrash_events"], 1);
        let recs: Vec<&str> = out["recommendations"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert!(
            recs.iter()
                .any(|r| r.contains("inspect_prompt_cache") && r.contains("tt-inspect --fix")),
            "expected inspect_prompt_cache / tt-inspect --fix recommendation, got {recs:?}"
        );

        // >= 3 thrash events with hit_ratio < 0.3 -> critical!
        write_jsonl(
            dir.path(),
            "2026-12-18",
            &[
                r#"{"model":"claude-sonnet-4-6","cost_usd":0.20,"provider_cache_read_tokens":200,"provider_cache_write_tokens":4000,"provider_cache_status":"thrash"}"#,
                r#"{"model":"claude-sonnet-4-6","cost_usd":0.20,"provider_cache_read_tokens":200,"provider_cache_write_tokens":4000,"provider_cache_status":"thrash"}"#,
                r#"{"model":"claude-sonnet-4-6","cost_usd":0.20,"provider_cache_read_tokens":200,"provider_cache_write_tokens":4000,"provider_cache_status":"thrash"}"#,
            ],
        );
        let crit = tool
            .call(json!({ "include_gateway": false }))
            .await
            .unwrap();
        assert_eq!(crit["cache_status"], "thrashing");
        assert_eq!(crit["overall_status"], "critical");
        assert_eq!(crit["local_session"]["provider_cache_thrash_events"], 3);
        assert!(
            crit["local_session"]["provider_cache_hit_ratio"]
                .as_f64()
                .unwrap()
                < 0.3
        );
    }

    #[tokio::test]
    async fn combines_mocked_gateway_spend_with_local_session_telemetry() {
        let dir = tempfile::tempdir().unwrap();
        let today = NaiveDate::from_ymd_opt(2026, 12, 18).unwrap();
        write_jsonl(
            dir.path(),
            "2026-12-18",
            &[
                r#"{"model":"claude-sonnet-4-6","cost_usd":0.50,"provider_cache_read_tokens":12000,"provider_cache_write_tokens":1000,"provider_cache_status":"hit-and-write","provider_cache_saved_usd":0.032}"#,
            ],
        );

        let gateway = Arc::new(FakeGatewaySpend {
            outcome: GatewaySpendOutcome::Available(GatewaySpendSnapshot {
                spent_today_usd: 3.25,
                spend_mtd_usd: 42.0,
                monthly_cap_usd: Some(50.0),
                remaining_usd: Some(8.0),
            }),
        });
        let tool = GetBudgetAndCacheHealthTool::new(dir.path().to_path_buf(), gateway)
            .with_today_utc(today);

        let out = tool.call(json!({})).await.unwrap();
        assert_eq!(out["gateway"]["configured"], true);
        assert!(out["gateway"]["reason"].is_null());
        assert!((out["gateway"]["spent_today_usd"].as_f64().unwrap() - 3.25).abs() < 1e-12);
        assert!((out["gateway"]["spend_mtd_usd"].as_f64().unwrap() - 42.0).abs() < 1e-12);
        assert!((out["gateway"]["monthly_cap_usd"].as_f64().unwrap() - 50.0).abs() < 1e-12);
        assert!((out["gateway"]["remaining_usd"].as_f64().unwrap() - 8.0).abs() < 1e-12);
        assert!((out["gateway"]["utilization_pct"].as_f64().unwrap() - 84.0).abs() < 1e-12);
        assert_eq!(out["cache_status"], "healthy");
        // Gateway utilization 84% >= 80% -> warning.
        assert_eq!(out["overall_status"], "warning");
        assert_eq!(out["local_session"]["requests"], 1);
    }

    #[tokio::test]
    async fn unconfigured_or_unreachable_gateway_never_fabricates_zero_and_reports_no_data() {
        let dir = tempfile::tempdir().unwrap();
        let today = NaiveDate::from_ymd_opt(2026, 12, 18).unwrap();

        let unreachable = Arc::new(FakeGatewaySpend {
            outcome: GatewaySpendOutcome::Unavailable {
                reason: "gateway unreachable or timed out: connection refused".into(),
            },
        });
        let tool = GetBudgetAndCacheHealthTool::new(dir.path().to_path_buf(), unreachable)
            .with_today_utc(today);

        let out = tool.call(json!({})).await.unwrap();
        assert_eq!(out["overall_status"], "no_data");
        assert_eq!(out["cache_status"], "no_data");
        assert_eq!(out["gateway"]["configured"], false);
        assert!(out["gateway"]["reason"]
            .as_str()
            .unwrap()
            .contains("unreachable"));
        // Must NEVER fabricate $0 as real gateway spend!
        assert!(out["gateway"]["spent_today_usd"].is_null());
        assert!(out["gateway"]["spend_mtd_usd"].is_null());
        assert!(out["gateway"]["monthly_cap_usd"].is_null());
        assert!(out["gateway"]["remaining_usd"].is_null());
        assert!(
            out["recommendations"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(Value::as_str)
                .any(|r| r.contains("tt login") && r.contains("tt proxy")),
            "expected guidance for unconfigured setup, got {}",
            out["recommendations"]
        );
    }

    #[tokio::test]
    async fn respects_per_file_byte_cap_without_oom() {
        let dir = tempfile::tempdir().unwrap();
        let today = NaiveDate::from_ymd_opt(2026, 12, 18).unwrap();
        let line = r#"{"model":"claude-sonnet-4-6","cost_usd":0.10}"#;
        let lines: Vec<&str> = vec![line; 20];
        write_jsonl(dir.path(), "2026-12-18", &lines);

        // Allow only 200 bytes (~4 lines).
        let tool = GetBudgetAndCacheHealthTool::local_only(dir.path().to_path_buf())
            .with_today_utc(today)
            .with_max_file_bytes(200);
        let out = tool
            .call(json!({ "include_gateway": false }))
            .await
            .unwrap();
        assert_eq!(out["local_session"]["truncated"], true);
        let reqs = out["local_session"]["requests"].as_u64().unwrap();
        assert!((1..20).contains(&reqs), "expected partial scan, got {reqs}");
    }

    #[tokio::test]
    async fn rejects_invalid_days_budget_and_unknown_path_fields() {
        let dir = tempfile::tempdir().unwrap();
        let tool = GetBudgetAndCacheHealthTool::local_only(dir.path().to_path_buf());

        for bad in [
            json!({ "days": 0 }),
            json!({ "days": 8 }),
            json!({ "days": -1 }),
            json!({ "session_budget_usd": 0 }),
            json!({ "session_budget_usd": -1.0 }),
            json!({ "session_log_dir": "/etc" }),
            json!({ "path": "/tmp/evil.jsonl" }),
            json!({ "org_id": "00000000-0000-0000-0000-000000000000" }),
        ] {
            let err = tool
                .call(bad.clone())
                .await
                .expect_err(&format!("expected InvalidParams for {bad}"));
            assert!(
                matches!(err, McpError::InvalidParams(_)),
                "expected InvalidParams for {bad}, got {err:?}"
            );
        }
    }

    #[tokio::test]
    async fn dispatch_tools_list_and_call_end_to_end() {
        let dir = tempfile::tempdir().unwrap();
        let today = Utc::now().date_naive();
        write_jsonl(
            dir.path(),
            &today.format("%Y-%m-%d").to_string(),
            &[
                r#"{"model":"claude-sonnet-4-6","cost_usd":0.25,"provider_cache_read_tokens":5000,"provider_cache_write_tokens":0,"provider_cache_status":"hit","provider_cache_saved_usd":0.0135}"#,
            ],
        );

        let gateway = Arc::new(FakeGatewaySpend {
            outcome: GatewaySpendOutcome::Available(GatewaySpendSnapshot {
                spent_today_usd: 1.0,
                spend_mtd_usd: 5.0,
                monthly_cap_usd: Some(50.0),
                remaining_usd: Some(45.0),
            }),
        });
        let mut server = Server::new();
        server
            .tools
            .register(Box::new(GetBudgetAndCacheHealthTool::new(
                dir.path().to_path_buf(),
                gateway,
            )));

        let list_resp = server
            .dispatch(JsonRpcRequest {
                jsonrpc: "2.0".into(),
                method: methods::TOOLS_LIST.into(),
                params: json!({}),
                id: Some(json!(1)),
            })
            .await;
        let list_val = serde_json::to_value(&list_resp).unwrap();
        let tools = list_val["result"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0]["name"], "get_budget_and_cache_health");
        assert_eq!(tools[0]["inputSchema"]["additionalProperties"], false);

        let call_resp = server
            .dispatch(JsonRpcRequest {
                jsonrpc: "2.0".into(),
                method: methods::TOOLS_CALL.into(),
                params: json!({
                    "name": "get_budget_and_cache_health",
                    "arguments": { "days": 1, "session_budget_usd": 10.0 }
                }),
                id: Some(json!(2)),
            })
            .await;
        let call_val = serde_json::to_value(&call_resp).unwrap();
        assert!(call_val["error"].is_null(), "unexpected error: {call_val}");
        assert_eq!(call_val["result"]["overall_status"], "healthy");
        assert_eq!(call_val["result"]["cache_status"], "healthy");
        assert_eq!(call_val["result"]["gateway"]["configured"], true);
        assert_eq!(call_val["result"]["local_session"]["requests"], 1);
        assert!(call_val["result"]["recommendations"]
            .as_array()
            .unwrap()
            .is_empty());

        // Security hygiene: never leak the local session directory path in tool output.
        let serialized = serde_json::to_string(&call_val).unwrap();
        assert!(
            !serialized.contains(&dir.path().display().to_string()),
            "session_log_dir leaked in output: {serialized}"
        );
    }

    #[tokio::test]
    async fn warming_cache_status_and_empty_http_gateway_config_degrade_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let today = NaiveDate::from_ymd_opt(2026, 12, 18).unwrap();
        write_jsonl(
            dir.path(),
            "2026-12-18",
            &[
                r#"{"model":"claude-sonnet-4-6","cost_usd":0.15,"provider_cache_read_tokens":0,"provider_cache_write_tokens":3000,"provider_cache_status":"write"}"#,
            ],
        );

        let tool = GetBudgetAndCacheHealthTool::with_http_gateway(
            dir.path().to_path_buf(),
            "",
            "",
            reqwest::Client::new(),
        )
        .with_today_utc(today);

        let out = tool.call(json!({})).await.unwrap();
        assert_eq!(out["cache_status"], "warming");
        assert_eq!(out["overall_status"], "healthy");
        assert_eq!(out["gateway"]["configured"], false);
        assert!(out["gateway"]["spent_today_usd"].is_null());
        assert!(out["recommendations"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .any(|r| r.contains("still warming")));
    }

    #[tokio::test]
    async fn surfaces_recent_cache_miss_causes_and_targeted_remediation_hints() {
        let dir = tempfile::tempdir().unwrap();
        let today = NaiveDate::from_ymd_opt(2026, 12, 18).unwrap();

        write_jsonl(
            dir.path(),
            "2026-12-18",
            &[
                r#"{"model":"claude-sonnet-4-6","cost_usd":0.20,"provider_cache_read_tokens":200,"provider_cache_write_tokens":4000,"provider_cache_status":"thrash","cache_miss_cause":"tools_reordered","first_divergent_section":"tools"}"#,
                r#"{"model":"claude-sonnet-4-6","cost_usd":0.20,"provider_cache_read_tokens":200,"provider_cache_write_tokens":4000,"provider_cache_status":"thrash","cache_miss_cause":"tools_reordered","first_divergent_section":"tools"}"#,
                r#"{"model":"gpt-5.4","cost_usd":0.15,"provider_cache_read_tokens":0,"provider_cache_write_tokens":0,"cache_miss_cause":"prompt_cache_key_changed","first_divergent_section":"prompt_cache_key"}"#,
                // Legacy log line without cache_miss_cause remains cleanly supported.
                r#"{"model":"claude-sonnet-4-6","cost_usd":0.05,"provider_cache_read_tokens":8000,"provider_cache_write_tokens":0,"provider_cache_status":"hit"}"#,
            ],
        );

        let tool =
            GetBudgetAndCacheHealthTool::local_only(dir.path().to_path_buf()).with_today_utc(today);
        let out = tool
            .call(json!({ "include_gateway": false }))
            .await
            .unwrap();

        assert_eq!(out["cache_status"], "thrashing");
        let causes = out["recent_cache_miss_causes"].as_array().unwrap();
        assert_eq!(causes.len(), 2);

        assert_eq!(causes[0]["cause"], "tools_reordered");
        assert_eq!(causes[0]["count"], 2);
        assert_eq!(causes[0]["top_divergent_section"], "tools");
        assert!(causes[0]["remediation_hint"]
            .as_str()
            .unwrap()
            .contains("Sort tool definitions canonically"));

        assert_eq!(causes[1]["cause"], "prompt_cache_key_changed");
        assert_eq!(causes[1]["count"], 1);
        assert_eq!(causes[1]["top_divergent_section"], "prompt_cache_key");
        assert!(causes[1]["remediation_hint"]
            .as_str()
            .unwrap()
            .contains("prompt_cache_key"));

        let recs: Vec<&str> = out["recommendations"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert!(
            recs.iter()
                .any(|r| r.contains("tools_reordered") && r.contains("fix_prompt_cache_payload")),
            "expected targeted tools_reordered remediation in recommendations, got {recs:?}"
        );
    }
}
