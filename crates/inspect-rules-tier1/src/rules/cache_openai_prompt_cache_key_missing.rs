//! Rule: `cache-openai-prompt-cache-key-missing`
//!
//! Detects OpenAI SDK `chat.completions.create` and `responses.create` calls
//! that carry a cache-worthy repeated prefix (tool schemas or a substantial
//! system/developer instruction) without setting `prompt_cache_key`.
//!
//! OpenAI's automatic prompt cache routes requests by a hash of the initial
//! prefix. Under concurrent traffic, requests with identical prefixes can land
//! on different cache shards and miss unless pinned with a stable
//! `prompt_cache_key`.

use tt_inspect_core::ast::call_sites;
use tt_inspect_core::parse::parse_cached;
use tt_inspect_core::{Finding, Language, Rule, Severity};

/// Minimum call-argument length (chars) when a system/developer/instructions
/// signal is present to treat the prefix as substantial.
const MIN_SUBSTANTIAL_CALL_ARGS_LEN: usize = 600;

/// Minimum literal length (chars) for a static `system`/`developer` content or
/// `instructions` string literal to treat the prefix as substantial.
const MIN_SUBSTANTIAL_PROMPT_LITERAL_LEN: usize = 400;

/// Fires when an OpenAI `chat.completions.create` or `responses.create` call
/// has a cache-worthy prefix (`tools` or substantial static system/developer
/// instructions) without specifying `prompt_cache_key`.
pub struct CacheOpenaiPromptCacheKeyMissingRule;

impl CacheOpenaiPromptCacheKeyMissingRule {
    /// Create a new instance of this rule.
    pub fn new() -> Self {
        Self
    }
}

impl Default for CacheOpenaiPromptCacheKeyMissingRule {
    fn default() -> Self {
        Self::new()
    }
}

fn is_test_fixture(path: &str) -> bool {
    path.contains("/tests/")
        || path.contains("/should-detect/")
        || path.contains("/should-not-detect/")
}

fn looks_like_openai_sdk(source: &str) -> bool {
    source.contains("from openai")
        || source.contains("import openai")
        || source.contains("\"openai\"")
        || source.contains("'openai'")
        || source.contains("OpenAI(")
        || source.contains("new OpenAI")
        || source.contains("AsyncOpenAI")
}

fn is_target_callee(callee: &str) -> bool {
    callee.ends_with("chat.completions.create") || callee.ends_with("responses.create")
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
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

/// Match a key token (`key`, `"key"`, or `'key'`) at `bytes[i]`. Returns the
/// byte index immediately after the matched key (including closing quote if
/// quoted) and whether the key was quoted.
fn match_key_at(bytes: &[u8], i: usize, key: &[u8]) -> Option<(usize, bool)> {
    let len = bytes.len();
    let klen = key.len();
    let b = bytes[i];
    if b == b'"' || b == b'\'' {
        let q = b;
        if i + klen + 2 <= len && &bytes[i + 1..i + 1 + klen] == key && bytes[i + 1 + klen] == q {
            return Some((i + klen + 2, true));
        }
        None
    } else if i + klen <= len
        && &bytes[i..i + klen] == key
        && (i == 0 || !is_ident_byte(bytes[i - 1]))
        && (i + klen == len || !is_ident_byte(bytes[i + klen]))
    {
        Some((i + klen, false))
    } else {
        None
    }
}

/// Extract a named argument expression from a call span at top-level argument
/// or payload-object depth (`paren == 1 && bracket == 0 && brace <= max_brace`).
///
/// Returns `Some(expr)` for `key=<expr>`, `key: <expr>`, `"key": <expr>`, or
/// `'key': <expr>`, and `Some("<shorthand>")` for JS/TS object shorthand
/// `{ key, ... }`.
fn extract_named_arg(
    call_text: &str,
    key: &[u8],
    language: Language,
    max_brace: usize,
) -> Option<String> {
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

        if bracket == 0 && paren == 1 && brace <= max_brace {
            if let Some((after_key, was_quoted)) = match_key_at(bytes, i, key) {
                let mut j = after_key;
                while j < len && bytes[j].is_ascii_whitespace() {
                    j += 1;
                }

                let is_colon = j < len && bytes[j] == b':';
                let is_py_eq = !was_quoted
                    && language == Language::Python
                    && j < len
                    && bytes[j] == b'='
                    && (j + 1 >= len || bytes[j + 1] != b'=');
                let is_js_shorthand = !was_quoted
                    && language != Language::Python
                    && brace >= 1
                    && j < len
                    && matches!(bytes[j], b',' | b'}');

                if is_js_shorthand {
                    return Some(String::from_utf8_lossy(key).into_owned());
                }

                if is_colon || is_py_eq {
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

/// Returns `true` when the call already passes `prompt_cache_key` directly or
/// via `extra_body` (dict/object nesting up to `brace <= 2`).
fn has_prompt_cache_key(call_text: &str, language: Language) -> bool {
    extract_named_arg(call_text, b"prompt_cache_key", language, 2).is_some()
}

/// Returns `true` when the call passes a non-empty `tools` argument (ignoring
/// explicitly empty `[]`, `()`, `None`, `null`, `undefined`).
fn has_non_empty_tools(call_text: &str, language: Language) -> bool {
    let Some(expr) = extract_named_arg(call_text, b"tools", language, 1) else {
        return false;
    };
    let compact: String = expr.chars().filter(|c| !c.is_whitespace()).collect();
    !matches!(
        compact.as_str(),
        "" | "[]" | "()" | "None" | "null" | "undefined"
    )
}

/// Estimate the length of the first string literal at the start of `s`.
/// Supports Python triple-quoted strings, `f`/`r`-prefixed strings, standard
/// single/double quotes, and JS/TS template literals.
fn estimate_string_literal_length(s: &str, language: Language) -> usize {
    let mut s = s.trim_start();
    if language == Language::Python {
        // Strip up to two Python string prefixes (`f`, `r`, `u`, `fr`, `rf`, etc.).
        for _ in 0..2 {
            let mut chars = s.chars();
            if let (Some(c), Some(next)) = (chars.next(), chars.next()) {
                if matches!(c, 'f' | 'F' | 'r' | 'R' | 'u' | 'U')
                    && matches!(next, '"' | '\'' | 'f' | 'F' | 'r' | 'R')
                {
                    s = &s[1..];
                    continue;
                }
            }
            break;
        }
        if let Some(rest) = s.strip_prefix("\"\"\"") {
            return rest.find("\"\"\"").unwrap_or(rest.len());
        }
        if let Some(rest) = s.strip_prefix("'''") {
            return rest.find("'''").unwrap_or(rest.len());
        }
    }

    let first = s.as_bytes().first().copied();
    let quote = match first {
        Some(b'"') => '"',
        Some(b'\'') => '\'',
        Some(b'`') if language != Language::Python => '`',
        _ => return 0,
    };

    let rest = &s[1..];
    let mut len = 0usize;
    let mut chars = rest.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            let _ = chars.next();
            len += 2;
        } else if c == quote {
            break;
        } else {
            len += c.len_utf8();
        }
    }
    len
}

/// Locate a `"role": "system"` / `role: "developer"` style marker inside
/// `call_text` and return the byte offset right after the role value, along
/// with the maximum `content` string-literal length following any such role.
fn inspect_system_or_developer_role(call_text: &str, language: Language) -> (bool, usize) {
    let mut found_role = false;
    let mut max_content_len = 0usize;

    let bytes = call_text.as_bytes();
    let len = bytes.len();
    let mut i = 0;

    while i < len {
        if let Some(next) = try_skip_comment(bytes, i, language) {
            i = next;
            continue;
        }
        if let Some((after_role_key, _)) = match_key_at(bytes, i, b"role") {
            let mut j = after_role_key;
            while j < len && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if j < len && bytes[j] == b':' {
                j += 1;
                while j < len && bytes[j].is_ascii_whitespace() {
                    j += 1;
                }
                let is_sys_or_dev = match_key_at(bytes, j, b"system")
                    .or_else(|| match_key_at(bytes, j, b"developer"))
                    .is_some_and(|(_, quoted)| quoted);
                if is_sys_or_dev {
                    found_role = true;
                    let after_role = &call_text[j..];
                    for cm in ["\"content\":", "'content':", "content:"] {
                        if let Some(pos) = after_role.find(cm) {
                            let val = &after_role[pos + cm.len()..];
                            max_content_len =
                                max_content_len.max(estimate_string_literal_length(val, language));
                        }
                    }
                }
            }
        }
        let b = bytes[i];
        if b == b'"' || b == b'\'' || (language != Language::Python && b == b'`') {
            i = skip_string_literal(bytes, i, language);
            continue;
        }
        i += 1;
    }

    (found_role, max_content_len)
}

/// Returns `true` when the call carries a substantial static system/developer
/// instruction (either `instructions` or a `system`/`developer` role message)
/// whose literal is ≥ 400 chars OR whose call arguments span ≥ 600 chars.
fn has_substantial_system_or_instructions(call_text: &str, language: Language) -> bool {
    let args_len = call_text
        .find('(')
        .map_or(call_text.len(), |idx| call_text.len().saturating_sub(idx));

    if let Some(inst_expr) = extract_named_arg(call_text, b"instructions", language, 1) {
        let lit_len = estimate_string_literal_length(&inst_expr, language);
        if lit_len >= MIN_SUBSTANTIAL_PROMPT_LITERAL_LEN
            || args_len >= MIN_SUBSTANTIAL_CALL_ARGS_LEN
        {
            return true;
        }
    }

    let (has_sys_role, content_lit_len) = inspect_system_or_developer_role(call_text, language);
    if has_sys_role
        && (content_lit_len >= MIN_SUBSTANTIAL_PROMPT_LITERAL_LEN
            || args_len >= MIN_SUBSTANTIAL_CALL_ARGS_LEN)
    {
        return true;
    }

    false
}

impl Rule for CacheOpenaiPromptCacheKeyMissingRule {
    fn id(&self) -> &'static str {
        "cache-openai-prompt-cache-key-missing"
    }

    fn severity(&self) -> Severity {
        Severity::Low
    }

    fn supported_languages(&self) -> &'static [Language] {
        &[Language::Python, Language::Typescript, Language::Javascript]
    }

    fn check(&self, source: &str, language: Language, path: &str) -> Vec<Finding> {
        if is_test_fixture(path) {
            return vec![];
        }

        if !looks_like_openai_sdk(source) {
            return vec![];
        }

        if !source.contains("chat.completions.create") && !source.contains("responses.create") {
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

            if has_prompt_cache_key(&call.text, language) {
                continue;
            }

            let cache_worthy = has_non_empty_tools(&call.text, language)
                || has_substantial_system_or_instructions(&call.text, language);
            if !cache_worthy {
                continue;
            }

            let callee = &call.callee;
            findings.push(Finding {
                rule_id: self.id().to_string(),
                severity: self.severity(),
                file: path.to_string(),
                line: call.line,
                message: format!(
                    "OpenAI call {callee}() sends a cache-worthy prefix without \
                     `prompt_cache_key`. OpenAI's automatic prompt cache routes requests by \
                     prefix hash; adding a stable `prompt_cache_key` improves cache shard \
                     locality and hit rates under concurrent traffic."
                ),
                confidence: 0.75,
                fix_hint: Some(
                    "Add prompt_cache_key=\"<workload-id>\" (e.g. \"support-triage-v1\") to keep \
                     concurrent requests pinned to the same cache shard."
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
    fn python_detects_tools_and_substantial_system_without_cache_key() {
        let rule = CacheOpenaiPromptCacheKeyMissingRule::new();

        let py_tools = r#"
from openai import OpenAI
client = OpenAI()
client.chat.completions.create(
    model="gpt-5.4",
    tools=MY_TOOLS,
    messages=[{"role": "user", "content": "triage this ticket"}],
)
"#;
        let f1 = rule.check(py_tools, Language::Python, "/src/triage.py");
        assert_eq!(f1.len(), 1);
        assert_eq!(f1[0].rule_id, "cache-openai-prompt-cache-key-missing");
        assert_eq!(f1[0].severity, Severity::Low);

        let long_prompt = "You are a support triage specialist. ".repeat(15);
        let py_responses = format!(
            r#"
from openai import AsyncOpenAI
client = AsyncOpenAI()
await client.responses.create(
    model="gpt-5.4",
    instructions="{long_prompt}",
    input=ticket_text,
)
"#
        );
        let f2 = rule.check(&py_responses, Language::Python, "/src/triage.py");
        assert_eq!(f2.len(), 1);
    }

    #[test]
    fn typescript_detects_tools_and_developer_prompt_without_cache_key() {
        let rule = CacheOpenaiPromptCacheKeyMissingRule::new();

        let ts_tools = r#"
import OpenAI from "openai";
const client = new OpenAI();
await client.chat.completions.create({
  model: "gpt-5.4",
  tools: triageTools,
  messages,
});
"#;
        assert_eq!(
            rule.check(ts_tools, Language::Typescript, "/src/triage.ts")
                .len(),
            1
        );

        let long_dev = "Follow the strict escalation rubric carefully. ".repeat(12);
        let ts_dev = format!(
            r#"
import OpenAI from "openai";
const client = new OpenAI();
await client.responses.create({{
  model: "gpt-5.4",
  input: [
    {{ role: "developer", content: `{long_dev}` }},
    {{ role: "user", content: query }},
  ],
}});
"#
        );
        assert_eq!(
            rule.check(&ts_dev, Language::Typescript, "/src/triage.ts")
                .len(),
            1
        );
    }

    #[test]
    fn negative_when_prompt_cache_key_present_or_tiny_call() {
        let rule = CacheOpenaiPromptCacheKeyMissingRule::new();

        let py_with_key = r#"
from openai import OpenAI
client = OpenAI()
client.chat.completions.create(
    model="gpt-5.4",
    tools=MY_TOOLS,
    prompt_cache_key="support-triage-v1",
    messages=msgs,
)
"#;
        assert!(rule
            .check(py_with_key, Language::Python, "/src/triage.py")
            .is_empty());

        let py_tiny = r#"
from openai import OpenAI
client = OpenAI()
client.chat.completions.create(
    model="gpt-5.4-mini",
    messages=[{"role": "system", "content": "Be brief."}, {"role": "user", "content": "Hello"}],
)
"#;
        assert!(rule
            .check(py_tiny, Language::Python, "/src/triage.py")
            .is_empty());

        let ts_shorthand = r#"
import OpenAI from "openai";
const client = new OpenAI();
await client.chat.completions.create({
  model: "gpt-5.4",
  tools: triageTools,
  messages,
  prompt_cache_key,
});
"#;
        assert!(rule
            .check(ts_shorthand, Language::Typescript, "/src/triage.ts")
            .is_empty());
    }
}
