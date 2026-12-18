//! Lightweight embedded pricing catalog lookup for offline `tt-inspect`
//! cost-diff projections.
//!
//! Reads the single canonical `crates/shared/data/pricing.toml` table via
//! `include_str!` without pulling in async runtimes, TLS/HTTP stacks, or
//! provider adapters.

use std::collections::HashMap;
use std::sync::OnceLock;

/// Canonical provider lookup order matching `tt_preview::pricing::lookup`.
const PROVIDER_ORDER: [&str; 7] = [
    "anthropic",
    "openai",
    "gemini",
    "groq",
    "mistral",
    "together",
    "openrouter",
];

const PRICING_TOML: &str = include_str!("../../shared/data/pricing.toml");

#[derive(Debug, Clone)]
pub struct LookupHit {
    pub provider: &'static str,
    /// Input cost per million tokens (USD).
    pub input_per_m: f64,
    /// Output cost per million tokens (USD).
    pub output_per_m: f64,
}

#[derive(Debug, serde::Deserialize)]
struct RawCatalog {
    entry: Vec<RawEntry>,
}

#[derive(Debug, serde::Deserialize)]
struct RawEntry {
    provider: String,
    model: String,
    input_per_million: f64,
    output_per_million: f64,
    effective_at: String,
}

#[derive(Debug, Clone)]
struct RateSlot {
    effective_at: String,
    input_per_m: f64,
    output_per_m: f64,
}

fn catalog() -> &'static HashMap<(String, String), RateSlot> {
    static CATALOG: OnceLock<HashMap<(String, String), RateSlot>> = OnceLock::new();
    CATALOG.get_or_init(|| {
        let raw: RawCatalog = toml::from_str(PRICING_TOML)
            .expect("embedded crates/shared/data/pricing.toml must parse");
        let mut map: HashMap<(String, String), RateSlot> = HashMap::new();
        for entry in raw.entry {
            let key = (entry.provider, entry.model);
            let replace = match map.get(&key) {
                None => true,
                // RFC3339 UTC strings sort chronologically in lexicographic order.
                Some(existing) => entry.effective_at >= existing.effective_at,
            };
            if replace {
                map.insert(
                    key,
                    RateSlot {
                        effective_at: entry.effective_at,
                        input_per_m: entry.input_per_million,
                        output_per_m: entry.output_per_million,
                    },
                );
            }
        }
        map
    })
}

/// Resolve a model id to its latest canonical catalog rate in deterministic
/// provider priority order (`anthropic` → `openai` → `gemini` → …).
pub fn lookup(model: &str) -> Result<LookupHit, String> {
    let table = catalog();
    for provider in PROVIDER_ORDER {
        if let Some(slot) = table.get(&(provider.to_string(), model.to_string())) {
            return Ok(LookupHit {
                provider,
                input_per_m: slot.input_per_m,
                output_per_m: slot.output_per_m,
            });
        }
    }
    Err(format!("unknown model: {model}"))
}

/// Cost of a single call given token counts.
#[must_use]
pub fn cost_usd(input_tokens: u32, output_tokens: u32, hit: &LookupHit) -> f64 {
    let i = f64::from(input_tokens) * hit.input_per_m / 1_000_000.0;
    let o = f64::from(output_tokens) * hit.output_per_m / 1_000_000.0;
    i + o
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_catalog_resolves_major_models() {
        let claude = lookup("claude-sonnet-4-6").expect("claude-sonnet-4-6 in catalog");
        assert_eq!(claude.provider, "anthropic");
        assert!(claude.input_per_m > 0.0);

        let gpt = lookup("gpt-4o-mini").expect("gpt-4o-mini in catalog");
        assert_eq!(gpt.provider, "openai");
        assert!(gpt.input_per_m > 0.0);

        assert!(lookup("definitely-not-a-model-id").is_err());
    }

    #[test]
    fn cost_math_matches_expected() {
        let hit = LookupHit {
            provider: "test",
            input_per_m: 3.0,
            output_per_m: 15.0,
        };
        let c = cost_usd(1_000, 100, &hit);
        assert!((c - 0.0045).abs() < 1e-9);
    }
}
