//! Rule: `gemini-cached-content-excessive-ttl`
//!
//! Detects Google Gemini `caches.create(...)` and `CachedContent.create(...)`
//! calls that either:
//! 1. Omit `ttl` (and `expire_time` / `expireTime`), OR
//! 2. Set a literal `ttl` strictly greater than `3600s` (1 hour), such as
//!    `"86400s"`, `"7200s"`, `"24h"`, or `datetime.timedelta(hours=24)`.
//!
//! Gemini context caches bill hourly per-million-token storage continuously for
//! the entire TTL window even when idle.

use tt_inspect_core::ast::call_sites;
use tt_inspect_core::parse::parse_cached;
use tt_inspect_core::tree_sitter::Node;
use tt_inspect_core::{Finding, Language, Rule, Severity};

use super::ast_util::{
    collect_matching_call_nodes, find_pair_in_map, find_top_level_arg, has_opaque_spread_or_splat,
    is_nullish_literal, is_test_fixture, looks_like_gemini_sdk, non_comment_named_children,
    parse_unsigned_int_literal, plain_string_literal_value, unwrap_wrappers, ArgMatch,
};

/// Maximum recommended literal TTL in seconds (1 hour = 3600s).
pub const MAX_SAFE_GEMINI_CACHE_TTL_SECS: f64 = 3_600.0;

/// Fires on Google Gemini `caches.create(...)` / `CachedContent.create(...)`
/// calls omitting `ttl` (and `expire_time`/`expireTime`) or setting a literal
/// `ttl > 3600s`.
pub struct GeminiCachedContentExcessiveTtlRule;

impl GeminiCachedContentExcessiveTtlRule {
    /// Create a new instance of this rule.
    pub fn new() -> Self {
        Self
    }
}

impl Default for GeminiCachedContentExcessiveTtlRule {
    fn default() -> Self {
        Self::new()
    }
}

fn looks_like_gemini_caching_sdk(source: &str) -> bool {
    looks_like_gemini_sdk(source)
        || source.contains("vertexai.caching")
        || source.contains("vertexai.preview")
        || source.contains("from vertexai")
        || source.contains("CreateCachedContentConfig")
}

fn is_gemini_cache_create_callee(callee: &str, _call_text: &str) -> bool {
    callee == "caches.create"
        || callee.ends_with(".caches.create")
        || callee == "CachedContent.create"
        || callee.ends_with(".CachedContent.create")
}

/// Parse a literal protobuf / human duration string (e.g. `"86400s"`,
/// `"7200s"`, `"2h"`, `"90m"`, `"1d"`) into seconds.
pub fn parse_duration_string_seconds(raw: &str) -> Option<f64> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    let lower = s.to_ascii_lowercase();
    let (num_str, multiplier) = if let Some(prefix) = lower.strip_suffix("ms") {
        (prefix, 0.001)
    } else if let Some(prefix) = lower.strip_suffix('s') {
        (prefix, 1.0)
    } else if let Some(prefix) = lower.strip_suffix('m') {
        (prefix, 60.0)
    } else if let Some(prefix) = lower.strip_suffix('h') {
        (prefix, 3_600.0)
    } else if let Some(prefix) = lower.strip_suffix('d') {
        (prefix, 86_400.0)
    } else {
        return None;
    };

    let cleaned = num_str.trim().trim_start_matches('+');
    if cleaned.is_empty() || cleaned.starts_with('-') {
        return None;
    }
    let value: f64 = cleaned.parse().ok()?;
    if !value.is_finite() || value < 0.0 {
        return None;
    }
    Some(value * multiplier)
}

fn parse_python_nonneg_number(node: Node<'_>, source: &str) -> Option<f64> {
    let node = unwrap_wrappers(node);
    if !matches!(node.kind(), "integer" | "float") {
        return None;
    }
    let raw = node.utf8_text(source.as_bytes()).ok()?.trim();
    let cleaned: String = raw.chars().filter(|&c| c != '_').collect();
    let val: f64 = cleaned.parse().ok()?;
    if val.is_finite() && val >= 0.0 {
        Some(val)
    } else {
        None
    }
}

/// Parse a literal Python `datetime.timedelta(...)` or `timedelta(...)` call
/// into total seconds. Returns `None` if any argument is non-literal or dynamic.
fn parse_python_timedelta_seconds(call: Node<'_>, source: &str) -> Option<f64> {
    if call.kind() != "call" {
        return None;
    }
    let bytes = source.as_bytes();
    let callee = call
        .child_by_field_name("function")?
        .utf8_text(bytes)
        .ok()?
        .trim();
    if callee != "timedelta" && !callee.ends_with(".timedelta") {
        return None;
    }
    let args = call.child_by_field_name("arguments")?;
    let children = non_comment_named_children(args);
    if children.is_empty() {
        return Some(0.0);
    }

    // Standard positional parameter order for `datetime.timedelta`:
    // (days=0, seconds=0, microseconds=0, milliseconds=0, minutes=0, hours=0, weeks=0)
    const POSITIONAL_MULTIPLIERS: &[f64] =
        &[86_400.0, 1.0, 0.000_001, 0.001, 60.0, 3_600.0, 604_800.0];

    let mut total_secs = 0.0_f64;
    let mut pos_idx = 0usize;

    for child in children {
        match child.kind() {
            "keyword_argument" => {
                let name = child
                    .child_by_field_name("name")?
                    .utf8_text(bytes)
                    .ok()?
                    .trim();
                let val_node = child.child_by_field_name("value")?;
                let num = parse_python_nonneg_number(val_node, source)?;
                let mult = match name {
                    "weeks" => 604_800.0,
                    "days" => 86_400.0,
                    "hours" => 3_600.0,
                    "minutes" => 60.0,
                    "seconds" => 1.0,
                    "milliseconds" => 0.001,
                    "microseconds" => 0.000_001,
                    _ => return None,
                };
                total_secs += num * mult;
            }
            "dictionary_splat" | "list_splat" => return None,
            _ => {
                let mult = *POSITIONAL_MULTIPLIERS.get(pos_idx)?;
                let num = parse_python_nonneg_number(child, source)?;
                total_secs += num * mult;
                pos_idx += 1;
            }
        }
    }

    Some(total_secs)
}

/// Extract total seconds from a literal `ttl` AST expression, or `None` when
/// the expression is dynamic/unrecognized.
fn parse_ttl_expr_seconds(node: Node<'_>, source: &str, language: Language) -> Option<f64> {
    let inner = unwrap_wrappers(node);
    if let Some(s) = plain_string_literal_value(inner, source, language) {
        return parse_duration_string_seconds(s);
    }
    if let Some(n) = parse_unsigned_int_literal(inner, source, language) {
        return Some(n as f64);
    }
    if language == Language::Python {
        if let Some(secs) = parse_python_timedelta_seconds(inner, source) {
            return Some(secs);
        }
    }
    None
}

#[derive(Debug, Clone)]
enum TtlIssue {
    Omitted,
    Excessive { raw: String, seconds: f64 },
}

fn find_arg_in_config_or_call<'a>(
    call: Node<'a>,
    config_container: Option<(Node<'a>, bool)>,
    source: &'a str,
    language: Language,
    names: &[&str],
) -> Option<ArgMatch<'a>> {
    if let Some((cfg, is_map)) = config_container {
        let found = if is_map {
            find_pair_in_map(cfg, source, names)
        } else {
            find_top_level_arg(cfg, source, language, names)
        };
        if found.is_some() {
            return found;
        }
    }
    find_top_level_arg(call, source, language, names)
}

/// Resolve an explicit `config` argument inside `caches.create(...)`.
/// Returns:
/// - `Ok(Some((node, is_map)))` when an unambiguous inline `config` literal/call exists,
/// - `Ok(None)` when no `config` argument is present (or it is nullish),
/// - `Err(())` when `config` is a dynamic variable, spread, or opaque expression.
fn resolve_inline_config<'a>(
    call: Node<'a>,
    source: &'a str,
    language: Language,
) -> Result<Option<(Node<'a>, bool)>, ()> {
    let Some(cfg_match) = find_top_level_arg(call, source, language, &["config"]) else {
        return Ok(None);
    };
    let ArgMatch::Value(cfg_val) = cfg_match else {
        return Err(());
    };
    if is_nullish_literal(cfg_val, source, language) {
        return Ok(None);
    }
    let inner = unwrap_wrappers(cfg_val);
    match language {
        Language::Python => match inner.kind() {
            "dictionary" => {
                if non_comment_named_children(inner)
                    .iter()
                    .any(|c| c.kind() == "dictionary_splat")
                {
                    return Err(());
                }
                Ok(Some((inner, true)))
            }
            "call" => {
                let callee = inner
                    .child_by_field_name("function")
                    .and_then(|f| f.utf8_text(source.as_bytes()).ok())
                    .map(str::trim)
                    .unwrap_or("");
                let is_known_cfg = callee == "dict"
                    || callee == "CreateCachedContentConfig"
                    || callee.ends_with(".CreateCachedContentConfig");
                if !is_known_cfg || has_opaque_spread_or_splat(inner, Language::Python) {
                    return Err(());
                }
                Ok(Some((inner, false)))
            }
            _ => Err(()),
        },
        Language::Typescript | Language::Javascript => {
            if inner.kind() != "object" {
                return Err(());
            }
            if non_comment_named_children(inner)
                .iter()
                .any(|c| c.kind() == "spread_element")
            {
                return Err(());
            }
            Ok(Some((inner, true)))
        }
        Language::Markdown => Err(()),
    }
}

fn inspect_gemini_cache_call(call: Node<'_>, source: &str, language: Language) -> Option<TtlIssue> {
    let args = call.child_by_field_name("arguments")?;
    if non_comment_named_children(args).is_empty() {
        return None;
    }
    if has_opaque_spread_or_splat(call, language) {
        return None;
    }

    let Ok(config_container) = resolve_inline_config(call, source, language) else {
        return None;
    };

    // 1. Inspect `ttl` if provided.
    match find_arg_in_config_or_call(call, config_container, source, language, &["ttl"]) {
        Some(ArgMatch::JsShorthand) => return None,
        Some(ArgMatch::Value(val)) if !is_nullish_literal(val, source, language) => {
            if let Some(secs) = parse_ttl_expr_seconds(val, source, language) {
                if secs > MAX_SAFE_GEMINI_CACHE_TTL_SECS {
                    let raw = val
                        .utf8_text(source.as_bytes())
                        .unwrap_or("ttl")
                        .trim()
                        .to_string();
                    return Some(TtlIssue::Excessive { raw, seconds: secs });
                }
            }
            // Either safely bounded (<= 3600s) or dynamic expression — do not false-positive.
            return None;
        }
        Some(ArgMatch::Value(_)) | None => {}
    }

    // 2. Skip when `expire_time` / `expireTime` is explicitly configured.
    match find_arg_in_config_or_call(
        call,
        config_container,
        source,
        language,
        &["expire_time", "expireTime"],
    ) {
        Some(ArgMatch::JsShorthand) => return None,
        Some(ArgMatch::Value(val)) if !is_nullish_literal(val, source, language) => return None,
        _ => {}
    }

    Some(TtlIssue::Omitted)
}

impl Rule for GeminiCachedContentExcessiveTtlRule {
    fn id(&self) -> &'static str {
        "gemini-cached-content-excessive-ttl"
    }

    fn severity(&self) -> Severity {
        Severity::Medium
    }

    fn supported_languages(&self) -> &'static [Language] {
        &[Language::Python, Language::Typescript, Language::Javascript]
    }

    fn check(&self, source: &str, language: Language, path: &str) -> Vec<Finding> {
        if is_test_fixture(path) {
            return vec![];
        }
        if !looks_like_gemini_caching_sdk(source)
            || (!source.contains("caches.create") && !source.contains("CachedContent.create"))
        {
            return vec![];
        }

        let Ok(tree) = parse_cached(source, language) else {
            return vec![];
        };

        let calls = call_sites(&tree, source);
        if !calls
            .iter()
            .any(|c| is_gemini_cache_create_callee(&c.callee, &c.text))
        {
            return vec![];
        }

        let mut findings = Vec::new();
        for call in collect_matching_call_nodes(&tree, source, is_gemini_cache_create_callee) {
            let Some(issue) = inspect_gemini_cache_call(call.node, source, language) else {
                continue;
            };

            let callee = call.callee;
            let (message, fix_hint) = match issue {
                TtlIssue::Omitted => {
                    let hint = match language {
                        Language::Python => {
                            "Set an explicit short `ttl=\"3600s\"` (or `expire_time`) on Gemini \
                             context caches so idle cached tokens do not accrue continuous hourly \
                             storage charges."
                                .to_string()
                        }
                        _ => "Set an explicit short `ttl: \"3600s\"` (or `expireTime`) on Gemini \
                             context caches so idle cached tokens do not accrue continuous hourly \
                             storage charges."
                            .to_string(),
                    };
                    (
                        format!(
                            "Gemini {callee}() omits `ttl` and `expire_time`/`expireTime`. \
                             Gemini bills context-cache storage continuously per million tokens \
                             per hour; always set an explicit bounded TTL (<= 3600s)."
                        ),
                        hint,
                    )
                }
                TtlIssue::Excessive { raw, seconds } => {
                    let hours = seconds / 3_600.0;
                    let hint = match language {
                        Language::Python => {
                            "Reduce `ttl` to `\"3600s\"` (or `datetime.timedelta(hours=1)`) and \
                             refresh caches on demand instead of paying continuous multi-hour \
                             storage fees."
                                .to_string()
                        }
                        _ => "Reduce `ttl` to `\"3600s\"` (1 hour) and refresh caches on demand \
                             instead of paying continuous multi-hour storage fees."
                            .to_string(),
                    };
                    (
                        format!(
                            "Gemini {callee}() sets `ttl` to {raw} (~{hours:.1}h, > 3600s). \
                             Gemini bills cached-content storage continuously per hour even when \
                             idle."
                        ),
                        hint,
                    )
                }
            };

            findings.push(Finding {
                rule_id: self.id().to_string(),
                severity: self.severity(),
                file: path.to_string(),
                line: call.line,
                message,
                confidence: 0.90,
                fix_hint: Some(fix_hint),
            });
        }

        findings
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_omitted_and_excessive_ttl_in_python_and_ts() {
        let rule = GeminiCachedContentExcessiveTtlRule::new();

        let py_excessive_str = r#"
from google import genai
from google.genai import types

client = genai.Client()
cache = client.caches.create(
    model="gemini-2.5-pro",
    config=types.CreateCachedContentConfig(
        contents=["large corpus"],
        ttl="86400s",
    ),
)
"#;
        let f1 = rule.check(py_excessive_str, Language::Python, "/src/cache.py");
        assert_eq!(f1.len(), 1);
        assert_eq!(f1[0].rule_id, "gemini-cached-content-excessive-ttl");
        assert_eq!(f1[0].severity, Severity::Medium);

        let py_timedelta = r#"
import datetime
from google.generativeai import caching

cache = caching.CachedContent.create(
    model="models/gemini-2.5-pro",
    contents=["manual"],
    ttl=datetime.timedelta(hours=24),
)
"#;
        assert_eq!(
            rule.check(py_timedelta, Language::Python, "/src/cache.py")
                .len(),
            1
        );

        let ts_omitted = r#"
import { GoogleGenAI } from "@google/genai";

const ai = new GoogleGenAI({});
const cache = await ai.caches.create({
  model: "gemini-2.5-pro",
  config: {
    contents: ["large corpus"],
  },
});
"#;
        assert_eq!(
            rule.check(ts_omitted, Language::Typescript, "/src/cache.ts")
                .len(),
            1
        );
    }

    #[test]
    fn negative_cases_have_zero_false_positives() {
        let rule = GeminiCachedContentExcessiveTtlRule::new();

        // Exactly 3600s boundary is safe.
        let py_ok = r#"
from google import genai
from google.genai import types
client = genai.Client()
client.caches.create(
    model="gemini-2.5-pro",
    config=types.CreateCachedContentConfig(contents=["doc"], ttl="3600s"),
)
"#;
        assert!(rule
            .check(py_ok, Language::Python, "/src/cache.py")
            .is_empty());

        // timedelta(hours=1) == 3600s is safe.
        let py_td_ok = r#"
import datetime
from google.generativeai import caching
caching.CachedContent.create(
    model="models/gemini-2.5-pro",
    contents=["doc"],
    ttl=datetime.timedelta(hours=1),
)
"#;
        assert!(rule
            .check(py_td_ok, Language::Python, "/src/cache.py")
            .is_empty());

        // expireTime configured in TS.
        let ts_expire = r#"
import { GoogleGenAI } from "@google/genai";
const ai = new GoogleGenAI({});
await ai.caches.create({
  model: "gemini-2.5-pro",
  config: {
    contents: ["doc"],
    expireTime: "2026-12-19T12:00:00Z",
  },
});
"#;
        assert!(rule
            .check(ts_expire, Language::Typescript, "/src/cache.ts")
            .is_empty());

        // Dynamic config or ttl variable skipped.
        let ts_dyn = r#"
import { GoogleGenAI } from "@google/genai";
const ai = new GoogleGenAI({});
await ai.caches.create({ model: "gemini-2.5-pro", config: cacheConfig });
"#;
        assert!(rule
            .check(ts_dyn, Language::Typescript, "/src/cache.ts")
            .is_empty());
    }
}
