//! Rule: `cache-anthropic-breakpoint-overflow`
//!
//! Detects Anthropic `messages.create(...)` / `messages.stream(...)` (or direct
//! `/v1/messages`) calls that declare more than 4 `cache_control` breakpoints.
//! Anthropic enforces a hard limit of 4 `cache_control` blocks per request and
//! rejects calls exceeding 4 with HTTP 400.

use std::sync::OnceLock;

use regex::Regex;
use tt_inspect_core::ast::call_sites;
use tt_inspect_core::parse::parse_cached;
use tt_inspect_core::{Finding, Language, Rule, Severity};

/// Maximum number of `cache_control` breakpoints allowed by the Anthropic API
/// in a single request.
const MAX_ANTHROPIC_BREAKPOINTS: usize = 4;

/// Fires when an Anthropic `messages.create` / `messages.stream` call declares
/// more than 4 `cache_control` breakpoints.
pub struct CacheAnthropicBreakpointOverflowRule;

impl CacheAnthropicBreakpointOverflowRule {
    /// Create a new instance of this rule.
    pub fn new() -> Self {
        Self
    }
}

impl Default for CacheAnthropicBreakpointOverflowRule {
    fn default() -> Self {
        Self::new()
    }
}

fn is_test_fixture(path: &str) -> bool {
    path.contains("/tests/")
        || path.contains("/should-detect/")
        || path.contains("/should-not-detect/")
}

/// Matches a `cache_control` declaration (Python dict key `"cache_control":` /
/// `'cache_control':`, Python kwarg `cache_control=`, or JS/TS object property
/// `cache_control:`). Avoids double-counting `cache_control: cache_control` and
/// avoids matching equality checks `cache_control == ...` or prose mentions.
fn cache_control_decl_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r#"(?:["']cache_control["']\s*:|\bcache_control\s*(?::|=[^=]))"#)
            .expect("cache_control declaration regex is valid")
    })
}

/// Strip line and block comments from `src` while preserving string literals so
/// commented-out `cache_control` entries do not contribute to the count.
fn strip_comments(src: &str, language: Language) -> String {
    let bytes = src.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut i = 0;

    while i < len {
        let b = bytes[i];

        // Python triple-quoted strings.
        if language == Language::Python
            && i + 2 < len
            && ((b == b'"' && bytes[i + 1] == b'"' && bytes[i + 2] == b'"')
                || (b == b'\'' && bytes[i + 1] == b'\'' && bytes[i + 2] == b'\''))
        {
            let q = b;
            let start = i;
            i += 3;
            while i < len {
                if bytes[i] == b'\\' && i + 1 < len {
                    i += 2;
                } else if i + 2 < len && bytes[i] == q && bytes[i + 1] == q && bytes[i + 2] == q {
                    i += 3;
                    break;
                } else {
                    i += 1;
                }
            }
            out.push_str(&src[start..i]);
            continue;
        }

        // Single-quoted, double-quoted, or (in JS/TS) backtick strings.
        if b == b'"' || b == b'\'' || (language != Language::Python && b == b'`') {
            let q = b;
            let start = i;
            i += 1;
            while i < len {
                if bytes[i] == b'\\' && i + 1 < len {
                    i += 2;
                } else if bytes[i] == q {
                    i += 1;
                    break;
                } else {
                    i += 1;
                }
            }
            out.push_str(&src[start..i]);
            continue;
        }

        // Python `#` line comment.
        if language == Language::Python && b == b'#' {
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }

        // JS/TS `//` line comment.
        if language != Language::Python && b == b'/' && i + 1 < len && bytes[i + 1] == b'/' {
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }

        // JS/TS `/* ... */` block comment.
        if language != Language::Python && b == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < len && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                if bytes[i] == b'\n' {
                    out.push('\n');
                }
                i += 1;
            }
            if i + 1 < len {
                i += 2;
            }
            out.push(' ');
            continue;
        }

        // Copy UTF-8 char intact.
        let ch = src[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }

    out
}

fn is_http_post_callee(callee: &str) -> bool {
    callee == "fetch"
        || callee.ends_with(".fetch")
        || callee == "post"
        || callee.ends_with(".post")
        || callee.ends_with(".request")
}

fn is_anthropic_messages_call(callee: &str, call_text: &str) -> bool {
    callee.ends_with("messages.create")
        || callee.ends_with("messages.stream")
        || (is_http_post_callee(callee) && call_text.contains("/v1/messages"))
}

impl Rule for CacheAnthropicBreakpointOverflowRule {
    fn id(&self) -> &'static str {
        "cache-anthropic-breakpoint-overflow"
    }

    fn severity(&self) -> Severity {
        Severity::High
    }

    fn supported_languages(&self) -> &'static [Language] {
        &[Language::Python, Language::Typescript, Language::Javascript]
    }

    fn check(&self, source: &str, language: Language, path: &str) -> Vec<Finding> {
        if is_test_fixture(path) {
            return vec![];
        }

        // Quick reject: must look like an Anthropic SDK or `/v1/messages` caller.
        let is_anthropic = source.contains("import anthropic")
            || source.contains("from anthropic")
            || source.contains("@anthropic-ai/sdk")
            || source.contains("Anthropic(")
            || source.contains("new Anthropic")
            || source.contains("/v1/messages");
        if !is_anthropic {
            return vec![];
        }

        if !source.contains("cache_control") {
            return vec![];
        }

        let Ok(tree) = parse_cached(source, language) else {
            return vec![];
        };

        let decl_re = cache_control_decl_regex();
        let mut findings = Vec::new();

        for call in call_sites(&tree, source) {
            if !is_anthropic_messages_call(&call.callee, &call.text) {
                continue;
            }

            let cleaned = strip_comments(&call.text, language);
            let count = decl_re.find_iter(&cleaned).count();
            if count <= MAX_ANTHROPIC_BREAKPOINTS {
                continue;
            }

            let callee = &call.callee;
            findings.push(Finding {
                rule_id: self.id().to_string(),
                severity: self.severity(),
                file: path.to_string(),
                line: call.line,
                message: format!(
                    "Anthropic {callee}() defines {count} `cache_control` breakpoints, exceeding \
                     Anthropic's maximum of {MAX_ANTHROPIC_BREAKPOINTS} per request. Calls with \
                     more than {MAX_ANTHROPIC_BREAKPOINTS} breakpoints are rejected with HTTP 400."
                ),
                confidence: 0.95,
                fix_hint: Some(
                    "Consolidate `cache_control` breakpoints to at most 4 per request: place them \
                     on the last tool definition, the end of the static system prompt, and the \
                     1-2 most recent conversation turns."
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
    fn fires_on_five_breakpoints_in_python() {
        let py = r#"
import anthropic

client = anthropic.Anthropic()
resp = client.messages.create(
    model="claude-sonnet-4-6",
    max_tokens=1024,
    tools=[
        {"name": "search", "input_schema": {}, "cache_control": {"type": "ephemeral"}},
    ],
    system=[
        {"type": "text", "text": "Part 1", "cache_control": {"type": "ephemeral"}},
        {"type": "text", "text": "Part 2", "cache_control": {"type": "ephemeral"}},
    ],
    messages=[
        {"role": "user", "content": [{"type": "text", "text": "a", "cache_control": {"type": "ephemeral"}}]},
        {"role": "user", "content": [{"type": "text", "text": "b", "cache_control": {"type": "ephemeral"}}]},
    ],
)
"#;
        let rule = CacheAnthropicBreakpointOverflowRule::new();
        let findings = rule.check(py, Language::Python, "/src/agent.py");
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].rule_id, "cache-anthropic-breakpoint-overflow");
        assert_eq!(findings[0].severity, Severity::High);
        assert!(findings[0]
            .message
            .contains("5 `cache_control` breakpoints"));
        assert!(findings[0].message.contains("HTTP 400"));
    }

    #[test]
    fn fires_on_five_breakpoints_in_typescript_stream() {
        let ts = r#"
import Anthropic from "@anthropic-ai/sdk";

const client = new Anthropic();
const stream = client.messages.stream({
  model: "claude-sonnet-4-6",
  max_tokens: 1024,
  tools: [{ name: "t1", input_schema: {}, cache_control: { type: "ephemeral" } }],
  system: [
    { type: "text", text: "sys1", cache_control: { type: "ephemeral" } },
    { type: "text", text: "sys2", cache_control: { type: "ephemeral" } },
  ],
  messages: [
    { role: "user", content: [{ type: "text", text: "u1", cache_control: { type: "ephemeral" } }] },
    { role: "user", content: [{ type: "text", text: "u2", cache_control: { type: "ephemeral" } }] },
  ],
});
"#;
        let rule = CacheAnthropicBreakpointOverflowRule::new();
        let findings = rule.check(ts, Language::Typescript, "/src/agent.ts");
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].rule_id, "cache-anthropic-breakpoint-overflow");
        assert_eq!(findings[0].severity, Severity::High);
    }

    #[test]
    fn does_not_fire_on_four_breakpoints() {
        let py = r#"
import anthropic

client = anthropic.Anthropic()
resp = client.messages.create(
    model="claude-sonnet-4-6",
    max_tokens=1024,
    tools=[{"name": "t1", "input_schema": {}, "cache_control": {"type": "ephemeral"}}],
    system=[{"type": "text", "text": "sys", "cache_control": {"type": "ephemeral"}}],
    messages=[
        {"role": "user", "content": [{"type": "text", "text": "u1", "cache_control": {"type": "ephemeral"}}]},
        {"role": "user", "content": [{"type": "text", "text": "u2", "cache_control": {"type": "ephemeral"}}]},
    ],
)
"#;
        let rule = CacheAnthropicBreakpointOverflowRule::new();
        assert!(rule.check(py, Language::Python, "/src/agent.py").is_empty());
    }

    #[test]
    fn does_not_fire_on_zero_breakpoints() {
        let ts = r#"
import Anthropic from "@anthropic-ai/sdk";

const client = new Anthropic();
await client.messages.create({
  model: "claude-sonnet-4-6",
  max_tokens: 256,
  messages: [{ role: "user", content: "hello" }],
});
"#;
        let rule = CacheAnthropicBreakpointOverflowRule::new();
        assert!(rule
            .check(ts, Language::Typescript, "/src/agent.ts")
            .is_empty());
    }

    #[test]
    fn does_not_fire_on_non_anthropic_file() {
        let py = r#"
from openai import OpenAI

client = OpenAI()
resp = client.messages.create(
    blocks=[
        {"cache_control": {"type": "ephemeral"}},
        {"cache_control": {"type": "ephemeral"}},
        {"cache_control": {"type": "ephemeral"}},
        {"cache_control": {"type": "ephemeral"}},
        {"cache_control": {"type": "ephemeral"}},
    ]
)
"#;
        let rule = CacheAnthropicBreakpointOverflowRule::new();
        assert!(rule.check(py, Language::Python, "/src/other.py").is_empty());
    }

    #[test]
    fn ignores_commented_out_breakpoints_and_value_identifiers() {
        let ts = r#"
import Anthropic from "@anthropic-ai/sdk";

const client = new Anthropic();
const cache_control = { type: "ephemeral" } as const;
await client.messages.create({
  model: "claude-sonnet-4-6",
  max_tokens: 1024,
  system: [
    { type: "text", text: "a", cache_control: cache_control },
    { type: "text", text: "b", cache_control: cache_control },
    // { type: "text", text: "old", cache_control: { type: "ephemeral" } },
    /* { type: "text", text: "older", cache_control: { type: "ephemeral" } }, */
  ],
  messages: [
    { role: "user", content: [{ type: "text", text: "c", cache_control: cache_control }] },
  ],
});
"#;
        let rule = CacheAnthropicBreakpointOverflowRule::new();
        assert!(rule
            .check(ts, Language::Typescript, "/src/agent.ts")
            .is_empty());
    }

    #[test]
    fn skips_test_fixture_paths() {
        let py = r#"
import anthropic
client = anthropic.Anthropic()
client.messages.create(
    a={"cache_control": 1}, b={"cache_control": 2},
    c={"cache_control": 3}, d={"cache_control": 4}, e={"cache_control": 5},
)
"#;
        let rule = CacheAnthropicBreakpointOverflowRule::new();
        assert!(rule
            .check(py, Language::Python, "/repo/tests/test_cache.py")
            .is_empty());
    }
}
