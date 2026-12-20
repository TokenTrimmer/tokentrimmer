//! Rule: `cache-openai-volatile-prompt-cache-key`
//!
//! Detects interpolated or dynamically computed volatile values (`uuid`,
//! `uuid4`, `randomUUID`, `request_id`, `trace_id`, `Date.now`,
//! `datetime.now`, `time.time`, `timestamp`, `nanoid`, etc.) inside OpenAI's
//! `prompt_cache_key` parameter.
//!
//! `prompt_cache_key` pins requests sharing a static prefix to the same prompt
//! cache shard. Embedding a per-request ID or timestamp makes every key unique,
//! collapsing shard reuse and prompt-cache hit rates to ~0%.

use tt_inspect_core::parse::parse_cached;
use tt_inspect_core::tree_sitter::Node;
use tt_inspect_core::{Finding, Language, Rule, Severity};

use super::ast_util::{
    is_test_fixture, non_comment_named_children, pair_key_name, plain_string_literal_value,
    static_plain_string_text, unwrap_wrappers,
};

/// Fires when `prompt_cache_key` embeds a volatile per-request identifier or
/// timestamp (`uuid`, `uuid4`, `randomUUID`, `request_id`, `trace_id`,
/// `Date.now`, `datetime.now`, `time.time`, `timestamp`, `nanoid`).
pub struct CacheOpenaiVolatilePromptCacheKeyRule;

impl CacheOpenaiVolatilePromptCacheKeyRule {
    /// Create a new instance of this rule.
    pub fn new() -> Self {
        Self
    }
}

impl Default for CacheOpenaiVolatilePromptCacheKeyRule {
    fn default() -> Self {
        Self::new()
    }
}

/// Return `true` when `ident` matches a volatile per-request identifier
/// (`uuid*`, `request_id`, `trace_id`, `timestamp`, `nanoid`, `ulid`, etc.).
#[must_use]
pub fn is_volatile_identifier(ident: &str) -> bool {
    let lower = ident.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "uuid"
            | "uuid1"
            | "uuid4"
            | "uuid7"
            | "uuidv4"
            | "uuidv7"
            | "randomuuid"
            | "random_uuid"
            | "request_id"
            | "requestid"
            | "req_id"
            | "reqid"
            | "trace_id"
            | "traceid"
            | "timestamp"
            | "time_stamp"
            | "nanoid"
            | "ulid"
    ) || lower.ends_with("_timestamp")
        || lower.starts_with("timestamp_")
        || ident.ends_with("Timestamp")
        || lower.ends_with("_request_id")
        || lower.ends_with("_trace_id")
        || ident.ends_with("RequestId")
        || ident.ends_with("TraceId")
        || lower.ends_with("_uuid")
        || ident.ends_with("Uuid")
        || ident.ends_with("UUID")
}

/// Inspect a member / attribute chain (e.g. `Date.now`, `datetime.now`,
/// `time.time`, `crypto.randomUUID`, `req.request_id`) and return a matched
/// volatile label if present.
#[must_use]
pub fn match_volatile_member(obj_text: &str, prop_text: &str) -> Option<String> {
    let obj_tail = obj_text.rsplit('.').next().unwrap_or(obj_text).trim();
    let prop = prop_text.trim();

    if (obj_tail == "Date" && prop == "now")
        || (matches!(obj_tail, "datetime" | "dt") && matches!(prop, "now" | "utcnow"))
        || (obj_tail == "time" && matches!(prop, "time" | "time_ns" | "monotonic" | "perf_counter"))
        || (obj_tail == "performance" && prop == "now")
    {
        return Some(format!("{obj_tail}.{prop}"));
    }

    if is_volatile_identifier(prop) {
        return Some(format!("{obj_tail}.{prop}"));
    }

    None
}

/// Inspect a dynamic AST expression (already verified NOT to be a plain static
/// string literal) for volatile identifiers or clock/UUID calls.
fn find_volatile_in_expr(root: Node<'_>, source: &str, language: Language) -> Option<String> {
    let bytes = source.as_bytes();
    let mut stack = vec![unwrap_wrappers(root)];

    while let Some(node) = stack.pop() {
        let node = unwrap_wrappers(node);
        match node.kind() {
            // For string literals: skip static literal text completely; only
            // inspect dynamic interpolation/substitution subtrees!
            "string" => {
                if language == Language::Python {
                    let mut cursor = node.walk();
                    let interps: Vec<Node<'_>> = node
                        .named_children(&mut cursor)
                        .filter(|c| c.kind() == "interpolation")
                        .collect();
                    for child in interps.into_iter().rev() {
                        stack.push(child);
                    }
                }
                continue;
            }
            "template_string" => {
                let mut cursor = node.walk();
                let subs: Vec<Node<'_>> = node
                    .named_children(&mut cursor)
                    .filter(|c| c.kind() == "template_substitution")
                    .collect();
                for child in subs.into_iter().rev() {
                    stack.push(child);
                }
                continue;
            }
            "attribute" if language == Language::Python => {
                if let (Some(obj), Some(attr)) = (
                    node.child_by_field_name("object"),
                    node.child_by_field_name("attribute"),
                ) {
                    let obj_text = obj.utf8_text(bytes).unwrap_or("").trim();
                    let attr_text = attr.utf8_text(bytes).unwrap_or("").trim();
                    if let Some(hit) = match_volatile_member(obj_text, attr_text) {
                        return Some(hit);
                    }
                    // Also keep walking the object side (e.g. `datetime.now().isoformat()`).
                    stack.push(obj);
                    continue;
                }
            }
            "member_expression" if language != Language::Python => {
                if let (Some(obj), Some(prop)) = (
                    node.child_by_field_name("object"),
                    node.child_by_field_name("property"),
                ) {
                    let obj_text = obj.utf8_text(bytes).unwrap_or("").trim();
                    let prop_text = prop.utf8_text(bytes).unwrap_or("").trim();
                    if let Some(hit) = match_volatile_member(obj_text, prop_text) {
                        return Some(hit);
                    }
                    stack.push(obj);
                    continue;
                }
            }
            "identifier" => {
                if let Ok(ident) = node.utf8_text(bytes) {
                    let ident = ident.trim();
                    if is_volatile_identifier(ident) {
                        return Some(ident.to_string());
                    }
                }
                continue;
            }
            _ => {}
        }

        let children = non_comment_named_children(node);
        for child in children.into_iter().rev() {
            stack.push(child);
        }
    }

    None
}

impl Rule for CacheOpenaiVolatilePromptCacheKeyRule {
    fn id(&self) -> &'static str {
        "cache-openai-volatile-prompt-cache-key"
    }

    fn severity(&self) -> Severity {
        Severity::High
    }

    fn supported_languages(&self) -> &'static [Language] {
        &[Language::Python, Language::Typescript, Language::Javascript]
    }

    fn check(&self, source: &str, language: Language, path: &str) -> Vec<Finding> {
        if is_test_fixture(path) || !source.contains("prompt_cache_key") {
            return vec![];
        }

        let Ok(tree) = parse_cached(source, language) else {
            return vec![];
        };

        let bytes = source.as_bytes();
        let mut findings = Vec::new();
        let mut stack = vec![tree.root_node()];

        while let Some(node) = stack.pop() {
            let value_node = match node.kind() {
                "keyword_argument" if language == Language::Python => node
                    .child_by_field_name("name")
                    .and_then(|n| n.utf8_text(bytes).ok())
                    .filter(|n| n.trim() == "prompt_cache_key")
                    .and_then(|_| node.child_by_field_name("value")),
                "pair" => pair_key_name(node, source)
                    .filter(|&k| k == "prompt_cache_key")
                    .and_then(|_| node.child_by_field_name("value")),
                _ => None,
            };

            if let Some(val) = value_node {
                // Static string literals are never volatile.
                if plain_string_literal_value(val, source, language).is_none()
                    && static_plain_string_text(val, source, language).is_none()
                {
                    if let Some(volatile_token) = find_volatile_in_expr(val, source, language) {
                        let line = node.start_position().row as u32 + 1;
                        findings.push(Finding {
                            rule_id: self.id().to_string(),
                            severity: self.severity(),
                            file: path.to_string(),
                            line,
                            message: format!(
                                "`prompt_cache_key` embeds volatile value `{volatile_token}`. \
                                 Per-request IDs or timestamps produce a unique cache key on \
                                 every call, breaking OpenAI prompt-cache shard locality and \
                                 collapsing cache hit rates."
                            ),
                            confidence: 0.95,
                            fix_hint: Some(
                                "Use a stable, low-cardinality workload or tenant key (e.g. \
                                 \"support-triage-v1\" or f\"triage-{tenant_id}-v1\") instead of \
                                 per-request UUIDs, trace/request IDs, or timestamps."
                                    .to_string(),
                            ),
                        });
                    }
                }
                continue;
            }

            let children = non_comment_named_children(node);
            for child in children.into_iter().rev() {
                stack.push(child);
            }
        }

        findings.sort_by_key(|f| f.line);
        findings
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn python_detects_volatile_interpolations_and_calls_in_prompt_cache_key() {
        let rule = CacheOpenaiVolatilePromptCacheKeyRule::new();

        let py_uuid = r#"
import uuid
from openai import OpenAI
client = OpenAI()
client.responses.create(
    model="gpt-5.4",
    prompt_cache_key=f"agent-{uuid.uuid4()}",
    input="hi",
)
"#;
        let f1 = rule.check(py_uuid, Language::Python, "/src/agent.py");
        assert_eq!(f1.len(), 1);
        assert_eq!(f1[0].rule_id, "cache-openai-volatile-prompt-cache-key");
        assert_eq!(f1[0].severity, Severity::High);
        assert!(f1[0].message.contains("uuid.uuid4"));

        let py_datetime = r#"
from datetime import datetime
from openai import OpenAI
client = OpenAI()
client.chat.completions.create(
    model="gpt-5.4",
    prompt_cache_key=f"chat-{datetime.now().isoformat()}",
    messages=[{"role": "user", "content": "hi"}],
)
"#;
        assert_eq!(
            rule.check(py_datetime, Language::Python, "/src/agent.py")
                .len(),
            1
        );

        let py_time_and_req = r#"
import time
from openai import OpenAI
client = OpenAI()
client.chat.completions.create(
    model="gpt-5.4",
    prompt_cache_key="req-" + str(time.time()),
    messages=[],
)
client.responses.create(
    model="gpt-5.4",
    prompt_cache_key=f"trace-{trace_id}",
    input="x",
)
"#;
        assert_eq!(
            rule.check(py_time_and_req, Language::Python, "/src/agent.py")
                .len(),
            2
        );
    }

    #[test]
    fn ts_and_js_detect_volatile_template_literals_and_calls() {
        let rule = CacheOpenaiVolatilePromptCacheKeyRule::new();

        let ts_random_uuid = r#"
import OpenAI from "openai";
const client = new OpenAI();
await client.responses.create({
  model: "gpt-5.4",
  prompt_cache_key: `triage-${crypto.randomUUID()}`,
  input: "hi",
});
"#;
        let f1 = rule.check(ts_random_uuid, Language::Typescript, "/src/agent.ts");
        assert_eq!(f1.len(), 1);
        assert!(f1[0].message.contains("randomUUID"));

        let ts_date_now = r#"
import OpenAI from "openai";
const client = new OpenAI();
await client.chat.completions.create({
  model: "gpt-5.4",
  prompt_cache_key: `triage-${Date.now()}`,
  messages: [{ role: "user", content: "hi" }],
});
"#;
        let f2 = rule.check(ts_date_now, Language::Typescript, "/src/agent.ts");
        assert_eq!(f2.len(), 1);
        assert!(f2[0].message.contains("Date.now"));

        let js_nanoid = r#"
const { nanoid } = require("nanoid");
const OpenAI = require("openai");
const client = new OpenAI();
client.chat.completions.create({
  model: "gpt-5.4",
  prompt_cache_key: `job-${nanoid()}`,
  messages: [],
});
"#;
        assert_eq!(
            rule.check(js_nanoid, Language::Javascript, "/src/job.js")
                .len(),
            1
        );

        let ts_request_id = r#"
import OpenAI from "openai";
const client = new OpenAI();
client.responses.create({
  model: "gpt-5.4",
  prompt_cache_key: `chat-${req.request_id}`,
  input: "hi",
});
"#;
        assert_eq!(
            rule.check(ts_request_id, Language::Typescript, "/src/job.ts")
                .len(),
            1
        );
    }

    #[test]
    fn negative_static_and_stable_tenant_keys_never_fire() {
        let rule = CacheOpenaiVolatilePromptCacheKeyRule::new();

        let py_stable = r#"
from openai import OpenAI
client = OpenAI()
client.responses.create(
    model="gpt-5.4",
    prompt_cache_key="support-triage-v1",
    input="hi",
)
client.responses.create(
    model="gpt-5.4",
    prompt_cache_key=f"support-{tenant_id}-v2",
    input="hi",
)
# Static text containing the word "uuid" must not fire when only tenant_id is interpolated.
client.responses.create(
    model="gpt-5.4",
    prompt_cache_key=f"uuid-lookup-{org_id}",
    input="hi",
)
# Static literal mentioning timestamp must not fire.
client.responses.create(
    model="gpt-5.4",
    prompt_cache_key="timestamp-parser-v1",
    input="hi",
)
"#;
        assert!(rule
            .check(py_stable, Language::Python, "/src/agent.py")
            .is_empty());

        let ts_stable = r#"
import OpenAI from "openai";
const client = new OpenAI();
await client.responses.create({
  model: "gpt-5.4",
  prompt_cache_key: `triage-${workspaceId}-v1`,
  input: "hi",
});
// Commented volatile key must not fire:
// prompt_cache_key: `triage-${Date.now()}`
"#;
        assert!(rule
            .check(ts_stable, Language::Typescript, "/src/agent.ts")
            .is_empty());
    }
}
