//! `analyze_agent_loop_cost` — 100% offline multi-turn agent-loop economics
//! simulator backed by TokenTrimmer's embedded `pricing.toml` catalog.
//!
//! Zero network calls, zero API key required. Never fabricates prices for
//! unknown models (returns an explicit structured error with suggested catalog
//! matches). All outputs are explicitly labeled as modeled catalog list-rate
//! estimates.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tt_shared::model_catalog::model_catalog;
use tt_shared::pricing::{
    catalog, CacheWriteTier, Capability, ModelInfo, ModelPricing, PricingCatalog,
};

use crate::error::McpError;
use crate::protocol::ToolDef;
use crate::tools::Tool;

const MAX_TOKENS_PARAM: u64 = 2_000_000;
const MAX_OUTPUT_TOKENS_PARAM: u64 = 200_000;
const MIN_TURNS: u32 = 1;
const MAX_TURNS: u32 = 500;
const DEFAULT_HISTORY_WINDOW_TURNS: u32 = 6;
const DEFAULT_AVG_TURN_GAP_MINUTES: f64 = 0.5;
const MAX_SUGGESTED_MODELS: usize = 5;
const MAX_CHEAPER_SIBLINGS: usize = 3;

/// Explicit honesty disclaimer attached to every simulation output.
pub const ESTIMATE_DISCLAIMER: &str = "Modeled catalog list-rate estimate from TokenTrimmer's \
    embedded pricing.toml snapshot (not measured provider billing or invoice reconciliation). \
    Verify rates against pricing_verified_at and validate model quality on your workload before \
    switching models or setting production budget caps.";

/// Explicit honesty note attached to same-provider sibling recommendations.
pub const SIBLING_NOTE: &str = "Catalog-based same-provider sibling estimate; not measured on \
    your telemetry. Validate task quality before switching models.";

/// 100% offline MCP tool simulating multi-turn agent-loop token growth and USD
/// spend under unbounded history, sliding-window history, and warm/thrashing
/// provider prompt caching.
pub struct AnalyzeAgentLoopCostTool;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CacheMode {
    None,
    #[serde(rename = "5m")]
    FiveMin,
    #[serde(rename = "1h")]
    OneHour,
    #[serde(rename = "24h")]
    TwentyFourHours,
}

impl CacheMode {
    fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::FiveMin => "5m",
            Self::OneHour => "1h",
            Self::TwentyFourHours => "24h",
        }
    }

    fn parse(raw: &str) -> Result<Self, McpError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "none" | "off" => Ok(Self::None),
            "5m" => Ok(Self::FiveMin),
            "1h" => Ok(Self::OneHour),
            "24h" => Ok(Self::TwentyFourHours),
            other => Err(McpError::InvalidParams(format!(
                "invalid cache_mode '{other}' (expected one of: none, 5m, 1h, 24h)"
            ))),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    model: String,
    #[serde(default)]
    provider: Option<String>,
    system_tokens: u64,
    #[serde(default)]
    tool_tokens: Option<u64>,
    avg_turn_input_tokens: u64,
    avg_turn_output_tokens: u64,
    turns: u32,
    #[serde(default)]
    cache_mode: Option<String>,
    #[serde(default)]
    avg_turn_gap_minutes: Option<f64>,
    #[serde(default)]
    history_window_turns: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SimulationAssumptions {
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requested_model: Option<String>,
    pub provider: String,
    pub deprecated: bool,
    pub pricing_verified_at: Option<String>,
    pub pricing_source: Option<String>,
    pub system_tokens: u64,
    pub tool_tokens: u64,
    pub static_prefix_tokens: u64,
    pub avg_turn_input_tokens: u64,
    pub avg_turn_output_tokens: u64,
    pub turns: u32,
    pub cache_mode: String,
    pub effective_cache_ttl_minutes: Option<f64>,
    pub avg_turn_gap_minutes: f64,
    pub history_window_turns: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AppliedRates {
    pub input_per_million: f64,
    pub output_per_million: f64,
    pub cached_input_per_million: Option<f64>,
    pub cache_write_per_million: f64,
    pub prompt_cache_min_tokens: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TurnCostPoint {
    pub turn: u32,
    pub unbounded_input_tokens: u64,
    pub unbounded_turn_usd: f64,
    pub unbounded_cumulative_usd: f64,
    pub sliding_window_input_tokens: u64,
    pub sliding_window_turn_usd: f64,
    pub sliding_window_cumulative_usd: f64,
    pub cached_read_tokens: u64,
    pub cached_write_tokens: u64,
    pub cached_fresh_tokens: u64,
    pub cached_turn_usd: f64,
    pub cached_cumulative_usd: f64,
    pub cache_thrashed: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ScenarioTotals {
    pub unbounded_total_usd: f64,
    pub unbounded_total_input_tokens: u64,
    pub sliding_window_total_usd: f64,
    pub sliding_window_total_input_tokens: u64,
    pub sliding_window_savings_usd: f64,
    pub sliding_window_savings_pct: f64,
    pub cached_total_usd: f64,
    pub cached_total_read_tokens: u64,
    pub cached_total_write_tokens: u64,
    pub cached_savings_vs_unbounded_usd: f64,
    pub cached_savings_vs_unbounded_pct: f64,
    pub cache_expired_between_turns: bool,
    pub thrash_events: u32,
    pub thrash_write_surcharge_usd: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CheaperSameProviderSibling {
    pub provider: String,
    pub model: String,
    pub estimated_unbounded_total_usd: f64,
    pub estimated_sliding_window_total_usd: f64,
    pub estimated_cached_total_usd: f64,
    pub estimated_savings_usd: f64,
    pub estimated_savings_pct: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AnalyzeAgentLoopCostOutput {
    pub estimate_type: String,
    pub estimate_disclaimer: String,
    pub assumptions: SimulationAssumptions,
    pub rates: AppliedRates,
    pub totals: ScenarioTotals,
    pub break_even_turn: Option<u32>,
    pub turn_1_input_tokens: u64,
    pub turn_n_input_tokens: u64,
    pub input_growth_factor: f64,
    pub runaway_warning: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runaway_warning_message: Option<String>,
    pub recommended_budget_usd: f64,
    pub recommended_budget_command: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cheaper_sibling: Option<CheaperSameProviderSibling>,
    pub cheaper_siblings: Vec<CheaperSameProviderSibling>,
    pub cheaper_siblings_note: String,
    pub warnings: Vec<String>,
    pub per_turn: Vec<TurnCostPoint>,
}

fn normalize_zero(v: f64) -> f64 {
    if v == 0.0 {
        0.0
    } else {
        v
    }
}

fn canonical_provider_alias(raw: &str) -> &str {
    match raw {
        "google" | "gemini" => "gemini",
        "anthropic" | "claude" => "anthropic",
        "openai" => "openai",
        "mistral" | "mistralai" => "mistral",
        "groq" => "groq",
        "together" => "together",
        "openrouter" => "openrouter",
        "deepseek" => "deepseek",
        "xai" | "x-ai" | "grok" => "xai",
        "meta" | "meta-llama" | "llama" => "meta",
        "qwen" => "qwen",
        "moonshot" | "moonshotai" | "kimi" => "moonshotai",
        "z-ai" | "zai" | "glm" => "z-ai",
        other => other,
    }
}

fn is_date_suffix(suffix: &str) -> bool {
    let b = suffix.as_bytes();
    if b.len() == 9 && b[0] == b'-' && b[1..].iter().all(u8::is_ascii_digit) {
        return true;
    }
    if b.len() == 11
        && b[0] == b'-'
        && b[1..5].iter().all(u8::is_ascii_digit)
        && b[5] == b'-'
        && b[6..8].iter().all(u8::is_ascii_digit)
        && b[8] == b'-'
        && b[9..11].iter().all(u8::is_ascii_digit)
    {
        return true;
    }
    false
}

fn provider_preference_rank(provider: &str, provider_hint: Option<&str>) -> u8 {
    if let Some(hint) = provider_hint {
        if provider.eq_ignore_ascii_case(hint) {
            return 0;
        }
    }
    match provider {
        "anthropic" | "openai" | "gemini" | "mistral" | "groq" => 1,
        "together" => 2,
        "openrouter" => 3,
        _ => 4,
    }
}

fn resolve_model_in_catalog(
    cat: &PricingCatalog,
    pairs: &[(String, String)],
    raw: &str,
    provider_hint: Option<&str>,
) -> Option<(String, String)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }

    // 1. Exact model-ID match.
    let mut exact: Vec<&(String, String)> = pairs.iter().filter(|(_, m)| m == trimmed).collect();
    if !exact.is_empty() {
        exact.sort_by(|(pa, ma), (pb, mb)| {
            provider_preference_rank(pa, provider_hint)
                .cmp(&provider_preference_rank(pb, provider_hint))
                .then_with(|| pa.cmp(pb))
                .then_with(|| ma.cmp(mb))
        });
        return Some(exact[0].clone());
    }

    // 2. Case-insensitive exact model-ID match.
    let mut ci_exact: Vec<&(String, String)> = pairs
        .iter()
        .filter(|(_, m)| m.eq_ignore_ascii_case(trimmed))
        .collect();
    if !ci_exact.is_empty() {
        ci_exact.sort_by(|(pa, ma), (pb, mb)| {
            provider_preference_rank(pa, provider_hint)
                .cmp(&provider_preference_rank(pb, provider_hint))
                .then_with(|| pa.cmp(pb))
                .then_with(|| ma.cmp(mb))
        });
        return Some(ci_exact[0].clone());
    }

    // 3. Explicit `provider/model` or `provider:model` prefix.
    if let Some((prefix, rest)) = trimmed.split_once('/').or_else(|| trimmed.split_once(':')) {
        let norm_prov = canonical_provider_alias(&prefix.trim().to_ascii_lowercase()).to_string();
        let rest_trimmed = rest.trim();
        if let Some(hit) = pairs.iter().find(|(p, m)| {
            p.eq_ignore_ascii_case(&norm_prov) && m.eq_ignore_ascii_case(rest_trimmed)
        }) {
            return Some(hit.clone());
        }
    }

    // 4. Dated wire-ID suffix match (e.g. `claude-sonnet-4-6-20260501`).
    let lower = trimmed.to_ascii_lowercase();
    let mut dated: Vec<&(String, String)> = pairs
        .iter()
        .filter(|(_, m)| {
            let m_lower = m.to_ascii_lowercase();
            lower.strip_prefix(&m_lower).is_some_and(is_date_suffix)
        })
        .collect();
    if !dated.is_empty() {
        dated.sort_by(|(pa, ma), (pb, mb)| {
            mb.len()
                .cmp(&ma.len())
                .then_with(|| {
                    provider_preference_rank(pa, provider_hint)
                        .cmp(&provider_preference_rank(pb, provider_hint))
                })
                .then_with(|| pa.cmp(pb))
                .then_with(|| ma.cmp(mb))
        });
        let (p, m) = dated[0];
        if cat.latest(p, m).is_some() {
            return Some((p.clone(), m.clone()));
        }
    }

    None
}

fn edit_distance(a: &str, b: &str) -> usize {
    let a_chars: Vec<char> = a.chars().collect();
    let b_chars: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b_chars.len()).collect();
    let mut curr = vec![0usize; b_chars.len() + 1];

    for (i, &ac) in a_chars.iter().enumerate() {
        curr[0] = i + 1;
        for (j, &bc) in b_chars.iter().enumerate() {
            let cost = usize::from(ac != bc);
            curr[j + 1] = (prev[j + 1] + 1).min(curr[j] + 1).min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    prev[b_chars.len()]
}

fn suggest_catalog_models(
    cat: &PricingCatalog,
    pairs: &[(String, String)],
    requested: &str,
    provider_hint: Option<&str>,
) -> Vec<Value> {
    let query_lower = requested.trim().to_ascii_lowercase();
    let query_tokens: Vec<&str> = query_lower
        .split(['-', '_', '/', ':', '.', ' '])
        .filter(|t| !t.is_empty())
        .collect();

    let mut scored: Vec<(i32, usize, u8, &str, &str)> = pairs
        .iter()
        .map(|(provider, model)| {
            let model_lower = model.to_ascii_lowercase();
            let mut score: i32 = 0;
            if let Some(hint) = provider_hint {
                if provider.eq_ignore_ascii_case(hint) {
                    score += 40;
                }
            }
            if !cat.is_deprecated(provider, model) {
                score += 15;
            }
            if model_lower.contains(&query_lower) || query_lower.contains(&model_lower) {
                score += 50;
            }
            for tok in &query_tokens {
                if tok.len() >= 2 && model_lower.contains(tok) {
                    score += 20;
                }
            }
            let dist = edit_distance(&query_lower, &model_lower);
            let prov_rank = provider_preference_rank(provider, provider_hint);
            (score, dist, prov_rank, provider.as_str(), model.as_str())
        })
        .collect();

    scored.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| a.1.cmp(&b.1))
            .then_with(|| a.2.cmp(&b.2))
            .then_with(|| a.3.cmp(b.3))
            .then_with(|| a.4.cmp(b.4))
    });

    scored
        .into_iter()
        .take(MAX_SUGGESTED_MODELS)
        .map(|(_, _, _, provider, model)| {
            json!({
                "provider": provider,
                "model": model,
            })
        })
        .collect()
}

struct SimParams {
    system_tokens: u64,
    tool_tokens: u64,
    avg_turn_input_tokens: u64,
    avg_turn_output_tokens: u64,
    turns: u32,
    cache_mode: CacheMode,
    avg_turn_gap_minutes: f64,
    history_window_turns: u32,
}

struct SimResult {
    effective_ttl_minutes: Option<f64>,
    cache_write_rate_per_million: f64,
    totals: ScenarioTotals,
    break_even_turn: Option<u32>,
    per_turn: Vec<TurnCostPoint>,
    warnings: Vec<String>,
}

fn resolve_cache_write_rate_and_ttl(
    provider: &str,
    pricing: &ModelPricing,
    cache_mode: CacheMode,
) -> (Option<f64>, f64, Option<String>) {
    let r_in = pricing.input_per_million;
    match cache_mode {
        CacheMode::None => (None, r_in, None),
        CacheMode::FiveMin => {
            let write_rate = pricing
                .cache_write_rate_per_million(CacheWriteTier::FiveMin)
                .unwrap_or(r_in);
            (Some(5.0), write_rate, None)
        }
        CacheMode::OneHour => {
            let write_rate = pricing
                .cache_write_rate_per_million(CacheWriteTier::OneHour)
                .unwrap_or(r_in);
            (Some(60.0), write_rate, None)
        }
        CacheMode::TwentyFourHours => {
            if provider == "anthropic" {
                let write_rate = pricing
                    .cache_write_rate_per_million(CacheWriteTier::OneHour)
                    .unwrap_or(r_in);
                (
                    Some(60.0),
                    write_rate,
                    Some(
                        "Anthropic documents up to 1h prompt-cache TTL (not 24h); modeled with 60m TTL and the 1h cache-write tier."
                            .to_string(),
                    ),
                )
            } else {
                let write_rate = pricing
                    .cache_write_rate_per_million(CacheWriteTier::FiveMin)
                    .unwrap_or(r_in);
                (Some(1440.0), write_rate, None)
            }
        }
    }
}

fn simulate_loop(provider: &str, pricing: &ModelPricing, params: &SimParams) -> SimResult {
    let prefix_tokens = params.system_tokens.saturating_add(params.tool_tokens);
    let turn_delta = params
        .avg_turn_input_tokens
        .saturating_add(params.avg_turn_output_tokens);
    let out_tok = params.avg_turn_output_tokens;

    let r_in = pricing.input_per_million;
    let r_out = pricing.output_per_million;
    let r_cached = pricing.cached_input_per_million;
    let min_cache_tokens = pricing.prompt_cache_min_tokens.map(u64::from).unwrap_or(0);

    let (effective_ttl_minutes, r_write, ttl_warning) =
        resolve_cache_write_rate_and_ttl(provider, pricing, params.cache_mode);

    let mut warnings = Vec::new();
    if let Some(w) = ttl_warning {
        warnings.push(w);
    }

    let cache_enabled = params.cache_mode != CacheMode::None && r_cached.is_some();
    if params.cache_mode != CacheMode::None && r_cached.is_none() {
        warnings.push(
            "Selected model has no published cached_input_per_million rate in the embedded catalog; cached trajectory falls back to standard input rates."
                .to_string(),
        );
    }

    let cache_expired_between_turns = cache_enabled
        && effective_ttl_minutes
            .is_some_and(|ttl| params.avg_turn_gap_minutes > ttl && params.turns > 1);

    let mut unbounded_cum = 0.0_f64;
    let mut unbounded_total_in = 0_u64;
    let mut sliding_cum = 0.0_f64;
    let mut sliding_total_in = 0_u64;
    let mut cached_cum = 0.0_f64;
    let mut cached_total_read = 0_u64;
    let mut cached_total_write = 0_u64;
    let mut cached_prefix_tokens = 0_u64;
    let mut thrash_events = 0_u32;
    let mut thrash_write_surcharge_usd = 0.0_f64;
    let mut break_even_turn: Option<u32> = None;
    let mut per_turn = Vec::with_capacity(params.turns as usize);

    for turn in 1..=params.turns {
        let prior_turns = u64::from(turn - 1);
        let unbounded_in = prefix_tokens
            .saturating_add(prior_turns.saturating_mul(turn_delta))
            .saturating_add(params.avg_turn_input_tokens);
        let unbounded_turn_usd =
            normalize_zero(((unbounded_in as f64) * r_in + (out_tok as f64) * r_out) / 1_000_000.0);
        unbounded_cum = normalize_zero(unbounded_cum + unbounded_turn_usd);
        unbounded_total_in = unbounded_total_in.saturating_add(unbounded_in);

        let kept_prior_turns = prior_turns.min(u64::from(params.history_window_turns));
        let sliding_in = prefix_tokens
            .saturating_add(kept_prior_turns.saturating_mul(turn_delta))
            .saturating_add(params.avg_turn_input_tokens);
        let sliding_turn_usd =
            normalize_zero(((sliding_in as f64) * r_in + (out_tok as f64) * r_out) / 1_000_000.0);
        sliding_cum = normalize_zero(sliding_cum + sliding_turn_usd);
        sliding_total_in = sliding_total_in.saturating_add(sliding_in);

        let (read_tok, write_tok, fresh_tok, turn_thrashed) =
            if !cache_enabled || unbounded_in < min_cache_tokens {
                (0, 0, unbounded_in, false)
            } else if cached_prefix_tokens == 0 {
                // Turn 1 (or first turn exceeding prompt_cache_min_tokens): initial cache write.
                cached_prefix_tokens = unbounded_in;
                (0, unbounded_in, 0, false)
            } else if cache_expired_between_turns {
                // Gap exceeded TTL: entire prior prefix expired and must be rewritten at write rate.
                thrash_events += 1;
                let surcharge = ((unbounded_in as f64) * (r_write - r_in).max(0.0)) / 1_000_000.0;
                thrash_write_surcharge_usd = normalize_zero(thrash_write_surcharge_usd + surcharge);
                cached_prefix_tokens = unbounded_in;
                (0, unbounded_in, 0, true)
            } else {
                // Warm cache hit on prior prefix + append-only write of new delta tokens.
                let read = cached_prefix_tokens.min(unbounded_in);
                let write = unbounded_in.saturating_sub(read);
                cached_prefix_tokens = unbounded_in;
                (read, write, 0, false)
            };

        let cached_rate_val = r_cached.unwrap_or(r_in);
        let cached_turn_usd = normalize_zero(
            ((read_tok as f64) * cached_rate_val
                + (write_tok as f64) * r_write
                + (fresh_tok as f64) * r_in
                + (out_tok as f64) * r_out)
                / 1_000_000.0,
        );
        cached_cum = normalize_zero(cached_cum + cached_turn_usd);
        cached_total_read = cached_total_read.saturating_add(read_tok);
        cached_total_write = cached_total_write.saturating_add(write_tok);

        if break_even_turn.is_none() && cached_cum + 1e-12 < unbounded_cum {
            break_even_turn = Some(turn);
        }

        per_turn.push(TurnCostPoint {
            turn,
            unbounded_input_tokens: unbounded_in,
            unbounded_turn_usd,
            unbounded_cumulative_usd: unbounded_cum,
            sliding_window_input_tokens: sliding_in,
            sliding_window_turn_usd: sliding_turn_usd,
            sliding_window_cumulative_usd: sliding_cum,
            cached_read_tokens: read_tok,
            cached_write_tokens: write_tok,
            cached_fresh_tokens: fresh_tok,
            cached_turn_usd,
            cached_cumulative_usd: cached_cum,
            cache_thrashed: turn_thrashed,
        });
    }

    if cache_expired_between_turns {
        let ttl = effective_ttl_minutes.unwrap_or(0.0);
        let mode_str = params.cache_mode.as_str();
        warnings.push(format!(
            "Cache TTL thrash: avg_turn_gap_minutes ({:.1}m) exceeds {mode_str} TTL ({ttl:.0}m), causing {thrash_events} full cache rewrite(s) with ${thrash_write_surcharge_usd:.4} in write surcharges. Upgrade cache_mode (e.g. '1h' or '24h') or disable caching.",
            params.avg_turn_gap_minutes
        ));
    } else if cache_enabled
        && min_cache_tokens > 0
        && per_turn
            .first()
            .is_some_and(|t| t.unbounded_input_tokens < min_cache_tokens)
    {
        warnings.push(format!(
            "Turn-1 prompt ({} tokens) is below prompt_cache_min_tokens ({min_cache_tokens}); provider prompt caching will not activate until context reaches the threshold.",
            per_turn[0].unbounded_input_tokens
        ));
    }

    let sliding_savings_usd = normalize_zero(unbounded_cum - sliding_cum);
    let sliding_savings_pct = if unbounded_cum > 0.0 {
        normalize_zero((sliding_savings_usd / unbounded_cum) * 100.0)
    } else {
        0.0
    };
    let cached_savings_usd = normalize_zero(unbounded_cum - cached_cum);
    let cached_savings_pct = if unbounded_cum > 0.0 {
        normalize_zero((cached_savings_usd / unbounded_cum) * 100.0)
    } else {
        0.0
    };

    SimResult {
        effective_ttl_minutes,
        cache_write_rate_per_million: r_write,
        totals: ScenarioTotals {
            unbounded_total_usd: unbounded_cum,
            unbounded_total_input_tokens: unbounded_total_in,
            sliding_window_total_usd: sliding_cum,
            sliding_window_total_input_tokens: sliding_total_in,
            sliding_window_savings_usd: sliding_savings_usd,
            sliding_window_savings_pct: sliding_savings_pct,
            cached_total_usd: cached_cum,
            cached_total_read_tokens: cached_total_read,
            cached_total_write_tokens: cached_total_write,
            cached_savings_vs_unbounded_usd: cached_savings_usd,
            cached_savings_vs_unbounded_pct: cached_savings_pct,
            cache_expired_between_turns,
            thrash_events,
            thrash_write_surcharge_usd,
        },
        break_even_turn,
        per_turn,
        warnings,
    }
}

struct SiblingSearchTarget<'a> {
    provider: &'a str,
    model: &'a str,
    info: Option<&'a ModelInfo>,
    reference_usd: f64,
    peak_input_tokens: u64,
}

fn find_cheaper_same_provider_siblings(
    cat: &PricingCatalog,
    pairs: &[(String, String)],
    target: &SiblingSearchTarget<'_>,
    params: &SimParams,
) -> Vec<CheaperSameProviderSibling> {
    let mcat = model_catalog();
    let requires_tools = params.tool_tokens > 0
        || target
            .info
            .is_some_and(|i| i.capabilities.contains(&Capability::Tools));

    let mut siblings = Vec::new();
    for (cand_provider, cand_model) in pairs {
        if cand_provider != target.provider || cand_model == target.model {
            continue;
        }
        if cat.is_deprecated(cand_provider, cand_model) {
            continue;
        }
        let Some(cand_pricing) = cat.latest(cand_provider, cand_model) else {
            continue;
        };
        if cand_pricing.output_per_million <= 0.0 {
            continue;
        }
        if let Some(info) = mcat.model_info(cand_provider, cand_model) {
            if info.max_output_tokens == 0
                || info.max_input_tokens < target.peak_input_tokens
                || info.max_output_tokens < params.avg_turn_output_tokens
            {
                continue;
            }
            if requires_tools && !info.capabilities.contains(&Capability::Tools) {
                continue;
            }
        }

        let cand_sim = simulate_loop(cand_provider, &cand_pricing, params);
        let cand_reference_usd = if params.cache_mode == CacheMode::None {
            cand_sim.totals.unbounded_total_usd
        } else {
            cand_sim.totals.cached_total_usd
        };

        if cand_reference_usd + 1e-12 < target.reference_usd {
            let savings_usd = normalize_zero(target.reference_usd - cand_reference_usd);
            let savings_pct = if target.reference_usd > 0.0 {
                normalize_zero((savings_usd / target.reference_usd) * 100.0)
            } else {
                0.0
            };
            siblings.push(CheaperSameProviderSibling {
                provider: cand_provider.clone(),
                model: cand_model.clone(),
                estimated_unbounded_total_usd: cand_sim.totals.unbounded_total_usd,
                estimated_sliding_window_total_usd: cand_sim.totals.sliding_window_total_usd,
                estimated_cached_total_usd: cand_sim.totals.cached_total_usd,
                estimated_savings_usd: savings_usd,
                estimated_savings_pct: savings_pct,
            });
        }
    }

    siblings.sort_by(|a, b| {
        a.estimated_cached_total_usd
            .total_cmp(&b.estimated_cached_total_usd)
            .then_with(|| {
                a.estimated_unbounded_total_usd
                    .total_cmp(&b.estimated_unbounded_total_usd)
            })
            .then_with(|| a.model.cmp(&b.model))
    });
    siblings.truncate(MAX_CHEAPER_SIBLINGS);
    siblings
}

fn recommend_budget_usd(totals: &ScenarioTotals, cache_mode: CacheMode) -> f64 {
    let baseline = if cache_mode == CacheMode::None || totals.cache_expired_between_turns {
        totals.unbounded_total_usd
    } else {
        totals.cached_total_usd
    };
    // Add 25% headroom above the expected trajectory and round up cleanly to cents ($0.05 floor).
    let with_headroom = (baseline * 1.25).max(0.05);
    (with_headroom * 100.0).ceil() / 100.0
}

#[async_trait]
impl Tool for AnalyzeAgentLoopCostTool {
    fn def(&self) -> ToolDef {
        ToolDef {
            name: "analyze_agent_loop_cost",
            description: "100% offline multi-turn agent-loop cost simulator backed by TokenTrimmer's \
                embedded pricing.toml catalog (zero API key, zero network calls). Computes exact \
                turn-by-turn and cumulative USD cost under (a) unbounded quadratic history growth, \
                (b) sliding-window bounded history, and (c) warm provider prompt caching (including \
                TTL expiry thrash surcharges when avg_turn_gap_minutes exceeds the cache TTL). \
                Returns break-even turn, runaway growth warnings (>4x turn-1 input), a recommended \
                `tt proxy run --budget` cap, and cheaper same-provider catalog siblings. Never \
                fabricates prices for unknown models.",
            input_schema: json!({
                "type": "object",
                "required": [
                    "model",
                    "system_tokens",
                    "avg_turn_input_tokens",
                    "avg_turn_output_tokens",
                    "turns"
                ],
                "properties": {
                    "model": {
                        "type": "string",
                        "description": "Model ID from TokenTrimmer's pricing catalog (e.g. 'claude-sonnet-4-6', 'gpt-5.4', 'gemini-3.1-pro'). Unknown models return a structured error with catalog suggestions."
                    },
                    "provider": {
                        "type": "string",
                        "description": "Optional provider hint ('anthropic', 'openai', 'gemini'/'google', etc.) to disambiguate model IDs."
                    },
                    "system_tokens": {
                        "type": "integer",
                        "minimum": 0,
                        "maximum": MAX_TOKENS_PARAM,
                        "description": "Static system prompt token count sent on every turn."
                    },
                    "tool_tokens": {
                        "type": "integer",
                        "minimum": 0,
                        "maximum": MAX_TOKENS_PARAM,
                        "default": 0,
                        "description": "Static tool-schema definition token count sent on every turn (default 0)."
                    },
                    "avg_turn_input_tokens": {
                        "type": "integer",
                        "minimum": 0,
                        "maximum": MAX_TOKENS_PARAM,
                        "description": "Average new user/tool-result input tokens added on each turn."
                    },
                    "avg_turn_output_tokens": {
                        "type": "integer",
                        "minimum": 0,
                        "maximum": MAX_OUTPUT_TOKENS_PARAM,
                        "description": "Average assistant output tokens generated on each turn."
                    },
                    "turns": {
                        "type": "integer",
                        "minimum": MIN_TURNS,
                        "maximum": MAX_TURNS,
                        "description": "Total number of agent loop turns to simulate (1..=500)."
                    },
                    "cache_mode": {
                        "type": "string",
                        "enum": ["none", "5m", "1h", "24h"],
                        "default": "5m",
                        "description": "Provider prompt-cache TTL mode: 'none', '5m' (default), '1h', or '24h'."
                    },
                    "avg_turn_gap_minutes": {
                        "type": "number",
                        "minimum": 0.0,
                        "default": DEFAULT_AVG_TURN_GAP_MINUTES,
                        "description": "Average wall-clock minutes between consecutive turns (default 0.5). Exceeding the cache TTL models full-prefix cache thrashing."
                    },
                    "history_window_turns": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": MAX_TURNS,
                        "default": DEFAULT_HISTORY_WINDOW_TURNS,
                        "description": "Maximum number of prior turns retained in the sliding-window bounded-history comparison (default 6)."
                    }
                },
                "additionalProperties": false
            }),
        }
    }

    async fn call(&self, params: Value) -> Result<Value, McpError> {
        let inp: Input =
            serde_json::from_value(params).map_err(|e| McpError::InvalidParams(e.to_string()))?;

        let trimmed_model = inp.model.trim();
        if trimmed_model.is_empty() {
            return Err(McpError::InvalidParams(
                "model must not be blank".to_string(),
            ));
        }

        let normalized_provider = match inp.provider.as_deref() {
            Some(raw) => {
                let t = raw.trim();
                if t.is_empty() {
                    return Err(McpError::InvalidParams(
                        "provider must not be blank".to_string(),
                    ));
                }
                Some(canonical_provider_alias(&t.to_ascii_lowercase()).to_string())
            }
            None => None,
        };

        let tool_tokens = inp.tool_tokens.unwrap_or(0);
        if inp.system_tokens > MAX_TOKENS_PARAM
            || tool_tokens > MAX_TOKENS_PARAM
            || inp.avg_turn_input_tokens > MAX_TOKENS_PARAM
        {
            return Err(McpError::InvalidParams(format!(
                "token counts must be <= {MAX_TOKENS_PARAM}"
            )));
        }
        if inp.avg_turn_output_tokens > MAX_OUTPUT_TOKENS_PARAM {
            return Err(McpError::InvalidParams(format!(
                "avg_turn_output_tokens must be <= {MAX_OUTPUT_TOKENS_PARAM}"
            )));
        }
        if inp
            .system_tokens
            .saturating_add(tool_tokens)
            .saturating_add(inp.avg_turn_input_tokens)
            == 0
        {
            return Err(McpError::InvalidParams(
                "turn-1 input tokens (system_tokens + tool_tokens + avg_turn_input_tokens) must be >= 1"
                    .to_string(),
            ));
        }
        if !(MIN_TURNS..=MAX_TURNS).contains(&inp.turns) {
            return Err(McpError::InvalidParams(format!(
                "turns must be between {MIN_TURNS} and {MAX_TURNS} (got {})",
                inp.turns
            )));
        }

        let cache_mode = match inp.cache_mode.as_deref() {
            Some(raw) => CacheMode::parse(raw)?,
            None => CacheMode::FiveMin,
        };

        let avg_turn_gap_minutes = inp
            .avg_turn_gap_minutes
            .unwrap_or(DEFAULT_AVG_TURN_GAP_MINUTES);
        if !avg_turn_gap_minutes.is_finite() || avg_turn_gap_minutes < 0.0 {
            return Err(McpError::InvalidParams(format!(
                "avg_turn_gap_minutes must be a finite non-negative number (got {avg_turn_gap_minutes})"
            )));
        }

        let history_window_turns = inp
            .history_window_turns
            .unwrap_or(DEFAULT_HISTORY_WINDOW_TURNS);
        if !(1..=MAX_TURNS).contains(&history_window_turns) {
            return Err(McpError::InvalidParams(format!(
                "history_window_turns must be between 1 and {MAX_TURNS} (got {history_window_turns})"
            )));
        }

        let cat = catalog();
        let mut all_pairs = cat.pairs();
        all_pairs.sort();

        let Some((resolved_provider, resolved_model)) = resolve_model_in_catalog(
            cat,
            &all_pairs,
            trimmed_model,
            normalized_provider.as_deref(),
        ) else {
            let suggestions = suggest_catalog_models(
                cat,
                &all_pairs,
                trimmed_model,
                normalized_provider.as_deref(),
            );
            let err_payload = json!({
                "error": "unknown_model",
                "requested_model": trimmed_model,
                "provider_hint": normalized_provider,
                "message": format!(
                    "unknown model '{trimmed_model}' is not in TokenTrimmer's embedded pricing catalog; refusing to fabricate rates"
                ),
                "suggested_models": suggestions,
            });
            return Err(McpError::InvalidParams(err_payload.to_string()));
        };

        let pricing = cat
            .latest(&resolved_provider, &resolved_model)
            .ok_or_else(|| {
                McpError::Internal(format!(
                    "resolved catalog pair ({resolved_provider}, {resolved_model}) missing pricing row"
                ))
            })?;
        let target_info = model_catalog().model_info(&resolved_provider, &resolved_model);

        let sim_params = SimParams {
            system_tokens: inp.system_tokens,
            tool_tokens,
            avg_turn_input_tokens: inp.avg_turn_input_tokens,
            avg_turn_output_tokens: inp.avg_turn_output_tokens,
            turns: inp.turns,
            cache_mode,
            avg_turn_gap_minutes,
            history_window_turns,
        };

        let mut sim = simulate_loop(&resolved_provider, &pricing, &sim_params);

        let turn_1_input_tokens = sim.per_turn.first().map_or(0, |t| t.unbounded_input_tokens);
        let turn_n_input_tokens = sim.per_turn.last().map_or(0, |t| t.unbounded_input_tokens);
        let input_growth_factor = if turn_1_input_tokens > 0 {
            turn_n_input_tokens as f64 / turn_1_input_tokens as f64
        } else {
            1.0
        };
        let runaway_warning = turn_n_input_tokens > turn_1_input_tokens.saturating_mul(4);
        let runaway_warning_message = if runaway_warning {
            let msg = format!(
                "Runaway quadratic context growth: turn-{} input ({turn_n_input_tokens} tokens) is {input_growth_factor:.1}x turn-1 ({turn_1_input_tokens} tokens). Bounding history to {history_window_turns} turns saves ${:.4} ({:.1}%).",
                inp.turns,
                sim.totals.sliding_window_savings_usd,
                sim.totals.sliding_window_savings_pct,
            );
            sim.warnings.push(msg.clone());
            Some(msg)
        } else {
            None
        };

        if let Some(ref info) = target_info {
            if turn_n_input_tokens > info.max_input_tokens {
                sim.warnings.push(format!(
                    "Unbounded turn-{} input ({turn_n_input_tokens} tokens) exceeds {resolved_model}'s catalog context window ({} tokens).",
                    inp.turns, info.max_input_tokens
                ));
            }
        }

        let target_reference_usd = if cache_mode == CacheMode::None {
            sim.totals.unbounded_total_usd
        } else {
            sim.totals.cached_total_usd
        };

        let sibling_target = SiblingSearchTarget {
            provider: &resolved_provider,
            model: &resolved_model,
            info: target_info.as_ref(),
            reference_usd: target_reference_usd,
            peak_input_tokens: turn_n_input_tokens,
        };
        let cheaper_siblings =
            find_cheaper_same_provider_siblings(cat, &all_pairs, &sibling_target, &sim_params);
        let cheaper_sibling = cheaper_siblings.first().cloned();

        let recommended_budget_usd = recommend_budget_usd(&sim.totals, cache_mode);
        let recommended_budget_command = format!(
            "tt proxy run --budget {recommended_budget_usd:.2} --enforce-budget -- <command>"
        );

        let out = AnalyzeAgentLoopCostOutput {
            estimate_type: "modeled_catalog_list_rate_estimate".to_string(),
            estimate_disclaimer: ESTIMATE_DISCLAIMER.to_string(),
            assumptions: SimulationAssumptions {
                model: resolved_model.clone(),
                requested_model: (trimmed_model != resolved_model)
                    .then(|| trimmed_model.to_string()),
                provider: resolved_provider.clone(),
                deprecated: cat.is_deprecated(&resolved_provider, &resolved_model),
                pricing_verified_at: pricing.verified_at.map(|dt| dt.to_rfc3339()),
                pricing_source: cat
                    .source_for(&resolved_provider, &resolved_model)
                    .map(str::to_string),
                system_tokens: inp.system_tokens,
                tool_tokens,
                static_prefix_tokens: inp.system_tokens.saturating_add(tool_tokens),
                avg_turn_input_tokens: inp.avg_turn_input_tokens,
                avg_turn_output_tokens: inp.avg_turn_output_tokens,
                turns: inp.turns,
                cache_mode: cache_mode.as_str().to_string(),
                effective_cache_ttl_minutes: sim.effective_ttl_minutes,
                avg_turn_gap_minutes,
                history_window_turns,
            },
            rates: AppliedRates {
                input_per_million: pricing.input_per_million,
                output_per_million: pricing.output_per_million,
                cached_input_per_million: pricing.cached_input_per_million,
                cache_write_per_million: sim.cache_write_rate_per_million,
                prompt_cache_min_tokens: pricing.prompt_cache_min_tokens,
            },
            totals: sim.totals,
            break_even_turn: sim.break_even_turn,
            turn_1_input_tokens,
            turn_n_input_tokens,
            input_growth_factor,
            runaway_warning,
            runaway_warning_message,
            recommended_budget_usd,
            recommended_budget_command,
            cheaper_sibling,
            cheaper_siblings,
            cheaper_siblings_note: SIBLING_NOTE.to_string(),
            warnings: sim.warnings,
            per_turn: sim.per_turn,
        };

        serde_json::to_value(out).map_err(|e| McpError::Internal(e.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{AnalyzeAgentLoopCostOutput, AnalyzeAgentLoopCostTool};
    use crate::error::McpError;
    use crate::tools::Tool;

    #[tokio::test]
    async fn analyze_agent_loop_cost_computes_unbounded_sliding_and_warm_cache_with_sibling() {
        let raw = AnalyzeAgentLoopCostTool
            .call(json!({
                "model": "claude-sonnet-4-6",
                "system_tokens": 3000,
                "tool_tokens": 1000,
                "avg_turn_input_tokens": 1500,
                "avg_turn_output_tokens": 1000,
                "turns": 12,
                "cache_mode": "5m",
                "avg_turn_gap_minutes": 0.5,
                "history_window_turns": 4
            }))
            .await
            .unwrap();
        let out: AnalyzeAgentLoopCostOutput = serde_json::from_value(raw).unwrap();

        assert_eq!(out.estimate_type, "modeled_catalog_list_rate_estimate");
        assert!(out
            .estimate_disclaimer
            .contains("Modeled catalog list-rate estimate"));
        assert_eq!(out.assumptions.provider, "anthropic");
        assert_eq!(out.assumptions.model, "claude-sonnet-4-6");
        assert_eq!(out.per_turn.len(), 12);

        // Turn-1 input = 3000 + 1000 + 1500 = 5500.
        // Turn-12 input = 5500 + 11 * (1500 + 1000) = 33000 (6.0x turn-1 -> runaway warning!).
        assert_eq!(out.turn_1_input_tokens, 5_500);
        assert_eq!(out.turn_n_input_tokens, 33_000);
        assert!((out.input_growth_factor - 6.0).abs() < 1e-9);
        assert!(out.runaway_warning);
        assert!(out
            .runaway_warning_message
            .as_deref()
            .is_some_and(|m| m.contains("6.0x")));

        // Warm caching and sliding window both save materially vs unbounded quadratic growth.
        assert!(!out.totals.cache_expired_between_turns);
        assert_eq!(out.totals.thrash_events, 0);
        assert!(out.totals.cached_total_usd < out.totals.unbounded_total_usd);
        assert!(out.totals.sliding_window_total_usd < out.totals.unbounded_total_usd);
        assert_eq!(out.break_even_turn, Some(2));
        assert!(out.recommended_budget_usd >= 0.05);
        assert!(out
            .recommended_budget_command
            .contains("tt proxy run --budget"));

        // Must suggest a cheaper sibling from the SAME provider (anthropic, e.g. claude-haiku-*).
        let sibling = out
            .cheaper_sibling
            .as_ref()
            .expect("claude-sonnet-4-6 must have a cheaper anthropic sibling");
        assert_eq!(sibling.provider, "anthropic");
        assert_ne!(sibling.model, "claude-sonnet-4-6");
        assert!(sibling.estimated_cached_total_usd < out.totals.cached_total_usd);
        assert!(sibling.estimated_savings_pct > 0.0);
    }

    #[tokio::test]
    async fn analyze_agent_loop_cost_models_ttl_expiry_thrash_surcharge_and_1h_recovery() {
        // 10-minute gap exceeds 5m TTL -> every turn after turn 1 thrashes with 1.25x write surcharge!
        let thrash_raw = AnalyzeAgentLoopCostTool
            .call(json!({
                "model": "claude-sonnet-4-6",
                "system_tokens": 4000,
                "tool_tokens": 1000,
                "avg_turn_input_tokens": 500,
                "avg_turn_output_tokens": 500,
                "turns": 6,
                "cache_mode": "5m",
                "avg_turn_gap_minutes": 10.0
            }))
            .await
            .unwrap();
        let thrash: AnalyzeAgentLoopCostOutput = serde_json::from_value(thrash_raw).unwrap();
        assert!(thrash.totals.cache_expired_between_turns);
        assert_eq!(thrash.totals.thrash_events, 5);
        assert!(thrash.totals.thrash_write_surcharge_usd > 0.0);
        assert!(
            thrash.totals.cached_total_usd > thrash.totals.unbounded_total_usd,
            "expired 5m cache on Anthropic must honestly cost MORE than uncached due to 1.25x writes"
        );
        assert_eq!(thrash.break_even_turn, None);
        assert!(thrash
            .warnings
            .iter()
            .any(|w| w.contains("Cache TTL thrash")));
        assert!(!thrash.per_turn[0].cache_thrashed);
        assert!(thrash.per_turn[1].cache_thrashed);

        // Switching the same 10-minute-gap workload to 1h TTL keeps cache warm and saves money!
        let warm_1h_raw = AnalyzeAgentLoopCostTool
            .call(json!({
                "model": "claude-sonnet-4-6",
                "system_tokens": 4000,
                "tool_tokens": 1000,
                "avg_turn_input_tokens": 500,
                "avg_turn_output_tokens": 500,
                "turns": 6,
                "cache_mode": "1h",
                "avg_turn_gap_minutes": 10.0
            }))
            .await
            .unwrap();
        let warm_1h: AnalyzeAgentLoopCostOutput = serde_json::from_value(warm_1h_raw).unwrap();
        assert!(!warm_1h.totals.cache_expired_between_turns);
        assert_eq!(warm_1h.totals.thrash_events, 0);
        assert!(warm_1h.totals.cached_total_usd < warm_1h.totals.unbounded_total_usd);
        assert!(warm_1h.break_even_turn.is_some());
        assert!(warm_1h.rates.cache_write_per_million > warm_1h.rates.input_per_million);
    }

    #[tokio::test]
    async fn analyze_agent_loop_cost_never_fabricates_unknown_models_and_lists_suggestions() {
        let err = AnalyzeAgentLoopCostTool
            .call(json!({
                "model": "claude-sonnet-99-nonexistent",
                "provider": "anthropic",
                "system_tokens": 2000,
                "avg_turn_input_tokens": 500,
                "avg_turn_output_tokens": 250,
                "turns": 5
            }))
            .await
            .unwrap_err();
        match err {
            McpError::InvalidParams(msg) => {
                let parsed: serde_json::Value = serde_json::from_str(&msg)
                    .expect("unknown model error must be explicit structured JSON");
                assert_eq!(parsed["error"], json!("unknown_model"));
                assert_eq!(
                    parsed["requested_model"],
                    json!("claude-sonnet-99-nonexistent")
                );
                let suggestions = parsed["suggested_models"].as_array().unwrap();
                assert!(!suggestions.is_empty());
                assert!(
                    suggestions
                        .iter()
                        .any(|s| s["provider"] == json!("anthropic")
                            && s["model"].as_str().unwrap().contains("claude-sonnet")),
                    "suggestions = {suggestions:?}"
                );
            }
            other => panic!("expected InvalidParams, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn analyze_agent_loop_cost_handles_openai_24h_mode_and_validates_inputs() {
        let raw = AnalyzeAgentLoopCostTool
            .call(json!({
                "model": "gpt-5.4",
                "system_tokens": 2000,
                "avg_turn_input_tokens": 400,
                "avg_turn_output_tokens": 200,
                "turns": 5,
                "cache_mode": "24h",
                "avg_turn_gap_minutes": 120.0
            }))
            .await
            .unwrap();
        let out: AnalyzeAgentLoopCostOutput = serde_json::from_value(raw).unwrap();
        assert_eq!(out.assumptions.provider, "openai");
        assert_eq!(out.assumptions.effective_cache_ttl_minutes, Some(1440.0));
        assert!(!out.totals.cache_expired_between_turns);
        assert!(out.totals.cached_total_usd < out.totals.unbounded_total_usd);
        assert!(!out.runaway_warning);

        // Zero turns rejected.
        let bad_turns = AnalyzeAgentLoopCostTool
            .call(json!({
                "model": "gpt-5.4",
                "system_tokens": 2000,
                "avg_turn_input_tokens": 400,
                "avg_turn_output_tokens": 200,
                "turns": 0
            }))
            .await
            .unwrap_err();
        assert!(matches!(bad_turns, McpError::InvalidParams(_)));

        // Invalid cache_mode rejected.
        let bad_mode = AnalyzeAgentLoopCostTool
            .call(json!({
                "model": "gpt-5.4",
                "system_tokens": 2000,
                "avg_turn_input_tokens": 400,
                "avg_turn_output_tokens": 200,
                "turns": 3,
                "cache_mode": "7d"
            }))
            .await
            .unwrap_err();
        assert!(matches!(bad_mode, McpError::InvalidParams(_)));
    }
}
