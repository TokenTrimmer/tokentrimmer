//! Rule: `cache-openai-volatile-prompt-cache-key`
//!
//! Reports a `prompt_cache_key` passed to an OpenAI request when part of it is
//! new every time: a generated ID, a clock reading finer than a day, or a value
//! named `request_id`.
//!
//! OpenAI keeps cached prompts separate by key, so a key that never repeats
//! cannot reuse the cache. A fallback (`key ?? crypto.randomUUID()`) or a key made once and
//! reused across requests is not reported.

use tt_inspect_core::parse::parse_cached;
use tt_inspect_core::tree_sitter::Node;
use tt_inspect_core::{Finding, Language, Rule, Severity};

use super::ast_util::{is_test_fixture, non_comment_named_children, pair_key_name};
use super::resolve::{
    is_request_callee, recomputed_per_call, uses_non_vendor_endpoint, volatility, DynamicPart,
    FileCtx, PromptPart,
};

/// Fires when `prompt_cache_key` changes on every request.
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
///
/// The autofixer uses this wider list to decide whether a key it was already
/// told to fix has anything worth keeping. The rule itself does not use it.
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

/// `true` for names that mean "one per request" by convention. Names such as
/// `trace_id` or `conversation_uuid` can cover many requests, so they do not count.
fn is_request_id_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase().replace('_', "");
    matches!(lower.as_str(), "requestid" | "reqid")
}

/// The part of a cache key that is new on every request, if any.
fn per_request_value<'a>(ctx: &FileCtx<'a>, key: Node<'a>, call: Node<'a>) -> Option<&'a str> {
    ctx.prompt_parts(key).into_iter().find_map(|part| {
        let PromptPart::Dynamic(value) = part else {
            return None;
        };
        let resolved = DynamicPart {
            expr: ctx.resolve(value.expr),
            ..value
        };
        if volatility(ctx, &resolved).is_some() {
            return recomputed_per_call(ctx, resolved.expr, call).then(|| ctx.text(value.expr));
        }
        let name = ctx.text(value.expr);
        let bare = ["str(", "String("]
            .iter()
            .find_map(|cast| name.strip_prefix(cast)?.strip_suffix(')'))
            .unwrap_or(name);
        is_request_id_name(bare.rsplit('.').next().unwrap_or(bare)).then_some(name)
    })
}

/// The SDK request a node is an argument of, looking through nested dicts such
/// as `extra_body={...}`.
fn enclosing_request<'a>(ctx: &FileCtx<'a>, node: Node<'a>) -> Option<Node<'a>> {
    let mut cur = node.parent();
    while let Some(n) = cur {
        match n.kind() {
            "call" | "call_expression" => {
                let callee = n.child_by_field_name("function")?;
                return is_request_callee(ctx.text(callee)).then_some(n);
            }
            "pair" | "object" | "dictionary" | "keyword_argument" | "argument_list"
            | "arguments" => cur = n.parent(),
            _ => return None,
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
        if is_test_fixture(path)
            || !source.contains("prompt_cache_key")
            || uses_non_vendor_endpoint(source)
        {
            return vec![];
        }

        let Ok(tree) = parse_cached(source, language) else {
            return vec![];
        };

        let ctx = FileCtx::new(&tree, source, language);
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
                if let Some(value) = enclosing_request(&ctx, node)
                    .and_then(|call| per_request_value(&ctx, val, call))
                {
                    findings.push(Finding {
                        rule_id: self.id().to_string(),
                        severity: self.severity(),
                        file: path.to_string(),
                        line: node.start_position().row as u32 + 1,
                        message: format!(
                            "`prompt_cache_key` contains `{value}`, which is new on every \
                             request. OpenAI keeps cached prompts separate by key, so these \
                             requests cannot reuse each other's cache."
                        ),
                        confidence: 0.95,
                        fix_hint: Some(
                            "Use a key that repeats, such as the prompt's name and version \
                             (\"support-triage-v1\") or a user or conversation ID."
                                .to_string(),
                        ),
                    });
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
    prompt_cache_key=f"trace-{request_id}",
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
    fn keys_that_can_repeat_across_requests_never_fire() {
        let rule = CacheOpenaiVolatilePromptCacheKeyRule::new();
        for src in [
            // A fallback for when the caller gives no key.
            "client.responses.create({ prompt_cache_key: options?.key ?? crypto.randomUUID() });",
            // Made once per client, not per request.
            "layer({ config: { prompt_cache_key: crypto.randomUUID() } });",
            "client.responses.create({ prompt_cache_key: conversationUuid });",
            "client.responses.create({ prompt_cache_key: `t-${trace_id}` });",
            // Reused by every turn of the loop.
            "async function chat() { const key = crypto.randomUUID(); while (true) { await client.responses.create({ prompt_cache_key: key }); } }",
        ] {
            assert!(
                rule.check(src, Language::Typescript, "/src/a.ts").is_empty(),
                "fired on {src}"
            );
        }
        let once = "async function ask() { const key = crypto.randomUUID(); return client.responses.create({ prompt_cache_key: key }); }";
        assert_eq!(rule.check(once, Language::Typescript, "/src/a.ts").len(), 1);
        let nested = "client.chat.completions.create(extra_body={\"prompt_cache_key\": str(uuid.uuid4())})\n";
        assert_eq!(rule.check(nested, Language::Python, "/src/a.py").len(), 1);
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
