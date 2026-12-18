//! Rule: `cache-gemini-context-cache-missing`
//!
//! Detects Gemini SDK generate calls (`generate_content`, `generateContent`,
//! `models.generate_content`, `models.generateContent`, `chats.create`) that
//! send a large inline `system_instruction` / `systemInstruction` or large
//! inline prompt string (>= 2,000 characters) without passing `cached_content`
//! / `cachedContent`.
//!
//! Creating a Gemini `CachedContent` resource and passing `cached_content` /
//! `cachedContent` avoids re-billing repeated static context at full input
//! token rates on every request.

use tt_inspect_core::ast::call_sites;
use tt_inspect_core::parse::parse_cached;
use tt_inspect_core::tree_sitter::Node;
use tt_inspect_core::{Finding, Language, Rule, Severity};

use super::ast_util::{
    collect_matching_call_nodes, is_nullish_literal, is_test_fixture, non_comment_named_children,
    pair_key_name, unquote_string_literal, unwrap_wrappers,
};

/// Minimum character length for an inline `system_instruction` / prompt string
/// to warrant a Gemini `CachedContent` resource.
const MIN_LARGE_INLINE_CHARS: usize = 2_000;

/// Fires when a Gemini SDK generate/chat call includes a large inline
/// `system_instruction` / `systemInstruction` or prompt string (>= 2,000 chars)
/// without `cached_content` / `cachedContent`.
pub struct CacheGeminiContextCacheMissingRule;

impl CacheGeminiContextCacheMissingRule {
    /// Create a new instance of this rule.
    pub fn new() -> Self {
        Self
    }
}

impl Default for CacheGeminiContextCacheMissingRule {
    fn default() -> Self {
        Self::new()
    }
}

fn looks_like_gemini_sdk(source: &str) -> bool {
    source.contains("google.generativeai")
        || source.contains("google.genai")
        || source.contains("from google import genai")
        || source.contains("@google/genai")
        || source.contains("@google/generative-ai")
        || source.contains("@google-cloud/vertexai")
        || source.contains("vertexai.generative_models")
        || source.contains("GenerativeModel")
        || source.contains("GoogleGenAI")
        || source.contains("GoogleGenerativeAI")
        || source.contains("gemini-")
}

fn is_gemini_generate_callee(callee: &str, _call_text: &str) -> bool {
    callee == "generate_content"
        || callee.ends_with(".generate_content")
        || callee == "generateContent"
        || callee.ends_with(".generateContent")
        || callee.ends_with("chats.create")
}

/// Returns `true` if `root` contains a `cached_content` / `cachedContent`
/// argument or property whose value is not nullish (`None`/`null`/`undefined`).
fn call_uses_cached_content(root: Node<'_>, source: &str, language: Language) -> bool {
    let bytes = source.as_bytes();
    let mut stack = vec![root];

    while let Some(node) = stack.pop() {
        match node.kind() {
            "keyword_argument" if language == Language::Python => {
                if let Some(name) = node
                    .child_by_field_name("name")
                    .and_then(|n| n.utf8_text(bytes).ok())
                    .map(str::trim)
                {
                    if matches!(name, "cached_content" | "cachedContent") {
                        let non_null = node
                            .child_by_field_name("value")
                            .is_none_or(|v| !is_nullish_literal(v, source, language));
                        if non_null {
                            return true;
                        }
                    }
                }
            }
            "pair" => {
                if let Some(key) = pair_key_name(node, source) {
                    if matches!(key, "cached_content" | "cachedContent") {
                        let non_null = node
                            .child_by_field_name("value")
                            .is_none_or(|v| !is_nullish_literal(v, source, language));
                        if non_null {
                            return true;
                        }
                    }
                }
            }
            "shorthand_property_identifier" if language != Language::Python => {
                if let Ok(ident) = node.utf8_text(bytes) {
                    if matches!(ident.trim(), "cached_content" | "cachedContent") {
                        return true;
                    }
                }
            }
            _ => {}
        }

        let mut cursor = node.walk();
        for child in node.named_children(&mut cursor) {
            if child.kind() != "comment" {
                stack.push(child);
            }
        }
    }

    false
}

/// Returns `true` if the receiver object of a call like `model.generate_content(...)`
/// was constructed via `from_cached_content` or `getGenerativeModelFromCachedContent`
/// in `source`.
fn receiver_is_cached_model(callee: &str, source: &str) -> bool {
    if !source.contains("from_cached_content")
        && !source.contains("getGenerativeModelFromCachedContent")
    {
        return false;
    }
    let Some(receiver) = callee.split('.').next() else {
        return false;
    };
    let receiver = receiver.trim();
    if receiver.is_empty() {
        return false;
    }
    source.lines().any(|line| {
        (line.contains("from_cached_content")
            || line.contains("getGenerativeModelFromCachedContent"))
            && line.contains(receiver)
    })
}

/// Estimate character length of a string-literal expression (single literal,
/// Python implicit `concatenated_string`, or binary `+` of string literals).
fn string_expr_char_len(node: Node<'_>, source: &str, language: Language) -> usize {
    let node = unwrap_wrappers(node);
    let bytes = source.as_bytes();
    match node.kind() {
        "string" | "template_string" => {
            let Ok(raw) = node.utf8_text(bytes) else {
                return 0;
            };
            let trimmed = raw.trim();
            // Strip optional Python string prefix (f, r, u, fr, etc.) before unquoting.
            let stripped = if language == Language::Python {
                let mut s = trimmed;
                for _ in 0..2 {
                    let first = s.as_bytes().first().copied();
                    if matches!(
                        first,
                        Some(b'f' | b'F' | b'r' | b'R' | b'u' | b'U' | b'b' | b'B')
                    ) {
                        s = &s[1..];
                    } else {
                        break;
                    }
                }
                s
            } else {
                trimmed
            };
            unquote_string_literal(stripped).map_or(0, |inner| inner.chars().count())
        }
        "concatenated_string" => non_comment_named_children(node)
            .into_iter()
            .map(|c| string_expr_char_len(c, source, language))
            .sum(),
        "binary_operator" | "binary_expression" => {
            let Some(op) = node.child_by_field_name("operator") else {
                return 0;
            };
            if op.utf8_text(bytes).ok().map(str::trim) != Some("+") {
                return 0;
            }
            let left = node
                .child_by_field_name("left")
                .map_or(0, |n| string_expr_char_len(n, source, language));
            let right = node
                .child_by_field_name("right")
                .map_or(0, |n| string_expr_char_len(n, source, language));
            left + right
        }
        _ => 0,
    }
}

/// Measure total inline string literal character length contained within an
/// expression subtree (e.g. a `system_instruction` value, `contents` array, or
/// single string literal).
fn total_inline_string_chars(root: Node<'_>, source: &str, language: Language) -> usize {
    let direct = string_expr_char_len(root, source, language);
    if direct > 0 {
        return direct;
    }

    let mut total = 0usize;
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        let len = string_expr_char_len(node, source, language);
        if len > 0 {
            total += len;
            continue;
        }
        for child in non_comment_named_children(node) {
            stack.push(child);
        }
    }
    total
}

/// Inspect a Gemini call's arguments and return `(kind_label, char_len)` if a
/// large inline `system_instruction` / `systemInstruction` or inline prompt
/// (`>= MIN_LARGE_INLINE_CHARS`) is detected.
fn find_large_inline_context(
    call: Node<'_>,
    source: &str,
    language: Language,
) -> Option<(&'static str, usize)> {
    let args = call.child_by_field_name("arguments")?;
    let bytes = source.as_bytes();

    // First look specifically for `system_instruction` / `systemInstruction`
    // anywhere in the call's arguments (including nested `config` /
    // `GenerateContentConfig(...)`).
    let mut stack = vec![args];
    let mut max_sys_len = 0usize;
    while let Some(node) = stack.pop() {
        match node.kind() {
            "keyword_argument" if language == Language::Python => {
                if let Some(name) = node
                    .child_by_field_name("name")
                    .and_then(|n| n.utf8_text(bytes).ok())
                    .map(str::trim)
                {
                    if matches!(name, "system_instruction" | "systemInstruction") {
                        if let Some(val) = node.child_by_field_name("value") {
                            max_sys_len =
                                max_sys_len.max(total_inline_string_chars(val, source, language));
                        }
                        continue;
                    }
                }
            }
            "pair" => {
                if let Some(key) = pair_key_name(node, source) {
                    if matches!(key, "system_instruction" | "systemInstruction") {
                        if let Some(val) = node.child_by_field_name("value") {
                            max_sys_len =
                                max_sys_len.max(total_inline_string_chars(val, source, language));
                        }
                        continue;
                    }
                }
            }
            _ => {}
        }
        for child in non_comment_named_children(node) {
            stack.push(child);
        }
    }
    if max_sys_len >= MIN_LARGE_INLINE_CHARS {
        return Some(("system_instruction", max_sys_len));
    }

    // Next check inline prompt strings in `contents` / positional arguments.
    let mut max_prompt_len = 0usize;
    let mut stack2 = vec![args];
    while let Some(node) = stack2.pop() {
        let s_len = string_expr_char_len(node, source, language);
        if s_len > 0 {
            max_prompt_len = max_prompt_len.max(s_len);
            continue;
        }
        // Also sum multi-part `contents` / `history` / `parts` list literals.
        match node.kind() {
            "keyword_argument" if language == Language::Python => {
                if let Some(name) = node
                    .child_by_field_name("name")
                    .and_then(|n| n.utf8_text(bytes).ok())
                    .map(str::trim)
                {
                    if matches!(name, "contents" | "content" | "prompt" | "history") {
                        if let Some(val) = node.child_by_field_name("value") {
                            max_prompt_len = max_prompt_len
                                .max(total_inline_string_chars(val, source, language));
                        }
                        continue;
                    }
                }
            }
            "pair" => {
                if let Some(key) = pair_key_name(node, source) {
                    if matches!(key, "contents" | "content" | "prompt" | "history") {
                        if let Some(val) = node.child_by_field_name("value") {
                            max_prompt_len = max_prompt_len
                                .max(total_inline_string_chars(val, source, language));
                        }
                        continue;
                    }
                }
            }
            _ => {}
        }
        for child in non_comment_named_children(node) {
            stack2.push(child);
        }
    }

    if max_prompt_len >= MIN_LARGE_INLINE_CHARS {
        return Some(("inline prompt", max_prompt_len));
    }

    None
}

impl Rule for CacheGeminiContextCacheMissingRule {
    fn id(&self) -> &'static str {
        "cache-gemini-context-cache-missing"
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
        if !looks_like_gemini_sdk(source) {
            return vec![];
        }
        if !source.contains("generate_content")
            && !source.contains("generateContent")
            && !source.contains("chats.create")
        {
            return vec![];
        }

        let Ok(tree) = parse_cached(source, language) else {
            return vec![];
        };

        let calls = call_sites(&tree, source);
        if !calls
            .iter()
            .any(|c| is_gemini_generate_callee(&c.callee, &c.text))
        {
            return vec![];
        }

        let mut findings = Vec::new();
        for call in collect_matching_call_nodes(&tree, source, is_gemini_generate_callee) {
            if call_uses_cached_content(call.node, source, language)
                || receiver_is_cached_model(call.callee, source)
            {
                continue;
            }

            let Some((kind_label, char_len)) =
                find_large_inline_context(call.node, source, language)
            else {
                continue;
            };

            let callee = call.callee;
            let param_name = match language {
                Language::Python => "cached_content",
                _ => "cachedContent",
            };
            findings.push(Finding {
                rule_id: self.id().to_string(),
                severity: self.severity(),
                file: path.to_string(),
                line: call.line,
                message: format!(
                    "Gemini {callee}() sends a large {kind_label} ({char_len} chars) inline \
                     without `{param_name}`. Re-sending large static instructions or context on \
                     every request bills full input token rates repeatedly."
                ),
                confidence: 0.85,
                fix_hint: Some(format!(
                    "Create a Gemini `CachedContent` resource for the static prefix/context and \
                     pass `{param_name}` on generate/chat calls to cut repeated input-token spend."
                )),
            });
        }

        findings
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn python_detects_large_inline_system_instruction_and_prompt() {
        let rule = CacheGeminiContextCacheMissingRule::new();
        let big = "You are a principal compliance reviewer for financial filings. ".repeat(40);
        assert!(big.len() >= 2000);

        let py_sys = format!(
            r#"
from google import genai
from google.genai import types

client = genai.Client()
resp = client.models.generate_content(
    model="gemini-3.5-flash",
    contents="Check section 4",
    config=types.GenerateContentConfig(
        system_instruction="{big}",
    ),
)
"#
        );
        let f1 = rule.check(&py_sys, Language::Python, "/src/gemini_review.py");
        assert_eq!(f1.len(), 1);
        assert_eq!(f1[0].rule_id, "cache-gemini-context-cache-missing");
        assert_eq!(f1[0].severity, Severity::Medium);

        let py_prompt = format!(
            r#"
import google.generativeai as genai
model = genai.GenerativeModel("gemini-3.1-pro")
resp = model.generate_content("{big}")
"#
        );
        assert_eq!(
            rule.check(&py_prompt, Language::Python, "/src/gemini_review.py")
                .len(),
            1
        );
    }

    #[test]
    fn typescript_and_js_detect_large_inline_context() {
        let rule = CacheGeminiContextCacheMissingRule::new();
        let big = "Follow the architecture design rubric for every endpoint. ".repeat(40);

        let ts = format!(
            r#"
import {{ GoogleGenAI }} from "@google/genai";
const ai = new GoogleGenAI({{}});
await ai.models.generateContent({{
  model: "gemini-3.5-flash",
  contents: "Review PR #42",
  config: {{
    systemInstruction: `{big}`,
  }},
}});
"#
        );
        assert_eq!(
            rule.check(&ts, Language::Typescript, "/src/review.ts")
                .len(),
            1
        );

        let js_chat = format!(
            r#"
const {{ GoogleGenAI }} = require("@google/genai");
const ai = new GoogleGenAI({{}});
const chat = ai.chats.create({{
  model: "gemini-3.5-flash",
  config: {{
    systemInstruction: "{big}",
  }},
}});
"#
        );
        assert_eq!(
            rule.check(&js_chat, Language::Javascript, "/src/chat.js")
                .len(),
            1
        );
    }

    #[test]
    fn negative_with_cached_content_short_prompt_or_non_gemini() {
        let rule = CacheGeminiContextCacheMissingRule::new();
        let big = "Static reference manual content for all user queries. ".repeat(45);

        let py_cached = format!(
            r#"
from google import genai
from google.genai import types

client = genai.Client()
resp = client.models.generate_content(
    model="gemini-3.5-flash",
    contents="{big}",
    config=types.GenerateContentConfig(cached_content=cache.name),
)
"#
        );
        assert!(rule
            .check(&py_cached, Language::Python, "/src/review.py")
            .is_empty());

        let ts_cached = format!(
            r#"
import {{ GoogleGenAI }} from "@google/genai";
const ai = new GoogleGenAI({{}});
await ai.models.generateContent({{
  model: "gemini-3.5-flash",
  contents: "Question",
  config: {{
    systemInstruction: `{big}`,
    cachedContent: cache.name,
  }},
}});
"#
        );
        assert!(rule
            .check(&ts_cached, Language::Typescript, "/src/review.ts")
            .is_empty());

        let py_short = r#"
from google import genai
client = genai.Client()
client.models.generate_content(model="gemini-3.5-flash", contents="What is 2+2?")
"#;
        assert!(rule
            .check(py_short, Language::Python, "/src/review.py")
            .is_empty());

        let non_gemini = format!(
            r#"
def generate_content(text):
    return text
generate_content("{big}")
"#
        );
        assert!(rule
            .check(&non_gemini, Language::Python, "/src/local.py")
            .is_empty());
    }
}
