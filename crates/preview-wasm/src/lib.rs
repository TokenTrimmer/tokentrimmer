//! Browser (wasm) cost-preview projector for the no-signup `/playground`.
//!
//! Paste a prompt + pick a model → token count (real tiktoken via `tt-tokenize`),
//! list-price input cost, the safe same-family down-route suggestion, and the
//! projected savings — computed **entirely client-side**, no API key, no network.
//!
//! Self-contained on purpose: it depends only on `tt-tokenize` (which wasm-
//! compiles) and embeds the same `pricing.toml` the gateway uses (via
//! `include_str!`) + the down-route catalog's curated mappings. It deliberately
//! does NOT depend on `tt-shared`/`tt-routing` (both drag wasm-hostile deps —
//! `uuid` without a wasm RNG, `mio`), so the wasm graph stays minimal + buildable.
//!
//! The pure projection (`project`) is `#[cfg(test)]`-covered natively; the
//! `#[wasm_bindgen]` wrappers are thin JSON adapters.

use std::collections::HashMap;
use std::sync::OnceLock;

use serde::{Deserialize, Serialize};
use wasm_bindgen::prelude::wasm_bindgen;

mod cache_inspector;

/// The same pricing catalog the gateway embeds — kept in sync at BUILD time by
/// reading the one source of truth. A playground figure can never silently use
/// a rate the gateway doesn't.
const PRICING_TOML: &str = include_str!("../../shared/data/pricing.toml");

/// Curated same-provider down-routes — a verbatim copy of the gateway's
/// `tt_routing::catalog` MAPPINGS (which can't be imported here: `tt-routing`
/// pulls `mio`). A drift test (`downroutes_match_catalog`-style) is impractical
/// across the wasm boundary, so these are documented as a manual mirror.
const DOWNROUTES: &[(&str, &str)] = &[
    ("gpt-6.3-astra", "gpt-6.2-sol"),
    ("gpt-6.2-astra", "gpt-6.2-sol"),
    ("gpt-6.2-sol", "gpt-6.1-terra"),
    ("gpt-6.1-terra", "gpt-6-luna"),
    ("gpt-5.6-sol", "gpt-5.6-terra"),
    ("gpt-5.6-terra", "gpt-5.6-luna"),
    ("gpt-5.5", "gpt-5.4"),
    ("gpt-5.4", "gpt-5.4-mini"),
    ("gpt-4.1", "gpt-4.1-mini"),
    ("gpt-4o", "gpt-4o-mini"),
    ("claude-fable-5-2", "claude-sonnet-5-5"),
    ("claude-mythos-5-2", "claude-sonnet-5-5"),
    ("claude-opus-5-5", "claude-sonnet-5-5"),
    ("claude-sonnet-5-5", "claude-haiku-5-5"),
    ("claude-opus-5", "claude-sonnet-5"),
    ("claude-sonnet-5", "claude-haiku-4-5"),
    ("claude-opus-4-8", "claude-haiku-4-5"),
    ("claude-opus-4-7", "claude-haiku-4-5"),
    ("claude-sonnet-4-6", "claude-haiku-4-5"),
    ("gemini-4-carbon", "gemini-4-hydrogen"),
    ("gemini-4-neon", "gemini-4-hydrogen"),
    ("gemini-4-hydrogen", "gemini-3.8-flash"),
    ("gemini-3.8-flash", "gemini-3.5-flash-lite"),
    ("gemini-3.7-flash", "gemini-3.1-flash-lite"),
    ("gemini-3.6-flash", "gemini-3.5-flash-lite"),
    ("gemini-3.1-pro", "gemini-3.1-flash-lite"),
    ("gemini-3.5-flash", "gemini-3.1-flash-lite"),
    ("qwen/qwen4-max", "qwen/qwen4-35b-a3b"),
    ("qwen/qwen3.8-flash", "qwen/qwen3.8-27b"),
    ("qwen/qwen3.8-max", "qwen/qwen3.8-27b"),
    ("qwen/qwen3.7-max", "qwen/qwen3.7-plus"),
    ("z-ai/glm-5.4", "z-ai/glm-5.2"),
    ("z-ai/glm-5.2", "z-ai/glm-4.7-flash"),
    ("z-ai/glm-5.1", "z-ai/glm-5"),
    ("moonshotai/kimi-k3", "moonshotai/kimi-k2.7-code"),
    ("moonshotai/kimi-k2.7-code", "moonshotai/kimi-k2.6"),
    ("meta-llama/llama-4-maverick", "meta-llama/llama-4-scout"),
    ("mistral-large-4-0", "mistral-5-flash"),
    ("mistral-5-flash", "mistral-5-nano"),
    ("mistral-large-latest", "mistral-small-latest"),
    ("mistral-medium-latest", "mistral-small-latest"),
    ("deepseek/deepseek-v4-pro", "deepseek/deepseek-v4.1-flash"),
    ("deepseek/deepseek-v4-flash", "deepseek/deepseek-v4.1-flash"),
];

#[derive(Deserialize)]
struct PricingFile {
    #[serde(default)]
    entry: Vec<PricingEntry>,
}

#[derive(Deserialize)]
struct PricingEntry {
    provider: String,
    model: String,
    input_per_million: f64,
    #[serde(default)]
    cached_input_per_million: Option<f64>,
    #[serde(default)]
    cache_write_per_million: Option<f64>,
    #[serde(default)]
    prompt_cache_min_tokens: Option<u32>,
    /// RFC3339; lexicographic compare picks the latest rate for a (provider,model).
    effective_at: String,
    // (output_per_million in the TOML is ignored — the playground prices only
    // the input tokens of the pasted prompt; output is unknown ahead of the call.)
}

/// Resolved per-model input & prompt-cache rates (latest effective_at).
#[derive(Clone, Copy)]
pub(crate) struct Rate {
    pub(crate) input_per_million: f64,
    pub(crate) cached_input_per_million: Option<f64>,
    pub(crate) cache_write_per_million: Option<f64>,
    pub(crate) prompt_cache_min_tokens: Option<u32>,
}

pub(crate) struct Catalog {
    /// (provider, model) → latest rate.
    pub(crate) rates: HashMap<(String, String), (Rate, String)>, // value: (rate, effective_at)
    /// model → provider (for tokenizer + lookups when only a model id is known).
    pub(crate) provider_of: HashMap<String, String>,
}

pub(crate) fn catalog() -> &'static Catalog {
    static CAT: OnceLock<Catalog> = OnceLock::new();
    CAT.get_or_init(|| {
        let parsed: PricingFile =
            toml::from_str(PRICING_TOML).expect("embedded pricing.toml parses");
        let mut rates: HashMap<(String, String), (Rate, String)> = HashMap::new();
        let mut provider_of: HashMap<String, String> = HashMap::new();
        for e in parsed.entry {
            let key = (e.provider.clone(), e.model.clone());
            let rate = Rate {
                input_per_million: e.input_per_million,
                cached_input_per_million: e.cached_input_per_million,
                cache_write_per_million: e.cache_write_per_million,
                prompt_cache_min_tokens: e.prompt_cache_min_tokens,
            };
            // Keep the entry with the latest effective_at (RFC3339 sorts lexically).
            match rates.get(&key) {
                Some((_, prev_eff)) if prev_eff.as_str() >= e.effective_at.as_str() => {}
                _ => {
                    rates.insert(key, (rate, e.effective_at.clone()));
                }
            }
            provider_of.entry(e.model).or_insert(e.provider);
        }
        Catalog { rates, provider_of }
    })
}

/// One model's cost on a given input-token count.
#[derive(Serialize)]
struct ModelCost {
    model: String,
    provider: String,
    input_per_million: f64,
    /// Input-token cost in USD (the deterministic part — output is unknown ahead
    /// of the call, so the headline prices what the prompt costs to *send*).
    input_cost_usd: f64,
}

/// The full projection returned to the page.
#[derive(Serialize)]
struct Projection {
    input_tokens: u32,
    base: ModelCost,
    /// The safe same-family down-route, when one exists for `base.model`.
    suggested: Option<ModelCost>,
    /// `base.input_cost_usd - suggested.input_cost_usd` (>= 0), 0 when no suggestion.
    savings_usd: f64,
    /// `savings_usd / base.input_cost_usd` (0..1), 0 when base cost is 0.
    savings_pct: f64,
}

#[derive(Serialize)]
struct ProjectionError {
    error: String,
}

/// Pure projection (natively unit-tested). `Err` when the model isn't priced.
fn project(prompt: &str, model: &str) -> Result<Projection, String> {
    let cat = catalog();
    let provider = cat
        .provider_of
        .get(model)
        .ok_or_else(|| format!("unknown / unpriced model: {model}"))?
        .clone();
    let base_rate = cat
        .rates
        .get(&(provider.clone(), model.to_string()))
        .map(|(r, _)| *r)
        .ok_or_else(|| format!("no rate for {provider}/{model}"))?;

    let input_tokens = tt_tokenize::estimate_tokens_for_model(&provider, model, prompt);
    let input_cost = f64::from(input_tokens) * base_rate.input_per_million / 1_000_000.0;

    let base = ModelCost {
        model: model.to_string(),
        provider: provider.clone(),
        input_per_million: base_rate.input_per_million,
        input_cost_usd: input_cost,
    };

    // Down-route suggestion: the curated cheaper same-family sibling, if priced.
    let suggested = DOWNROUTES
        .iter()
        .find(|(src, _)| *src == model)
        .and_then(|(_, target)| {
            let tprov = cat.provider_of.get(*target)?;
            let (trate, _) = cat.rates.get(&(tprov.clone(), (*target).to_string()))?;
            let tcost = f64::from(input_tokens) * trate.input_per_million / 1_000_000.0;
            Some(ModelCost {
                model: (*target).to_string(),
                provider: tprov.clone(),
                input_per_million: trate.input_per_million,
                input_cost_usd: tcost,
            })
        });

    let savings_usd = suggested
        .as_ref()
        .map(|s| (base.input_cost_usd - s.input_cost_usd).max(0.0))
        .unwrap_or(0.0);
    let savings_pct = if base.input_cost_usd > 0.0 {
        savings_usd / base.input_cost_usd
    } else {
        0.0
    };

    Ok(Projection {
        input_tokens,
        base,
        suggested,
        savings_usd,
        savings_pct,
    })
}

// ----------------------------------------------------------------------------
// wasm-bindgen JSON adapters
// ----------------------------------------------------------------------------

/// Project the cost of `prompt` on `model`. Returns a JSON string: a
/// `Projection` on success, or `{"error": "..."}` for an unpriced model.
#[wasm_bindgen]
#[must_use]
pub fn preview(prompt: &str, model: &str) -> String {
    match project(prompt, model) {
        Ok(p) => serde_json::to_string(&p).unwrap_or_else(|e| err_json(&e.to_string())),
        Err(e) => err_json(&e),
    }
}

fn err_json(msg: &str) -> String {
    serde_json::to_string(&ProjectionError {
        error: msg.to_string(),
    })
    .unwrap_or_else(|_| "{\"error\":\"serialize\"}".to_string())
}

/// JSON array of the priceable model ids that the playground can offer, sorted,
/// so the page can build its model picker without hardcoding the catalog.
/// Down-routeable flagships (those with a suggestion) come first.
#[wasm_bindgen]
#[must_use]
pub fn models() -> String {
    let cat = catalog();
    let mut ids: Vec<&String> = cat.provider_of.keys().collect();
    ids.sort();
    let flagships: Vec<&str> = DOWNROUTES.iter().map(|(s, _)| *s).collect();
    // Flagships first (the interesting savings demo), then the rest.
    let mut ordered: Vec<String> = Vec::with_capacity(ids.len());
    for f in &flagships {
        if cat.provider_of.contains_key(*f) {
            ordered.push((*f).to_string());
        }
    }
    for id in ids {
        if !flagships.contains(&id.as_str()) {
            ordered.push(id.clone());
        }
    }
    serde_json::to_string(&ordered).unwrap_or_else(|_| "[]".to_string())
}

/// Inspect a prompt/payload for prompt-cache readiness, findings, recommended
/// breakpoints, and simulated 5m vs 1h multi-turn cost projections.
#[wasm_bindgen]
#[must_use]
pub fn inspect_prompt_cache(input_json: &str) -> String {
    let out = cache_inspector::inspect_prompt_cache_impl(input_json);
    serde_json::to_string(&out)
        .unwrap_or_else(|e| format!("{{\"ok\":false,\"error\":\"serialize: {e}\"}}"))
}

/// Deterministically autofix common prompt-cache issues in a raw Anthropic or
/// OpenAI payload JSON (or wrapper `{ raw_payload_json, provider?, model?, turns?, avg_turn_gap_minutes? }`)
/// and return before/after findings and cost projections.
#[wasm_bindgen]
#[must_use]
pub fn fix_prompt_cache_payload(input_json: &str) -> String {
    let out = cache_inspector::fix_prompt_cache_payload_impl(input_json);
    serde_json::to_string(&out)
        .unwrap_or_else(|e| format!("{{\"ok\":false,\"error\":\"serialize: {e}\"}}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_pricing_parses_and_has_flagships() {
        let cat = catalog();
        assert!(!cat.rates.is_empty(), "pricing.toml must parse to >0 rates");
        // The down-route flagships must all be priced (else the demo can't show savings).
        for (src, target) in DOWNROUTES {
            assert!(
                cat.provider_of.contains_key(*src),
                "flagship {src} must be priced"
            );
            assert!(
                cat.provider_of.contains_key(*target),
                "target {target} must be priced"
            );
        }
    }

    #[test]
    fn project_flagship_shows_positive_savings() {
        // gpt-5.5 → gpt-5.4 is cheaper, so a non-empty prompt must project a saving.
        let p = project(
            "Summarize the quarterly earnings call in three bullet points.",
            "gpt-5.5",
        )
        .expect("gpt-5.5 is priced");
        assert!(p.input_tokens > 0, "a non-empty prompt has tokens");
        assert!(p.base.input_cost_usd > 0.0);
        let s = p.suggested.expect("gpt-5.5 has a down-route");
        assert_eq!(s.model, "gpt-5.4");
        assert!(
            s.input_cost_usd < p.base.input_cost_usd,
            "down-route must be cheaper"
        );
        assert!(p.savings_usd > 0.0 && p.savings_pct > 0.0);
    }

    #[test]
    fn project_unknown_model_errors() {
        assert!(project("hi", "totally-made-up-model").is_err());
    }

    #[test]
    fn no_downroute_model_has_no_suggestion_and_zero_savings() {
        // A priced model with no curated down-route (e.g. a mini) projects cost
        // but no suggestion — never a fabricated saving.
        let p = project("hello world", "gpt-5.4-mini").expect("mini is priced");
        assert!(p.suggested.is_none());
        assert_eq!(p.savings_usd, 0.0);
    }

    #[test]
    fn preview_json_roundtrips_to_a_projection() {
        let json = preview("Write a haiku about latency.", "claude-opus-4-8");
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert!(v["input_tokens"].as_u64().unwrap() > 0);
        assert_eq!(v["suggested"]["model"], "claude-haiku-4-5");
        assert!(v["savings_usd"].as_f64().unwrap() >= 0.0);
    }

    #[test]
    fn models_lists_flagships_first() {
        let json = models();
        let list: Vec<String> = serde_json::from_str(&json).unwrap();
        assert!(!list.is_empty());
        // The first entries are down-routeable flagships.
        assert!(DOWNROUTES
            .iter()
            .any(|(s, _)| list.first().map(|f| f == s).unwrap_or(false)));
    }

    #[test]
    fn fix_prompt_cache_payload_json_roundtrips() {
        let raw = r#"{"model":"gpt-5.5","messages":[{"role":"system","content":"Static prompt.\nToday is 2026-12-18."},{"role":"user","content":"Hi"}]}"#;
        let out_str = fix_prompt_cache_payload(raw);
        let v: serde_json::Value = serde_json::from_str(&out_str).unwrap();
        assert_eq!(v["ok"], true);
        assert!(v["fixed_payload_json"]
            .as_str()
            .unwrap()
            .contains("tt-cache-gpt-5-5-v1"));
        assert!(!v["applied_fixes"].as_array().unwrap().is_empty());
    }

    #[test]
    fn checked_in_pkg_dts_matches_wasm_bindgen_exports() {
        let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let lib_rs = std::fs::read_to_string(manifest_dir.join("src/lib.rs"))
            .expect("read crates/preview-wasm/src/lib.rs");

        let mut exports: Vec<String> = Vec::new();
        let mut armed = false;
        for line in lib_rs.lines() {
            let trimmed = line.trim();
            if trimmed == "#[cfg(test)]" {
                break;
            }
            if trimmed.starts_with("#[wasm_bindgen") {
                armed = true;
                continue;
            }
            if !armed {
                continue;
            }
            if trimmed.is_empty() || trimmed.starts_with("//") || trimmed.starts_with("#[") {
                continue;
            }
            if let Some(rest) = trimmed.strip_prefix("pub fn ") {
                if let Some(name) = rest
                    .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                    .next()
                    .filter(|s| !s.is_empty())
                {
                    exports.push(name.to_string());
                }
            }
            armed = false;
        }

        assert!(
            !exports.is_empty(),
            "expected at least one #[wasm_bindgen] pub fn in src/lib.rs"
        );
        for required in [
            "preview",
            "models",
            "inspect_prompt_cache",
            "fix_prompt_cache_payload",
        ] {
            assert!(
                exports.iter().any(|e| e == required),
                "expected #[wasm_bindgen] pub fn `{required}` in src/lib.rs, found {exports:?}"
            );
        }

        let dts_path = manifest_dir.join("pkg/tt_preview_wasm.d.ts");
        if !dts_path.exists() {
            // `crates/preview-wasm/pkg/.gitignore` ignores built wasm artifacts in
            // fresh CI checkouts unless `pkg/` is built or checked in; skip the
            // generated-bundle check only when `pkg/tt_preview_wasm.d.ts` is absent.
            return;
        }

        let pkg_dts = std::fs::read_to_string(&dts_path)
            .expect("read crates/preview-wasm/pkg/tt_preview_wasm.d.ts");
        let pkg_js = std::fs::read_to_string(manifest_dir.join("pkg/tt_preview_wasm.js"))
            .expect("read crates/preview-wasm/pkg/tt_preview_wasm.js");
        let wasm_meta = std::fs::metadata(manifest_dir.join("pkg/tt_preview_wasm_bg.wasm"))
            .expect("stat crates/preview-wasm/pkg/tt_preview_wasm_bg.wasm");

        assert!(
            wasm_meta.len() > 0 && wasm_meta.len() < 3_200_000,
            "pkg/tt_preview_wasm_bg.wasm size ({} bytes) must be non-empty and < 3.20 MB",
            wasm_meta.len()
        );

        for name in &exports {
            let sig = format!("export function {name}(");
            assert!(
                pkg_dts.contains(&sig),
                "pkg/tt_preview_wasm.d.ts is missing `{sig}` — rebuild crates/preview-wasm/pkg with wasm-bindgen + wasm-opt"
            );
            assert!(
                pkg_js.contains(&sig),
                "pkg/tt_preview_wasm.js is missing `{sig}` — rebuild crates/preview-wasm/pkg with wasm-bindgen + wasm-opt"
            );
        }
    }
}
