//! `compare_model_pricing` — 100% offline cross-provider model pricing,
//! prompt-cache economics, and capability comparison tool.
//!
//! Reads directly from TokenTrimmer's embedded `pricing.toml` and `models.toml`
//! snapshots (`tt_shared::pricing::catalog()` and
//! `tt_shared::model_catalog::model_catalog()`). Zero network calls, zero API
//! key required.
//!
//! Honesty disclosures:
//! - All rates come from the embedded manually-curated catalog snapshot; each
//!   model carries its own `verified_at`, `source`, and `deprecated` flag.
//! - Multi-turn session costs are modeled estimates from the caller's token,
//!   turn, and cache-hit-rate assumptions; turn-1 cache-write surcharges are
//!   surfaced honestly (including negative `estimated_cache_savings_pct`).
//! - `cheaper_siblings` are catalog-based capability heuristics, NOT measured
//!   on the caller's telemetry — always validate task quality before switching.

use std::collections::HashSet;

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

const DEFAULT_INPUT_TOKENS: u64 = 10_000;
const MIN_INPUT_TOKENS: u64 = 1;
const MAX_INPUT_TOKENS: u64 = 2_000_000;

const DEFAULT_OUTPUT_TOKENS: u64 = 1_000;
const MIN_OUTPUT_TOKENS: u64 = 0;
const MAX_OUTPUT_TOKENS: u64 = 200_000;

const DEFAULT_TURNS: u32 = 5;
const MIN_TURNS: u32 = 1;
const MAX_TURNS: u32 = 500;

const DEFAULT_CACHE_HIT_RATE: f64 = 0.8;

const MAX_EXPLICIT_MODELS: usize = 12;
const MAX_PROVIDER_MODELS: usize = 15;
const MAX_CHEAPER_SIBLINGS: usize = 3;

/// Explicit heuristic honesty disclosure attached to sibling suggestions.
pub const CHEAPER_SIBLINGS_NOTE: &str =
    "Catalog-based sibling suggestions; not measured on your telemetry. Validate task quality before switching models.";

/// Flagship cross-provider active comparison set (frontier, balanced, and fast
/// tiers across Anthropic, OpenAI, and Gemini) used when both `models` and
/// `provider` are omitted. Every entry is verified at runtime against
/// `tt_shared::pricing::catalog()`.
const DEFAULT_FLAGSHIP_MODELS: &[(&str, &str)] = &[
    // Anthropic
    ("anthropic", "claude-opus-5-5"),
    ("anthropic", "claude-sonnet-5-5"),
    ("anthropic", "claude-haiku-5-5"),
    // OpenAI
    ("openai", "gpt-6.3-astra"),
    ("openai", "gpt-6.1-terra"),
    ("openai", "gpt-6-luna"),
    // Gemini
    ("gemini", "gemini-4-carbon"),
    ("gemini", "gemini-4-hydrogen"),
    ("gemini", "gemini-3.7-flash"),
];

/// Read-only, 100% offline MCP tool comparing model pricing, prompt-cache
/// break-even math, multi-turn session costs, and cheaper capability-matched
/// catalog siblings.
pub struct CompareModelPricingTool;

/// Optional task class used to contextualize sibling capability filtering.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskClass {
    Classification,
    Extraction,
    Chat,
    Code,
    Reasoning,
    Agent,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    #[serde(default)]
    models: Option<Vec<String>>,
    #[serde(default)]
    provider: Option<String>,
    #[serde(default)]
    input_tokens: Option<u64>,
    #[serde(default)]
    output_tokens: Option<u64>,
    #[serde(default)]
    turns: Option<u32>,
    #[serde(default)]
    cache_hit_rate: Option<f64>,
    #[serde(default)]
    task_class: Option<TaskClass>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ComparisonAssumptions {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub turns: u32,
    pub cache_hit_rate: f64,
    pub task_class: Option<TaskClass>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ModelRates {
    pub input_per_million: f64,
    pub cached_input_per_million: Option<f64>,
    pub cache_write_5m_per_million: Option<f64>,
    pub cache_write_1h_per_million: Option<f64>,
    pub output_per_million: f64,
    pub batch_input_per_million: Option<f64>,
    pub batch_output_per_million: Option<f64>,
    pub flex_input_per_million: Option<f64>,
    pub flex_output_per_million: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CheaperSibling {
    pub model: String,
    pub provider: String,
    pub same_provider: bool,
    pub estimated_cached_session_usd: f64,
    pub estimated_uncached_session_usd: f64,
    pub estimated_savings_pct: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ModelComparison {
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requested_model: Option<String>,
    pub provider: String,
    pub deprecated: bool,
    pub verified_at: Option<String>,
    pub source: Option<String>,
    pub max_input_tokens: Option<u64>,
    pub max_output_tokens: Option<u64>,
    pub capabilities: Vec<Capability>,
    pub rates: ModelRates,
    pub prompt_cache_min_tokens: Option<u32>,
    pub cache_eligible: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_note: Option<String>,
    pub break_even_turns_5m: Option<u32>,
    pub break_even_turns_1h: Option<u32>,
    pub estimated_uncached_session_usd: f64,
    pub estimated_cached_session_usd: f64,
    pub estimated_cache_savings_pct: f64,
    pub cheaper_siblings: Vec<CheaperSibling>,
    pub cheaper_siblings_note: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CompareModelPricingOutput {
    pub assumptions: ComparisonAssumptions,
    pub catalog_model_count: usize,
    pub comparisons: Vec<ModelComparison>,
    pub unknown_models: Vec<String>,
    pub note: String,
}

struct SessionCostEstimate {
    cache_eligible: bool,
    cache_note: Option<String>,
    uncached_usd: f64,
    cached_usd: f64,
    cache_savings_pct: f64,
}

fn normalize_zero(v: f64) -> f64 {
    if v == 0.0 {
        0.0
    } else {
        v
    }
}

/// Minimum integer turn count `k` at which cumulative cached cost becomes
/// strictly cheaper than uncached cost:
/// when `cached < input`, `1 + floor((write - input).max(0.0) / (input - cached) + 1e-9) + 1`.
#[must_use]
pub fn break_even_turns(input_rate: f64, write_rate: f64, cached_rate: f64) -> Option<u32> {
    if !input_rate.is_finite()
        || !write_rate.is_finite()
        || !cached_rate.is_finite()
        || cached_rate >= input_rate
    {
        return None;
    }
    let ratio = (write_rate - input_rate).max(0.0) / (input_rate - cached_rate);
    if !ratio.is_finite() {
        return None;
    }
    let extra = (ratio + 1e-9).floor() as u32;
    Some(1 + extra + 1)
}

fn compute_session_costs(
    pricing: &ModelPricing,
    input_tokens: u64,
    output_tokens: u64,
    turns: u32,
    cache_hit_rate: f64,
) -> SessionCostEstimate {
    let t = f64::from(turns);
    let in_tok = input_tokens as f64;
    let out_tok = output_tokens as f64;
    let r_in = pricing.input_per_million;
    let r_out = pricing.output_per_million;

    let uncached_usd = normalize_zero(t * (in_tok * r_in + out_tok * r_out) / 1_000_000.0);

    let Some(r_cached) = pricing.cached_input_per_million else {
        return SessionCostEstimate {
            cache_eligible: false,
            cache_note: Some(
                "No published cached-input rate in pricing catalog; priced at standard input rate."
                    .to_string(),
            ),
            uncached_usd,
            cached_usd: uncached_usd,
            cache_savings_pct: 0.0,
        };
    };

    if let Some(min_tok) = pricing.prompt_cache_min_tokens {
        if input_tokens < u64::from(min_tok) {
            return SessionCostEstimate {
                cache_eligible: false,
                cache_note: Some(format!(
                    "input_tokens ({input_tokens}) is below prompt_cache_min_tokens ({min_tok}); provider caching will not activate, so priced at standard input rate."
                )),
                uncached_usd,
                cached_usd: uncached_usd,
                cache_savings_pct: 0.0,
            };
        }
    }

    let r_write = pricing
        .cache_write_rate_per_million(CacheWriteTier::FiveMin)
        .unwrap_or(r_in);
    let h = cache_hit_rate;
    let miss = 1.0 - h;
    let turn1_in = in_tok * (h * r_write + miss * r_in);
    let subsequent_in = f64::from(turns.saturating_sub(1)) * in_tok * (h * r_cached + miss * r_in);
    let total_out = t * out_tok * r_out;
    let cached_usd = normalize_zero((turn1_in + subsequent_in + total_out) / 1_000_000.0);

    // Honest metering: never clamp away negative cache delta (e.g., turn-1 write surcharge).
    let cache_savings_pct = if uncached_usd > 0.0 {
        normalize_zero(((uncached_usd - cached_usd) / uncached_usd) * 100.0)
    } else {
        0.0
    };

    SessionCostEstimate {
        cache_eligible: true,
        cache_note: None,
        uncached_usd,
        cached_usd,
        cache_savings_pct,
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

fn pair_matches_provider_filter(provider: &str, model: &str, filter: &str) -> bool {
    let prov_lower = provider.to_ascii_lowercase();
    let model_lower = model.to_ascii_lowercase();
    match filter {
        "anthropic" | "openai" | "gemini" | "mistral" | "groq" | "together" | "openrouter" => {
            prov_lower == filter
        }
        "deepseek" => {
            prov_lower == "deepseek"
                || model_lower.starts_with("deepseek/")
                || model_lower.starts_with("deepseek-ai/")
                || model_lower.starts_with("deepseek-")
        }
        "xai" => {
            prov_lower == "xai"
                || prov_lower == "x-ai"
                || model_lower.starts_with("x-ai/")
                || model_lower.starts_with("grok-")
        }
        "meta" => {
            prov_lower == "meta"
                || model_lower.starts_with("meta-llama/")
                || model_lower.starts_with("llama-")
        }
        "qwen" => prov_lower == "qwen" || model_lower.starts_with("qwen/"),
        "moonshotai" => {
            prov_lower == "moonshotai"
                || model_lower.starts_with("moonshotai/")
                || model_lower.starts_with("kimi-")
        }
        "z-ai" => {
            prov_lower == "z-ai"
                || model_lower.starts_with("z-ai/")
                || model_lower.starts_with("glm-")
        }
        other => prov_lower == other,
    }
}

/// Returns `true` for standard provider date suffixes (`-YYYYMMDD` or
/// `-YYYY-MM-DD`) so dated wire IDs like `claude-sonnet-4-6-20260501` resolve
/// cleanly while unknown suffixes like `gpt-5.5-ultra` stay honestly unknown.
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

    // 3. Explicit `provider/model` or `provider:model` prefix (e.g. `google/gemini-3.1-pro`).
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

fn required_core_capabilities(
    target_info: Option<&ModelInfo>,
    task_class: Option<TaskClass>,
) -> Vec<Capability> {
    let mut req = Vec::new();
    let push_unique = |list: &mut Vec<Capability>, cap: Capability| {
        if !list.contains(&cap) {
            list.push(cap);
        }
    };

    if let Some(info) = target_info {
        for cap in [
            Capability::Text,
            Capability::Tools,
            Capability::JsonMode,
            Capability::Vision,
            Capability::Reasoning,
        ] {
            if info.capabilities.contains(&cap) {
                push_unique(&mut req, cap);
            }
        }
    } else {
        push_unique(&mut req, Capability::Text);
    }

    match task_class {
        Some(TaskClass::Reasoning) => push_unique(&mut req, Capability::Reasoning),
        Some(TaskClass::Agent) => push_unique(&mut req, Capability::Tools),
        Some(TaskClass::Extraction) => push_unique(&mut req, Capability::JsonMode),
        Some(TaskClass::Classification | TaskClass::Chat | TaskClass::Code) | None => {}
    }

    req
}

struct CatalogModelSnapshot {
    provider: String,
    model: String,
    pricing: ModelPricing,
    info: Option<ModelInfo>,
    deprecated: bool,
    costs: SessionCostEstimate,
}

fn find_cheaper_siblings(
    target_provider: &str,
    target_model: &str,
    target_info: Option<&ModelInfo>,
    target_cached_usd: f64,
    assumptions: &ComparisonAssumptions,
    all_snapshots: &[CatalogModelSnapshot],
) -> Vec<CheaperSibling> {
    let required_caps = required_core_capabilities(target_info, assumptions.task_class);

    let mut candidates: Vec<CheaperSibling> = all_snapshots
        .iter()
        .filter(|cand| {
            if cand.deprecated {
                return false;
            }
            if cand.provider == target_provider && cand.model == target_model {
                return false;
            }
            // Skip embedding-only / zero-output models.
            if cand.pricing.output_per_million <= 0.0 {
                return false;
            }
            if let Some(info) = &cand.info {
                if info.max_output_tokens == 0 {
                    return false;
                }
                if info.max_input_tokens < assumptions.input_tokens
                    || info.max_output_tokens < assumptions.output_tokens
                {
                    return false;
                }
                if !required_caps
                    .iter()
                    .all(|cap| info.capabilities.contains(cap))
                {
                    return false;
                }
            } else {
                return false;
            }
            cand.costs.cached_usd + 1e-12 < target_cached_usd
        })
        .map(|cand| {
            let estimated_savings_pct = if target_cached_usd > 0.0 {
                normalize_zero(
                    ((target_cached_usd - cand.costs.cached_usd) / target_cached_usd) * 100.0,
                )
            } else {
                0.0
            };
            CheaperSibling {
                model: cand.model.clone(),
                provider: cand.provider.clone(),
                same_provider: cand.provider == target_provider,
                estimated_cached_session_usd: cand.costs.cached_usd,
                estimated_uncached_session_usd: cand.costs.uncached_usd,
                estimated_savings_pct,
            }
        })
        .collect();

    candidates.sort_by(|a, b| {
        a.estimated_cached_session_usd
            .total_cmp(&b.estimated_cached_session_usd)
            .then_with(|| {
                a.estimated_uncached_session_usd
                    .total_cmp(&b.estimated_uncached_session_usd)
            })
            .then_with(|| a.provider.cmp(&b.provider))
            .then_with(|| a.model.cmp(&b.model))
    });
    candidates.truncate(MAX_CHEAPER_SIBLINGS);
    candidates
}

fn build_model_comparison(
    cat: &PricingCatalog,
    provider: &str,
    model: &str,
    requested_model: Option<String>,
    assumptions: &ComparisonAssumptions,
    all_snapshots: &[CatalogModelSnapshot],
) -> Option<ModelComparison> {
    let pricing = cat.latest(provider, model)?;
    let info = model_catalog().model_info(provider, model);
    let cache_write_5m = pricing.cache_write_rate_per_million(CacheWriteTier::FiveMin);
    let cache_write_1h = if provider == "anthropic" {
        pricing.cache_write_rate_per_million(CacheWriteTier::OneHour)
    } else {
        None
    };

    let break_even_5m = pricing.cached_input_per_million.and_then(|cached| {
        let write = cache_write_5m.unwrap_or(pricing.input_per_million);
        break_even_turns(pricing.input_per_million, write, cached)
    });
    let break_even_1h = match (pricing.cached_input_per_million, cache_write_1h) {
        (Some(cached), Some(write_1h)) => {
            break_even_turns(pricing.input_per_million, write_1h, cached)
        }
        _ => None,
    };

    let costs = compute_session_costs(
        &pricing,
        assumptions.input_tokens,
        assumptions.output_tokens,
        assumptions.turns,
        assumptions.cache_hit_rate,
    );

    let cheaper_siblings = find_cheaper_siblings(
        provider,
        model,
        info.as_ref(),
        costs.cached_usd,
        assumptions,
        all_snapshots,
    );

    Some(ModelComparison {
        model: model.to_string(),
        requested_model: requested_model.filter(|req| req != model),
        provider: provider.to_string(),
        deprecated: cat.is_deprecated(provider, model),
        verified_at: pricing.verified_at.map(|dt| dt.to_rfc3339()),
        source: cat.source_for(provider, model).map(str::to_string),
        max_input_tokens: info.as_ref().map(|i| i.max_input_tokens),
        max_output_tokens: info.as_ref().map(|i| i.max_output_tokens),
        capabilities: info.map(|i| i.capabilities).unwrap_or_default(),
        rates: ModelRates {
            input_per_million: pricing.input_per_million,
            cached_input_per_million: pricing.cached_input_per_million,
            cache_write_5m_per_million: cache_write_5m,
            cache_write_1h_per_million: cache_write_1h,
            output_per_million: pricing.output_per_million,
            batch_input_per_million: pricing.batch_input_per_million,
            batch_output_per_million: pricing.batch_output_per_million,
            flex_input_per_million: pricing.flex_input_per_million,
            flex_output_per_million: pricing.flex_output_per_million,
        },
        prompt_cache_min_tokens: pricing.prompt_cache_min_tokens,
        cache_eligible: costs.cache_eligible,
        cache_note: costs.cache_note,
        break_even_turns_5m: break_even_5m,
        break_even_turns_1h: break_even_1h,
        estimated_uncached_session_usd: costs.uncached_usd,
        estimated_cached_session_usd: costs.cached_usd,
        estimated_cache_savings_pct: costs.cache_savings_pct,
        cheaper_siblings,
        cheaper_siblings_note: CHEAPER_SIBLINGS_NOTE.to_string(),
    })
}

#[async_trait]
impl Tool for CompareModelPricingTool {
    fn def(&self) -> ToolDef {
        ToolDef {
            name: "compare_model_pricing",
            description:
                "Compare LLM pricing, context limits, capabilities, prompt-cache break-even \
                turns (5m and 1h TTLs), modeled multi-turn session USD costs (uncached vs cached), \
                and cheaper capability-matched catalog siblings across providers. 100% offline — \
                reads TokenTrimmer's embedded pricing.toml and models.toml snapshots with zero \
                network calls or API key. Rates reflect the embedded snapshot (check verified_at \
                and source per model); sibling suggestions are catalog heuristics, not backed by \
                your telemetry.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "models": {
                        "type": "array",
                        "minItems": 1,
                        "maxItems": MAX_EXPLICIT_MODELS,
                        "items": { "type": "string" },
                        "description": "Optional list of 1–12 model IDs to compare (e.g. ['claude-sonnet-4-6', 'gpt-5.4', 'gemini-3.1-pro']). Unknown IDs are preserved in unknown_models."
                    },
                    "provider": {
                        "type": "string",
                        "description": "Optional provider or model family filter ('anthropic', 'openai', 'google'/'gemini', 'deepseek', 'mistral', 'xai', 'meta', 'qwen', 'groq', 'together', 'openrouter'). When `models` is omitted, compares up to 15 active non-deprecated models for that provider sorted by cached session cost."
                    },
                    "input_tokens": {
                        "type": "integer",
                        "default": DEFAULT_INPUT_TOKENS,
                        "minimum": MIN_INPUT_TOKENS,
                        "maximum": MAX_INPUT_TOKENS,
                        "description": "Assumed input tokens per turn (default 10000, clamped 1..=2000000)."
                    },
                    "output_tokens": {
                        "type": "integer",
                        "default": DEFAULT_OUTPUT_TOKENS,
                        "minimum": MIN_OUTPUT_TOKENS,
                        "maximum": MAX_OUTPUT_TOKENS,
                        "description": "Assumed output tokens per turn (default 1000, clamped 0..=200000)."
                    },
                    "turns": {
                        "type": "integer",
                        "default": DEFAULT_TURNS,
                        "minimum": MIN_TURNS,
                        "maximum": MAX_TURNS,
                        "description": "Number of conversation turns to model (default 5, clamped 1..=500)."
                    },
                    "cache_hit_rate": {
                        "type": "number",
                        "default": DEFAULT_CACHE_HIT_RATE,
                        "minimum": 0.0,
                        "maximum": 1.0,
                        "description": "Fraction of input tokens written to cache on turn 1 and read from cache on turns 2..=turns (default 0.8, clamped 0.0..=1.0)."
                    },
                    "task_class": {
                        "type": "string",
                        "enum": ["classification", "extraction", "chat", "code", "reasoning", "agent"],
                        "description": "Optional task class used to constrain capability-matched cheaper sibling suggestions."
                    }
                },
                "additionalProperties": false
            }),
        }
    }

    async fn call(&self, params: Value) -> Result<Value, McpError> {
        let inp: Input = if params.is_null() {
            Input::default()
        } else {
            serde_json::from_value(params).map_err(|e| McpError::InvalidParams(e.to_string()))?
        };

        if let Some(ref models) = inp.models {
            if models.is_empty() {
                return Err(McpError::InvalidParams(
                    "models array must contain between 1 and 12 model IDs (omit `models` to use default flagships)".into(),
                ));
            }
            if models.len() > MAX_EXPLICIT_MODELS {
                return Err(McpError::InvalidParams(format!(
                    "models accepts at most {MAX_EXPLICIT_MODELS} model IDs per call (got {})",
                    models.len()
                )));
            }
        }

        let normalized_provider = match inp.provider.as_deref() {
            Some(raw) => {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    return Err(McpError::InvalidParams("provider must not be blank".into()));
                }
                Some(canonical_provider_alias(&trimmed.to_ascii_lowercase()).to_string())
            }
            None => None,
        };

        let cache_hit_rate = match inp.cache_hit_rate {
            None => DEFAULT_CACHE_HIT_RATE,
            Some(r) if r.is_finite() => r.clamp(0.0, 1.0),
            Some(r) => {
                return Err(McpError::InvalidParams(format!(
                    "cache_hit_rate must be a finite number (got {r})"
                )));
            }
        };

        let assumptions = ComparisonAssumptions {
            input_tokens: inp
                .input_tokens
                .unwrap_or(DEFAULT_INPUT_TOKENS)
                .clamp(MIN_INPUT_TOKENS, MAX_INPUT_TOKENS),
            output_tokens: inp
                .output_tokens
                .unwrap_or(DEFAULT_OUTPUT_TOKENS)
                .clamp(MIN_OUTPUT_TOKENS, MAX_OUTPUT_TOKENS),
            turns: inp
                .turns
                .unwrap_or(DEFAULT_TURNS)
                .clamp(MIN_TURNS, MAX_TURNS),
            cache_hit_rate,
            task_class: inp.task_class,
        };

        let cat = catalog();
        let mcat = model_catalog();
        let mut all_pairs = cat.pairs();
        all_pairs.sort();

        // Precompute session costs once across the full catalog so sibling
        // ranking is fast, exact, and deterministic.
        let all_snapshots: Vec<CatalogModelSnapshot> = all_pairs
            .iter()
            .filter_map(|(provider, model)| {
                let pricing = cat.latest(provider, model)?;
                let info = mcat.model_info(provider, model);
                let deprecated = cat.is_deprecated(provider, model);
                let costs = compute_session_costs(
                    &pricing,
                    assumptions.input_tokens,
                    assumptions.output_tokens,
                    assumptions.turns,
                    assumptions.cache_hit_rate,
                );
                Some(CatalogModelSnapshot {
                    provider: provider.clone(),
                    model: model.clone(),
                    pricing,
                    info,
                    deprecated,
                    costs,
                })
            })
            .collect();

        let mut unknown_models: Vec<String> = Vec::new();
        let mut seen_unknown: HashSet<String> = HashSet::new();
        let mut selected: Vec<(String, String, Option<String>)> = Vec::new();
        let mut seen_resolved: HashSet<(String, String)> = HashSet::new();
        let mut provider_cap_applied = false;

        if let Some(requested_models) = inp.models {
            let hint = normalized_provider.as_deref();
            for raw in requested_models {
                let trimmed = raw.trim();
                if let Some((provider, model)) =
                    resolve_model_in_catalog(cat, &all_pairs, trimmed, hint)
                {
                    if seen_resolved.insert((provider.clone(), model.clone())) {
                        selected.push((provider, model, Some(trimmed.to_string())));
                    }
                } else {
                    let key = if trimmed.is_empty() {
                        raw.clone()
                    } else {
                        trimmed.to_string()
                    };
                    if seen_unknown.insert(key.clone()) {
                        unknown_models.push(key);
                    }
                }
            }
        } else if let Some(ref prov_filter) = normalized_provider {
            let mut matched_any_in_catalog = false;
            for snap in &all_snapshots {
                if !pair_matches_provider_filter(&snap.provider, &snap.model, prov_filter) {
                    continue;
                }
                matched_any_in_catalog = true;
                if snap.deprecated || snap.pricing.output_per_million <= 0.0 {
                    continue;
                }
                if seen_resolved.insert((snap.provider.clone(), snap.model.clone())) {
                    selected.push((snap.provider.clone(), snap.model.clone(), None));
                }
            }
            if !matched_any_in_catalog {
                return Err(McpError::InvalidParams(format!(
                    "unknown provider '{prov_filter}'; supported providers/families include \
                     anthropic, openai, gemini (google), mistral, deepseek, xai, meta, qwen, \
                     groq, together, openrouter, moonshotai, z-ai"
                )));
            }
            provider_cap_applied = true;
        } else {
            for &(provider, model) in DEFAULT_FLAGSHIP_MODELS {
                if cat.latest(provider, model).is_some()
                    && !cat.is_deprecated(provider, model)
                    && seen_resolved.insert((provider.to_string(), model.to_string()))
                {
                    selected.push((provider.to_string(), model.to_string(), None));
                }
            }
        }

        let mut comparisons: Vec<ModelComparison> = selected
            .into_iter()
            .filter_map(|(provider, model, requested_model)| {
                build_model_comparison(
                    cat,
                    &provider,
                    &model,
                    requested_model,
                    &assumptions,
                    &all_snapshots,
                )
            })
            .collect();

        comparisons.sort_by(|a, b| {
            a.estimated_cached_session_usd
                .total_cmp(&b.estimated_cached_session_usd)
                .then_with(|| {
                    a.estimated_uncached_session_usd
                        .total_cmp(&b.estimated_uncached_session_usd)
                })
                .then_with(|| a.provider.cmp(&b.provider))
                .then_with(|| a.model.cmp(&b.model))
        });

        if provider_cap_applied && comparisons.len() > MAX_PROVIDER_MODELS {
            comparisons.truncate(MAX_PROVIDER_MODELS);
        }

        let latest_snapshot = cat
            .catalog_max_effective_at()
            .map(|dt| dt.format("%Y-%m-%d").to_string())
            .unwrap_or_else(|| "unknown".to_string());

        let note = format!(
            "Offline catalog estimate from embedded pricing.toml / models.toml snapshot \
             ({} models, latest effective_at {latest_snapshot}). Rates are manually curated \
             and may lag live provider pricing pages — inspect each model's verified_at and \
             source. Session USD totals are modeled from the listed assumptions; \
             cheaper_siblings are catalog heuristics, not measured on your telemetry.",
            cat.len()
        );

        let out = CompareModelPricingOutput {
            assumptions,
            catalog_model_count: cat.len(),
            comparisons,
            unknown_models,
            note,
        };

        serde_json::to_value(out).map_err(|e| McpError::Internal(e.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_flagship_models_all_exist_and_are_active() {
        let cat = catalog();
        let mcat = model_catalog();
        for &(provider, model) in DEFAULT_FLAGSHIP_MODELS {
            assert!(
                cat.latest(provider, model).is_some(),
                "flagship ({provider}, {model}) missing from pricing.toml"
            );
            assert!(
                !cat.is_deprecated(provider, model),
                "flagship ({provider}, {model}) must not be deprecated"
            );
            assert!(
                mcat.model_info(provider, model).is_some(),
                "flagship ({provider}, {model}) missing from models.toml"
            );
        }
    }

    #[test]
    fn break_even_turns_exact_formula_cases() {
        // No write surcharge (OpenAI gpt-5.4: $2.50 in, $2.50 write, $0.25 cached) -> turn 2.
        assert_eq!(break_even_turns(2.50, 2.50, 0.25), Some(2));
        // Anthropic 5m (claude-sonnet-4-6: $3.00 in, $3.75 write, $0.30 cached) -> turn 2.
        assert_eq!(break_even_turns(3.00, 3.75, 0.30), Some(2));
        // Anthropic 1h (claude-sonnet-4-6: $3.00 in, $6.00 write, $0.30 cached) -> turn 3.
        assert_eq!(break_even_turns(3.00, 6.00, 0.30), Some(3));
        // Exact integer boundary: in=2.0, write=3.0, cached=1.0 -> turn 2 ties, turn 3 wins.
        assert_eq!(break_even_turns(2.0, 3.0, 1.0), Some(3));
        // No discount (cached >= input) -> None.
        assert_eq!(break_even_turns(2.0, 2.5, 2.0), None);
        assert_eq!(break_even_turns(2.0, 2.5, 2.5), None);
    }

    #[tokio::test]
    async fn multi_provider_comparison_sorts_by_cached_cost_and_preserves_unknowns() {
        let out = CompareModelPricingTool
            .call(json!({
                "models": [
                    "claude-sonnet-4-6",
                    "gpt-5.4",
                    "gemini-3.1-pro",
                    "totally-fake-model-999",
                    "gpt-5.5-ultra-nonexistent"
                ],
                "input_tokens": 10000,
                "output_tokens": 1000,
                "turns": 5,
                "cache_hit_rate": 0.8,
                "task_class": "code"
            }))
            .await
            .unwrap();

        assert_eq!(out["catalog_model_count"], json!(catalog().len()));
        assert_eq!(out["assumptions"]["input_tokens"], json!(10000));
        assert_eq!(out["assumptions"]["output_tokens"], json!(1000));
        assert_eq!(out["assumptions"]["turns"], json!(5));
        assert_eq!(out["assumptions"]["cache_hit_rate"], json!(0.8));
        assert_eq!(out["assumptions"]["task_class"], json!("code"));

        let unknowns: Vec<&str> = out["unknown_models"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert_eq!(
            unknowns,
            vec!["totally-fake-model-999", "gpt-5.5-ultra-nonexistent"],
            "unknown models must be explicitly listed and never silently dropped"
        );

        let comparisons = out["comparisons"].as_array().unwrap();
        assert_eq!(comparisons.len(), 3);

        // Must be sorted ascending by estimated_cached_session_usd.
        let cached_costs: Vec<f64> = comparisons
            .iter()
            .map(|c| c["estimated_cached_session_usd"].as_f64().unwrap())
            .collect();
        assert!(
            cached_costs.windows(2).all(|w| w[0] <= w[1]),
            "comparisons must be sorted ascending by cached cost: {cached_costs:?}"
        );

        // Verify claude-sonnet-4-6 math & metadata.
        let sonnet = comparisons
            .iter()
            .find(|c| c["model"] == "claude-sonnet-4-6")
            .expect("sonnet present");
        assert_eq!(sonnet["provider"], "anthropic");
        assert_eq!(sonnet["deprecated"], json!(false));
        assert_eq!(sonnet["max_input_tokens"], json!(1_000_000));
        assert_eq!(sonnet["max_output_tokens"], json!(65_536));
        assert_eq!(sonnet["prompt_cache_min_tokens"], json!(2048));
        assert_eq!(sonnet["cache_eligible"], json!(true));
        assert_eq!(sonnet["rates"]["input_per_million"], json!(3.0));
        assert_eq!(sonnet["rates"]["cached_input_per_million"], json!(0.3));
        assert_eq!(sonnet["rates"]["cache_write_5m_per_million"], json!(3.75));
        assert_eq!(sonnet["rates"]["cache_write_1h_per_million"], json!(6.0));
        assert_eq!(sonnet["break_even_turns_5m"], json!(2));
        assert_eq!(sonnet["break_even_turns_1h"], json!(3));
        // Uncached: 5 * (10k * 3 + 1k * 15) / 1e6 = 0.225
        assert!((sonnet["estimated_uncached_session_usd"].as_f64().unwrap() - 0.225).abs() < 1e-9);
        // Cached: (10k*(0.8*3.75 + 0.2*3) + 4*10k*(0.8*0.3 + 0.2*3) + 5*1k*15) / 1e6 = 0.1446
        assert!((sonnet["estimated_cached_session_usd"].as_f64().unwrap() - 0.1446).abs() < 1e-9);
        assert!(sonnet["estimated_cache_savings_pct"].as_f64().unwrap() > 35.0);

        // Cheaper siblings present, <= 3, sorted ascending, strictly cheaper, with honesty note.
        let siblings = sonnet["cheaper_siblings"].as_array().unwrap();
        assert!(!siblings.is_empty() && siblings.len() <= 3);
        let sib_costs: Vec<f64> = siblings
            .iter()
            .map(|s| s["estimated_cached_session_usd"].as_f64().unwrap())
            .collect();
        assert!(sib_costs.windows(2).all(|w| w[0] <= w[1]));
        assert!(sib_costs
            .iter()
            .all(|&c| c < sonnet["estimated_cached_session_usd"].as_f64().unwrap()));
        assert_eq!(
            sonnet["cheaper_siblings_note"],
            json!(CHEAPER_SIBLINGS_NOTE)
        );

        // Verify OpenAI gpt-5.4 exposes flex + batch rates and no Anthropic 1h surcharge.
        let gpt54 = comparisons
            .iter()
            .find(|c| c["model"] == "gpt-5.4")
            .expect("gpt-5.4 present");
        assert_eq!(gpt54["rates"]["batch_input_per_million"], json!(1.25));
        assert_eq!(gpt54["rates"]["flex_input_per_million"], json!(1.25));
        assert!(gpt54["rates"]["cache_write_1h_per_million"].is_null());
        assert_eq!(gpt54["break_even_turns_5m"], json!(2));
        assert!(gpt54["break_even_turns_1h"].is_null());
    }

    #[tokio::test]
    async fn below_min_cache_threshold_marks_ineligible_and_falls_back_to_input_rate() {
        // claude-opus-4-7 requires prompt_cache_min_tokens = 4096;
        // gpt-5.4 requires 1024. With input_tokens = 2000, opus is ineligible while gpt-5.4 is eligible.
        let out = CompareModelPricingTool
            .call(json!({
                "models": ["claude-opus-4-7", "gpt-5.4"],
                "input_tokens": 2000,
                "output_tokens": 500,
                "turns": 5,
                "cache_hit_rate": 0.9
            }))
            .await
            .unwrap();

        let comparisons = out["comparisons"].as_array().unwrap();
        let opus = comparisons
            .iter()
            .find(|c| c["model"] == "claude-opus-4-7")
            .unwrap();
        assert_eq!(opus["cache_eligible"], json!(false));
        let note = opus["cache_note"].as_str().unwrap();
        assert!(
            note.contains("2000") && note.contains("4096"),
            "expected concise min-token cache_note, got: {note}"
        );
        assert_eq!(
            opus["estimated_cached_session_usd"],
            opus["estimated_uncached_session_usd"]
        );
        assert_eq!(opus["estimated_cache_savings_pct"], json!(0.0));

        let gpt54 = comparisons
            .iter()
            .find(|c| c["model"] == "gpt-5.4")
            .unwrap();
        assert_eq!(gpt54["cache_eligible"], json!(true));
        assert!(gpt54.get("cache_note").is_none());
        assert!(
            gpt54["estimated_cached_session_usd"].as_f64().unwrap()
                < gpt54["estimated_uncached_session_usd"].as_f64().unwrap()
        );
    }

    #[tokio::test]
    async fn single_turn_with_write_surcharge_reports_honest_negative_savings_pct() {
        let out = CompareModelPricingTool
            .call(json!({
                "models": ["claude-sonnet-4-6"],
                "input_tokens": 10000,
                "output_tokens": 1000,
                "turns": 1,
                "cache_hit_rate": 0.8
            }))
            .await
            .unwrap();

        let sonnet = &out["comparisons"][0];
        let uncached = sonnet["estimated_uncached_session_usd"].as_f64().unwrap();
        let cached = sonnet["estimated_cached_session_usd"].as_f64().unwrap();
        let savings_pct = sonnet["estimated_cache_savings_pct"].as_f64().unwrap();

        assert!(
            cached > uncached,
            "turn-1 write surcharge must exceed uncached cost ({cached} vs {uncached})"
        );
        assert!(
            savings_pct < 0.0,
            "honest metering must never clamp negative cache savings: {savings_pct}"
        );
        // Exact expected: (0.045 - 0.051) / 0.045 * 100 = -13.333333...%
        assert!(
            (savings_pct - (-40.0 / 3.0)).abs() < 1e-6,
            "got {savings_pct}"
        );
    }

    #[tokio::test]
    async fn provider_filter_mode_returns_active_non_deprecated_sorted_and_capped() {
        // "google" alias resolves to "gemini".
        let google = CompareModelPricingTool
            .call(json!({ "provider": "google" }))
            .await
            .unwrap();
        let comps = google["comparisons"].as_array().unwrap();
        assert!(!comps.is_empty());
        assert!(comps.len() <= MAX_PROVIDER_MODELS);
        for c in comps {
            assert_eq!(c["provider"], "gemini");
            assert_eq!(c["deprecated"], json!(false));
        }
        let costs: Vec<f64> = comps
            .iter()
            .map(|c| c["estimated_cached_session_usd"].as_f64().unwrap())
            .collect();
        assert!(costs.windows(2).all(|w| w[0] <= w[1]));

        // "openai" has >15 total rows (including deprecated gpt-4o/o3/embeddings):
        // deprecated models must be excluded and results capped at 15.
        let openai = CompareModelPricingTool
            .call(json!({ "provider": "openai" }))
            .await
            .unwrap();
        let oai_comps = openai["comparisons"].as_array().unwrap();
        assert!(!oai_comps.is_empty() && oai_comps.len() <= MAX_PROVIDER_MODELS);
        assert!(
            oai_comps.iter().all(|c| c["deprecated"] == json!(false)),
            "provider filter must exclude deprecated models"
        );
        assert!(
            !oai_comps.iter().any(|c| c["model"] == "gpt-4o"),
            "deprecated gpt-4o must be excluded from provider filter"
        );

        // Family filters ("deepseek", "xai", "meta") resolve cleanly across catalog.
        for family in ["deepseek", "xai", "meta"] {
            let res = CompareModelPricingTool
                .call(json!({ "provider": family }))
                .await
                .unwrap();
            let list = res["comparisons"].as_array().unwrap();
            assert!(
                !list.is_empty(),
                "expected active models for family '{family}'"
            );
            assert!(list.iter().all(|c| c["deprecated"] == json!(false)));
        }
    }

    #[tokio::test]
    async fn default_omitted_inputs_return_cross_provider_flagships() {
        let out = CompareModelPricingTool.call(json!({})).await.unwrap();
        let comps = out["comparisons"].as_array().unwrap();
        assert_eq!(comps.len(), DEFAULT_FLAGSHIP_MODELS.len());
        let providers: HashSet<&str> = comps
            .iter()
            .map(|c| c["provider"].as_str().unwrap())
            .collect();
        assert!(providers.contains("anthropic"));
        assert!(providers.contains("openai"));
        assert!(providers.contains("gemini"));
        assert!(out["unknown_models"].as_array().unwrap().is_empty());
        assert!(out["note"].as_str().unwrap().contains("pricing.toml"));
    }

    #[tokio::test]
    async fn dated_wire_id_resolves_cleanly_and_invalid_params_rejected() {
        let dated = CompareModelPricingTool
            .call(json!({ "models": ["claude-sonnet-4-6-20260501"] }))
            .await
            .unwrap();
        assert_eq!(dated["comparisons"][0]["model"], "claude-sonnet-4-6");
        assert_eq!(
            dated["comparisons"][0]["requested_model"],
            "claude-sonnet-4-6-20260501"
        );
        assert!(dated["unknown_models"].as_array().unwrap().is_empty());

        // Empty models array rejected.
        assert!(CompareModelPricingTool
            .call(json!({ "models": [] }))
            .await
            .is_err());

        // > 12 models rejected.
        let thirteen: Vec<String> = (0..13).map(|i| format!("m{i}")).collect();
        assert!(CompareModelPricingTool
            .call(json!({ "models": thirteen }))
            .await
            .is_err());

        // Unknown provider rejected.
        assert!(CompareModelPricingTool
            .call(json!({ "provider": "nonexistent-cloud" }))
            .await
            .is_err());
    }
}
