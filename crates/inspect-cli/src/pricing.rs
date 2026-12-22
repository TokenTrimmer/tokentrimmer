//! Lightweight embedded pricing catalog lookup for offline `tt-inspect`
//! cost-diff projections.
//!
//! Reads the single canonical `crates/shared/data/pricing.toml` table via
//! `include_str!` without pulling in async runtimes, TLS/HTTP stacks, or
//! provider adapters.

use std::collections::{HashMap, HashSet};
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

/// Stable FNV-1a inventory ID for comparing embedded catalog builds, not an authenticity check.
pub(crate) fn catalog_id() -> u64 {
    PRICING_TOML.bytes().fold(0xcbf29ce484222325, |id, b| {
        (id ^ u64::from(b)).wrapping_mul(0x100000001b3)
    })
}

#[derive(Debug, Clone)]
pub struct LookupHit {
    pub provider: &'static str,
    /// Input cost per million tokens (USD).
    pub input_per_m: f64,
    /// Output cost per million tokens (USD).
    pub output_per_m: f64,
    /// Cached-read input cost per million tokens (USD), when published.
    pub cached_input_per_m: Option<f64>,
    /// Cache-write (5m / ephemeral creation) cost per million tokens (USD), when published.
    pub cache_write_per_m: Option<f64>,
    /// Minimum prefix length (tokens) before prompt caching activates, when published.
    pub prompt_cache_min_tokens: Option<u32>,
    /// True when the provider marked this model deprecated.
    pub deprecated: bool,
    /// RFC3339 timestamp when this rate was last verified against provider docs.
    pub verified_at: Option<String>,
    /// Provenance label or pricing-page URL for this rate.
    pub source: Option<String>,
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
    #[serde(default)]
    cached_input_per_million: Option<f64>,
    #[serde(default)]
    cache_write_per_million: Option<f64>,
    #[serde(default)]
    prompt_cache_min_tokens: Option<u32>,
    #[serde(default)]
    deprecated: bool,
    #[serde(default)]
    verified_at: Option<String>,
    #[serde(default)]
    source: Option<String>,
    effective_at: String,
}

#[derive(Debug, Clone)]
struct RateSlot {
    effective_at: String,
    input_per_m: f64,
    output_per_m: f64,
    cached_input_per_m: Option<f64>,
    cache_write_per_m: Option<f64>,
    prompt_cache_min_tokens: Option<u32>,
    deprecated: bool,
    verified_at: Option<String>,
    source: Option<String>,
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
                        cached_input_per_m: entry.cached_input_per_million,
                        cache_write_per_m: entry.cache_write_per_million,
                        prompt_cache_min_tokens: entry.prompt_cache_min_tokens,
                        deprecated: entry.deprecated,
                        verified_at: entry.verified_at,
                        source: entry.source,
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
                cached_input_per_m: slot.cached_input_per_m,
                cache_write_per_m: slot.cache_write_per_m,
                prompt_cache_min_tokens: slot.prompt_cache_min_tokens,
                deprecated: slot.deprecated,
                verified_at: slot.verified_at.clone(),
                source: slot.source.clone(),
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

/// Compute prompt-cache break-even turn counts `(turns_5m, turns_1h)` from a
/// catalog [`LookupHit`].
///
/// Returns the smallest integer turn count `T >= 2` (1 write turn + `T - 1`
/// cached read turns) where prompt caching is strictly cheaper than uncached
/// input billing. Returns `None` when the model does not publish a cached read
/// discount strictly below `input_per_m`.
///
/// `turns_1h` is `Some(...)` (using the standard 2.0× write multiplier) when
/// the catalog entry publishes an explicit `cache_write_per_m`, and `None`
/// otherwise (automatic/implicit caching with zero write surcharge).
#[must_use]
pub fn break_even_turns(hit: &LookupHit) -> Option<(u32, Option<u32>)> {
    let cached = hit.cached_input_per_m?;
    if !hit.input_per_m.is_finite()
        || hit.input_per_m <= 0.0
        || !cached.is_finite()
        || cached < 0.0
        || cached >= hit.input_per_m
    {
        return None;
    }

    let saving_per_read = hit.input_per_m - cached;
    let write_5m = hit
        .cache_write_per_m
        .filter(|w| w.is_finite() && *w > 0.0)
        .unwrap_or(hit.input_per_m);
    let turns_5m =
        1 + (((write_5m - hit.input_per_m).max(0.0) / saving_per_read) + 1e-9).floor() as u32 + 1;

    let turns_1h = if hit.cache_write_per_m.is_some() {
        let write_1h = 2.0 * hit.input_per_m;
        Some(
            1 + (((write_1h - hit.input_per_m).max(0.0) / saving_per_read) + 1e-9).floor() as u32
                + 1,
        )
    } else {
        None
    };

    Some((turns_5m, turns_1h))
}

/// Extract quoted string literals (`"..."`, `'...'`, `` `...` ``) and
/// model-like identifier tokens on a single source line, deduplicate exact
/// matches, and return matching embedded catalog entries in deterministic
/// left-to-right order.
#[must_use]
pub fn find_catalog_models_in_line(line: &str) -> Vec<(String, LookupHit)> {
    let mut candidates: Vec<(usize, String)> = Vec::new();
    let bytes = line.as_bytes();
    let len = bytes.len();

    // 1. Scan quoted string literals ("...", '...', `...`).
    let mut i = 0;
    while i < len {
        let quote = bytes[i];
        if quote == b'"' || quote == b'\'' || quote == b'`' {
            let content_start = i + 1;
            let mut j = content_start;
            while j < len {
                if bytes[j] == b'\\' && j + 1 < len {
                    j += 2;
                    continue;
                }
                if bytes[j] == quote {
                    break;
                }
                j += 1;
            }
            if j < len && bytes[j] == quote {
                let raw = line[content_start..j].trim();
                if !raw.is_empty() && !raw.contains(char::is_whitespace) {
                    candidates.push((content_start, raw.to_string()));
                }
                i = j + 1;
                continue;
            }
        }
        i += 1;
    }

    // 2. Scan unquoted / prose model-like identifier tokens `[A-Za-z0-9._/\-]+`
    //    containing at least one digit, `-`, or `/`.
    let is_model_char = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'/' | b'-');
    let mut k = 0;
    while k < len {
        if is_model_char(bytes[k]) {
            let start = k;
            while k < len && is_model_char(bytes[k]) {
                k += 1;
            }
            let raw = &line[start..k];
            let trimmed = raw.trim_end_matches('.');
            if !trimmed.is_empty()
                && trimmed
                    .bytes()
                    .any(|b| b.is_ascii_digit() || b == b'-' || b == b'/')
            {
                candidates.push((start, trimmed.to_string()));
            }
        } else {
            k += 1;
        }
    }

    candidates.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));

    let mut seen: HashSet<String> = HashSet::new();
    let mut out = Vec::new();
    for (_pos, model) in candidates {
        if seen.contains(&model) {
            continue;
        }
        if let Ok(hit) = lookup(&model) {
            seen.insert(model.clone());
            out.push((model, hit));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_catalog_resolves_major_models_and_cache_metadata() {
        let claude = lookup("claude-sonnet-4-6").expect("claude-sonnet-4-6 in catalog");
        assert_eq!(claude.provider, "anthropic");
        assert!(claude.input_per_m > 0.0);
        assert_eq!(claude.cached_input_per_m, Some(0.30));
        assert_eq!(claude.cache_write_per_m, Some(3.75));
        assert_eq!(claude.prompt_cache_min_tokens, Some(2048));
        assert!(!claude.deprecated);
        assert!(claude.verified_at.is_some());
        assert!(claude.source.is_some());

        let gpt = lookup("gpt-4o-mini").expect("gpt-4o-mini in catalog");
        assert_eq!(gpt.provider, "openai");
        assert!(gpt.input_per_m > 0.0);
        assert!(gpt.deprecated);
        assert_eq!(gpt.cached_input_per_m, Some(0.075));
        assert_eq!(gpt.cache_write_per_m, None);
        assert_eq!(gpt.prompt_cache_min_tokens, Some(1024));

        let gpt54 = lookup("gpt-5.4").expect("gpt-5.4 in catalog");
        assert!(!gpt54.deprecated);
        assert_eq!(gpt54.cached_input_per_m, Some(0.25));
        assert_eq!(gpt54.cache_write_per_m, None);

        assert!(lookup("definitely-not-a-model-id").is_err());
    }

    #[test]
    fn cost_math_matches_expected() {
        let hit = LookupHit {
            provider: "test",
            input_per_m: 3.0,
            output_per_m: 15.0,
            cached_input_per_m: Some(0.30),
            cache_write_per_m: Some(3.75),
            prompt_cache_min_tokens: Some(2048),
            deprecated: false,
            verified_at: None,
            source: None,
        };
        let c = cost_usd(1_000, 100, &hit);
        assert!((c - 0.0045).abs() < 1e-9);
    }

    #[test]
    fn break_even_turns_matches_anthropic_openai_and_uncacheable_models() {
        // Anthropic 1.25x 5m write / 0.10x cached read -> 5m: 2 turns, 1h (2.0x): 3 turns.
        let sonnet = lookup("claude-sonnet-4-6").unwrap();
        assert_eq!(break_even_turns(&sonnet), Some((2, Some(3))));

        // OpenAI implicit caching (no write surcharge, 0.10x cached read) -> 2 turns, no 1h tier.
        let gpt54 = lookup("gpt-5.4").unwrap();
        assert_eq!(break_even_turns(&gpt54), Some((2, None)));

        // Gemini implicit caching -> 2 turns, no 1h tier.
        let gemini = lookup("gemini-3.5-flash").unwrap();
        assert_eq!(break_even_turns(&gemini), Some((2, None)));

        // Pro model with no cached rate -> None.
        let pro = lookup("gpt-5.5-pro").unwrap();
        assert_eq!(break_even_turns(&pro), None);

        // Exact tie boundary: input 1.0, cached 0.5, write 1.5 -> 5m needs 3 turns (strictly < 3.0),
        // 1h (write 2.0) needs 4 turns (strictly < 4.0).
        let boundary = LookupHit {
            provider: "test",
            input_per_m: 1.0,
            output_per_m: 5.0,
            cached_input_per_m: Some(0.5),
            cache_write_per_m: Some(1.5),
            prompt_cache_min_tokens: None,
            deprecated: false,
            verified_at: None,
            source: None,
        };
        assert_eq!(break_even_turns(&boundary), Some((3, Some(4))));
    }

    #[test]
    fn find_catalog_models_in_line_extracts_quoted_unquoted_and_deduplicates_deterministically() {
        let line = r#"const models = ["claude-sonnet-4-6", 'gpt-5.4', `gemini-3.5-flash`, "claude-sonnet-4-6", "not-a-model"];"#;
        let found = find_catalog_models_in_line(line);
        let ids: Vec<&str> = found.iter().map(|(id, _)| id.as_str()).collect();
        assert_eq!(
            ids,
            vec!["claude-sonnet-4-6", "gpt-5.4", "gemini-3.5-flash"]
        );

        let env_line = "OPENAI_MODEL=gpt-5.4 # fallback anthropic/claude-sonnet-4.6.";
        let env_found = find_catalog_models_in_line(env_line);
        let env_ids: Vec<&str> = env_found.iter().map(|(id, _)| id.as_str()).collect();
        assert_eq!(env_ids, vec!["gpt-5.4", "anthropic/claude-sonnet-4.6"]);

        assert!(find_catalog_models_in_line("let x = 42; // nothing here").is_empty());
    }
}
