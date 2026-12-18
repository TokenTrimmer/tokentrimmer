//! Rule: `cache-non-deterministic-tools`
//!
//! Detects Anthropic (`messages.create` / `messages.stream`) and OpenAI
//! (`chat.completions.create` / `responses.create`) calls that pass a `tools`
//! argument constructed dynamically in a way that produces unstable ordering or
//! per-turn mutations (unsorted dict/set iteration, `.filter(...)`, conditional
//! list comprehensions, or conditional array spreads).
//!
//! Provider prompt caches key on an exact serialized prefix, which starts with
//! tool schemas. Mutating or reordering `tools` across turns silently busts the
//! prompt cache on every request.

use std::sync::OnceLock;

use regex::Regex;
use tt_inspect_core::ast::call_sites;
use tt_inspect_core::parse::parse_cached;
use tt_inspect_core::{Finding, Language, Rule, Severity};

/// Fires when an Anthropic or OpenAI LLM call passes a dynamically constructed,
/// unsorted `tools` argument that can vary or reorder across turns.
pub struct CacheNonDeterministicToolsRule;

impl CacheNonDeterministicToolsRule {
    /// Create a new instance of this rule.
    pub fn new() -> Self {
        Self
    }
}

impl Default for CacheNonDeterministicToolsRule {
    fn default() -> Self {
        Self::new()
    }
}

fn is_test_fixture(path: &str) -> bool {
    path.contains("/tests/")
        || path.contains("/should-detect/")
        || path.contains("/should-not-detect/")
}

fn is_target_callee(callee: &str) -> bool {
    callee.ends_with("messages.create")
        || callee.ends_with("messages.stream")
        || callee.ends_with("chat.completions.create")
        || callee.ends_with("responses.create")
}

/// Skip a string literal starting at `bytes[i]`, returning the byte index just
/// past its closing quote (or `bytes.len()` if unclosed).
fn skip_string_literal(bytes: &[u8], i: usize, language: Language) -> usize {
    let len = bytes.len();
    let b = bytes[i];
    if language == Language::Python
        && i + 2 < len
        && ((b == b'"' && bytes[i + 1] == b'"' && bytes[i + 2] == b'"')
            || (b == b'\'' && bytes[i + 1] == b'\'' && bytes[i + 2] == b'\''))
    {
        let mut j = i + 3;
        while j < len {
            if bytes[j] == b'\\' && j + 1 < len {
                j += 2;
            } else if j + 2 < len && bytes[j] == b && bytes[j + 1] == b && bytes[j + 2] == b {
                return j + 3;
            } else {
                j += 1;
            }
        }
        return len;
    }

    let mut j = i + 1;
    while j < len {
        if bytes[j] == b'\\' && j + 1 < len {
            j += 2;
        } else if bytes[j] == b {
            return j + 1;
        } else {
            j += 1;
        }
    }
    len
}

/// Skip a comment starting at `bytes[i]`, returning the byte index after the
/// comment, or `None` if `bytes[i]` does not start a comment.
fn try_skip_comment(bytes: &[u8], i: usize, language: Language) -> Option<usize> {
    let len = bytes.len();
    let b = bytes[i];
    if language == Language::Python && b == b'#' {
        let mut j = i + 1;
        while j < len && bytes[j] != b'\n' {
            j += 1;
        }
        return Some(j);
    }
    if language != Language::Python && b == b'/' && i + 1 < len && bytes[i + 1] == b'/' {
        let mut j = i + 2;
        while j < len && bytes[j] != b'\n' {
            j += 1;
        }
        return Some(j);
    }
    if language != Language::Python && b == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
        let mut j = i + 2;
        while j + 1 < len && !(bytes[j] == b'*' && bytes[j + 1] == b'/') {
            j += 1;
        }
        return Some(if j + 1 < len { j + 2 } else { len });
    }
    None
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// Extract the top-level `tools` argument expression from a call span
/// (`tools=<expr>` in Python, `tools: <expr>` or `"tools": <expr>` in JS/TS or
/// Python dicts). Only inspects top-level argument / payload-object depth so a
/// nested `"tools"` field inside a tool's own JSON schema is never confused with
/// the request's `tools` parameter.
fn extract_tools_arg(call_text: &str, language: Language) -> Option<String> {
    let bytes = call_text.as_bytes();
    let len = bytes.len();
    let open_paren = call_text.find('(')?;

    let mut i = open_paren + 1;
    let mut paren = 1usize;
    let mut brace = 0usize;
    let mut bracket = 0usize;

    while i < len && paren > 0 {
        if let Some(next) = try_skip_comment(bytes, i, language) {
            i = next;
            continue;
        }

        let b = bytes[i];

        // Check for top-level `tools=` / `tools:` / `"tools":` / `'tools':`.
        if bracket == 0 && paren == 1 && brace <= 1 {
            let key_after = if b == b'"' || b == b'\'' {
                let q = b;
                if i + 7 <= len && &bytes[i + 1..i + 6] == b"tools" && bytes[i + 6] == q {
                    Some(i + 7)
                } else {
                    None
                }
            } else if i + 5 <= len
                && &bytes[i..i + 5] == b"tools"
                && (i == 0 || !is_ident_byte(bytes[i - 1]))
                && (i + 5 == len || !is_ident_byte(bytes[i + 5]))
            {
                Some(i + 5)
            } else {
                None
            };

            if let Some(mut j) = key_after {
                while j < len && bytes[j].is_ascii_whitespace() {
                    j += 1;
                }
                let is_sep = if j < len && bytes[j] == b':' {
                    true
                } else {
                    language == Language::Python
                        && j < len
                        && bytes[j] == b'='
                        && (j + 1 >= len || bytes[j + 1] != b'=')
                };

                if is_sep {
                    let val_start = j + 1;
                    let mut k = val_start;
                    let mut vp = 0usize;
                    let mut vb = 0usize;
                    let mut vk = 0usize;

                    while k < len {
                        if let Some(next) = try_skip_comment(bytes, k, language) {
                            k = next;
                            continue;
                        }
                        let c = bytes[k];
                        if c == b'"' || c == b'\'' || (language != Language::Python && c == b'`') {
                            k = skip_string_literal(bytes, k, language);
                            continue;
                        }
                        if vp == 0 && vb == 0 && vk == 0 && matches!(c, b',' | b')' | b'}') {
                            break;
                        }
                        match c {
                            b'(' => vp += 1,
                            b')' => vp = vp.saturating_sub(1),
                            b'{' => vb += 1,
                            b'}' => vb = vb.saturating_sub(1),
                            b'[' => vk += 1,
                            b']' => vk = vk.saturating_sub(1),
                            _ => {}
                        }
                        k += 1;
                    }

                    let expr = call_text[val_start..k].trim();
                    if !expr.is_empty() {
                        return Some(expr.to_string());
                    }
                    return None;
                }
            }
        }

        if b == b'"' || b == b'\'' || (language != Language::Python && b == b'`') {
            i = skip_string_literal(bytes, i, language);
            continue;
        }

        match b {
            b'(' => paren += 1,
            b')' => paren = paren.saturating_sub(1),
            b'{' => brace += 1,
            b'}' => brace = brace.saturating_sub(1),
            b'[' => bracket += 1,
            b']' => bracket = bracket.saturating_sub(1),
            _ => {}
        }
        i += 1;
    }

    None
}

/// Remove comments and replace string-literal contents with empty quotes so
/// prose inside tool descriptions (e.g. `"Search docs for items if needed"`)
/// never matches code-structure patterns.
fn strip_strings_and_comments(src: &str, language: Language) -> String {
    let bytes = src.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut i = 0;

    while i < len {
        if let Some(next) = try_skip_comment(bytes, i, language) {
            out.push(' ');
            i = next;
            continue;
        }

        let b = bytes[i];
        if b == b'"' || b == b'\'' || (language != Language::Python && b == b'`') {
            let next = skip_string_literal(bytes, i, language);
            out.push(b as char);
            out.push(b as char);
            i = next;
            continue;
        }

        let ch = src[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }

    out
}

fn py_sorted_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\bsorted\s*\(").expect("py sorted regex is valid"))
}

fn js_sorted_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\.(?:sort|toSorted)\s*\(").expect("js sort regex is valid"))
}

fn values_call_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\.values\s*\(\s*\)").expect("values regex is valid"))
}

fn py_set_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\bset\s*\(").expect("py set regex is valid"))
}

fn py_filter_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\bfilter\s*\(").expect("py filter regex is valid"))
}

fn py_for_in_if_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?s)\bfor\b.+\bin\b.+\bif\b").expect("py comprehension regex is valid")
    })
}

fn js_object_values_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\bObject\.values\s*\(").expect("Object.values regex is valid"))
}

fn js_new_set_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\bnew\s+Set\s*\(").expect("new Set regex is valid"))
}

fn js_filter_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\.filter\s*\(").expect("js filter regex is valid"))
}

/// Returns `true` when `cleaned` contains a conditional array spread such as
/// `...(cond ? [tool] : [])` or `...(cond && extraTools || [])`.
fn has_js_conditional_spread(cleaned: &str) -> bool {
    let bytes = cleaned.as_bytes();
    let len = bytes.len();
    let mut i = 0;

    while i + 3 < len {
        if &bytes[i..i + 3] == b"..." {
            let mut j = i + 3;
            while j < len && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if j < len && bytes[j] == b'(' {
                let start = j + 1;
                let mut depth = 1usize;
                let mut k = start;
                while k < len && depth > 0 {
                    match bytes[k] {
                        b'(' => depth += 1,
                        b')' => depth -= 1,
                        _ => {}
                    }
                    k += 1;
                }
                let inner = &cleaned[start..k.saturating_sub(1)];
                if inner.contains('?') || inner.contains("&&") {
                    return true;
                }
            }
            i += 3;
        } else {
            i += 1;
        }
    }
    false
}

/// Inspect a cleaned `tools` argument expression and return a short explanation
/// if it constructs tools non-deterministically or mutates them dynamically.
fn classify_non_deterministic_tools(tools_expr: &str, language: Language) -> Option<&'static str> {
    let cleaned = strip_strings_and_comments(tools_expr, language);
    let trimmed = cleaned.trim();

    match language {
        Language::Python => {
            if py_sorted_regex().is_match(trimmed) {
                return None;
            }
            if py_set_regex().is_match(trimmed) {
                return Some("unordered `set(...)` iteration");
            }
            if values_call_regex().is_match(trimmed) {
                return Some("unsorted dict `.values()` iteration");
            }
            if py_filter_regex().is_match(trimmed) {
                return Some("dynamic `filter(...)` over tools");
            }
            if (trimmed.starts_with('[') || trimmed.starts_with("list("))
                && py_for_in_if_regex().is_match(trimmed)
            {
                return Some("conditional list comprehension `[... for ... if ...]`");
            }
            None
        }
        Language::Typescript | Language::Javascript => {
            if js_sorted_regex().is_match(trimmed) {
                return None;
            }
            if js_new_set_regex().is_match(trimmed) {
                return Some("unordered `new Set(...)` iteration");
            }
            if js_object_values_regex().is_match(trimmed) {
                return Some("unsorted `Object.values(...)` iteration");
            }
            if values_call_regex().is_match(trimmed) {
                return Some("unsorted `.values()` map/set iteration");
            }
            if js_filter_regex().is_match(trimmed) {
                return Some("dynamic `.filter(...)` over tools");
            }
            if trimmed.starts_with('[') && has_js_conditional_spread(trimmed) {
                return Some("conditional array spread `...(cond ? ... : ...)`");
            }
            None
        }
        Language::Markdown => None,
    }
}

impl Rule for CacheNonDeterministicToolsRule {
    fn id(&self) -> &'static str {
        "cache-non-deterministic-tools"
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

        if !source.contains("tools") {
            return vec![];
        }

        let has_target_call = source.contains("messages.create")
            || source.contains("messages.stream")
            || source.contains("chat.completions.create")
            || source.contains("responses.create");
        if !has_target_call {
            return vec![];
        }

        let Ok(tree) = parse_cached(source, language) else {
            return vec![];
        };

        let mut findings = Vec::new();
        for call in call_sites(&tree, source) {
            if !is_target_callee(&call.callee) {
                continue;
            }

            let Some(tools_expr) = extract_tools_arg(&call.text, language) else {
                continue;
            };

            let Some(reason) = classify_non_deterministic_tools(&tools_expr, language) else {
                continue;
            };

            let callee = &call.callee;
            findings.push(Finding {
                rule_id: self.id().to_string(),
                severity: self.severity(),
                file: path.to_string(),
                line: call.line,
                message: format!(
                    "LLM call {callee}() builds `tools` dynamically via {reason}. Unstable tool \
                     ordering or per-turn tool changes alter the serialized prefix and silently \
                     bust Anthropic/OpenAI prompt caches on every turn."
                ),
                confidence: 0.85,
                fix_hint: Some(
                    "Sort tools deterministically by name (e.g. `sorted(tools, key=lambda t: \
                     t[\"name\"])` in Python or `[...tools].sort((a, b) => \
                     a.name.localeCompare(b.name))` in TS/JS) and keep the tool array stable \
                     across turns, or enable lossless gateway canonicalization via \
                     `X-TokenTrimmer-Canonicalize-Tools: 1`."
                        .to_string(),
                ),
            });
        }

        findings
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn python_detects_dict_values_and_set_and_conditional_comp() {
        let rule = CacheNonDeterministicToolsRule::new();

        let py_values = r#"
import anthropic
client = anthropic.Anthropic()
client.messages.create(
    model="claude-sonnet-4-6",
    max_tokens=512,
    tools=list(tool_registry.values()),
    messages=msgs,
)
"#;
        let f1 = rule.check(py_values, Language::Python, "/src/agent.py");
        assert_eq!(f1.len(), 1);
        assert_eq!(f1[0].rule_id, "cache-non-deterministic-tools");
        assert_eq!(f1[0].severity, Severity::Medium);

        let py_set = r#"
from openai import OpenAI
client = OpenAI()
client.chat.completions.create(
    model="gpt-5.4",
    tools=[*set(active_tools)],
    messages=msgs,
)
"#;
        assert_eq!(
            rule.check(py_set, Language::Python, "/src/agent.py").len(),
            1
        );

        let py_comp = r#"
from openai import OpenAI
client = OpenAI()
client.responses.create(
    model="gpt-5.4",
    tools=[t for t in ALL_TOOLS if t["enabled"]],
    input="hello",
)
"#;
        assert_eq!(
            rule.check(py_comp, Language::Python, "/src/agent.py").len(),
            1
        );
    }

    #[test]
    fn typescript_detects_object_values_set_filter_and_conditional_spread() {
        let rule = CacheNonDeterministicToolsRule::new();

        let ts_obj_values = r#"
import Anthropic from "@anthropic-ai/sdk";
const client = new Anthropic();
await client.messages.create({
  model: "claude-sonnet-4-6",
  max_tokens: 512,
  tools: Object.values(toolMap),
  messages,
});
"#;
        assert_eq!(
            rule.check(ts_obj_values, Language::Typescript, "/src/agent.ts")
                .len(),
            1
        );

        let ts_set = r#"
import OpenAI from "openai";
const client = new OpenAI();
await client.chat.completions.create({
  model: "gpt-5.4",
  tools: [...new Set(candidateTools)],
  messages,
});
"#;
        assert_eq!(
            rule.check(ts_set, Language::Typescript, "/src/agent.ts")
                .len(),
            1
        );

        let ts_filter = r#"
import OpenAI from "openai";
const client = new OpenAI();
await client.responses.create({
  model: "gpt-5.4",
  tools: allTools.filter((t) => allowed.has(t.name)),
  input: prompt,
});
"#;
        assert_eq!(
            rule.check(ts_filter, Language::Typescript, "/src/agent.ts")
                .len(),
            1
        );

        let ts_spread = r#"
import Anthropic from "@anthropic-ai/sdk";
const client = new Anthropic();
await client.messages.stream({
  model: "claude-sonnet-4-6",
  max_tokens: 1024,
  tools: [...baseTools, ...(isAdmin(user) ? adminTools : [])],
  messages,
});
"#;
        assert_eq!(
            rule.check(ts_spread, Language::Typescript, "/src/agent.ts")
                .len(),
            1
        );
    }

    #[test]
    fn negative_static_plain_var_and_sorted_do_not_fire() {
        let rule = CacheNonDeterministicToolsRule::new();

        let py_sorted = r#"
import anthropic
client = anthropic.Anthropic()
client.messages.create(
    model="claude-sonnet-4-6",
    max_tokens=512,
    tools=sorted(tool_registry.values(), key=lambda t: t["name"]),
    messages=msgs,
)
"#;
        assert!(rule
            .check(py_sorted, Language::Python, "/src/agent.py")
            .is_empty());

        let py_static = r#"
import anthropic
client = anthropic.Anthropic()
client.messages.create(
    model="claude-sonnet-4-6",
    max_tokens=512,
    tools=[{"name": "search", "description": "Search for docs if needed"}],
    messages=msgs,
)
"#;
        assert!(rule
            .check(py_static, Language::Python, "/src/agent.py")
            .is_empty());

        let py_var = r#"
from openai import OpenAI
client = OpenAI()
client.chat.completions.create(
    model="gpt-5.4",
    tools=MY_TOOLS,
    messages=[m for m in history if m["keep"]],
)
"#;
        assert!(rule
            .check(py_var, Language::Python, "/src/agent.py")
            .is_empty());

        let ts_sorted = r#"
import OpenAI from "openai";
const client = new OpenAI();
await client.chat.completions.create({
  model: "gpt-5.4",
  tools: Object.values(toolMap).sort((a, b) => a.name.localeCompare(b.name)),
  messages,
});
"#;
        assert!(rule
            .check(ts_sorted, Language::Typescript, "/src/agent.ts")
            .is_empty());

        let ts_static = r#"
import Anthropic from "@anthropic-ai/sdk";
const client = new Anthropic();
await client.messages.create({
  model: "claude-sonnet-4-6",
  max_tokens: 512,
  tools: [toolA, toolB],
  messages: msgs.filter((m) => m.role !== "debug"),
});
"#;
        assert!(rule
            .check(ts_static, Language::Typescript, "/src/agent.ts")
            .is_empty());

        let ts_shorthand = r#"
import Anthropic from "@anthropic-ai/sdk";
const client = new Anthropic();
await client.messages.create({
  model: "claude-sonnet-4-6",
  max_tokens: 512,
  tools,
  messages,
});
"#;
        assert!(rule
            .check(ts_shorthand, Language::Typescript, "/src/agent.ts")
            .is_empty());
    }
}
