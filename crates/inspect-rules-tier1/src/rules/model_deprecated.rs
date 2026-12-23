//! Rule: `model-deprecated`
//!
//! Reports calls whose `model` argument is a model the vendor has shut down or
//! has given a shutdown date. The model has to be the literal argument, or a
//! name the file binds once to that literal, and it has to match the vendor's
//! ID exactly. See [`crate::model_retirements`] for the dated table.
//!
//! Files that point their client at another endpoint (Azure, Bedrock, Vertex, a
//! proxy, a local server) are skipped: that service sets its own dates and may
//! reuse the name for something else.

use tt_inspect_core::parse::parse_cached;
use tt_inspect_core::tree_sitter::{Node, Tree};
use tt_inspect_core::{Finding, Language, Rule, Severity};

use super::ast_util::{
    collect_matching_call_or_new_nodes, is_test_fixture, non_comment_named_children,
    plain_string_literal_value, MatchedCall,
};
use super::resolve::{arg_node, uses_non_vendor_endpoint, FileCtx};
use crate::model_retirements::{model_retirement, ModelRetirement};

/// Fires when a call names a model that is shut down or has a shutdown date.
pub struct ModelDeprecatedRule;

impl ModelDeprecatedRule {
    /// Create a new instance of this rule.
    pub fn new() -> Self {
        Self
    }
}

impl Default for ModelDeprecatedRule {
    fn default() -> Self {
        Self::new()
    }
}

/// `true` for calls that select a model by name through a vendor SDK, a
/// LangChain chat class, or a Vercel AI SDK provider (`openai("gpt-…")`).
#[must_use]
pub fn is_model_selecting_callee(callee: &str) -> bool {
    const SUFFIXES: &[&str] = &[
        "completions.create",
        "completions.parse",
        "completions.stream",
        // OpenAI Python SDK before 1.0, `ChatCompletion` included.
        "Completion.create",
        "Completion.acreate",
        "messages.create",
        "messages.stream",
        "messages.parse",
        "responses.create",
        "responses.parse",
        "responses.stream",
        "generate_content",
        "generate_content_stream",
        "generateContent",
        "generateContentStream",
        "GenerativeModel",
        "getGenerativeModel",
        "ChatOpenAI",
        "ChatAnthropic",
        "ChatGoogleGenerativeAI",
    ];
    SUFFIXES.iter().any(|s| callee.ends_with(s)) || is_model_positional_callee(callee)
}

/// `true` when the model is the first positional argument.
#[must_use]
pub fn is_model_positional_callee(callee: &str) -> bool {
    matches!(
        callee,
        "openai" | "openai.chat" | "openai.responses" | "anthropic" | "google"
    ) || callee.ends_with("GenerativeModel")
}

fn model_argument<'a>(ctx: &FileCtx<'a>, call: Node<'a>, callee: &str) -> Option<Node<'a>> {
    if let Some(node) = arg_node(ctx, call, &["model", "model_name", "modelName"]) {
        return Some(node);
    }
    if !is_model_positional_callee(callee) {
        return None;
    }
    // `openai("gpt-…")` only names a model in the Vercel AI SDK.
    if !callee.ends_with("GenerativeModel") && !ctx.source.contains("@ai-sdk/") {
        return None;
    }
    non_comment_named_children(call.child_by_field_name("arguments")?)
        .into_iter()
        .next()
}

/// Each call that names a retired model, with the literal holding the name.
pub(crate) fn retired_calls<'a>(
    ctx: &FileCtx<'a>,
    tree: &'a Tree,
) -> Vec<(MatchedCall<'a>, Node<'a>, ModelRetirement)> {
    collect_matching_call_or_new_nodes(tree, ctx.source, |c, _| is_model_selecting_callee(c))
        .into_iter()
        .filter_map(|call| {
            let literal = ctx.resolve(model_argument(ctx, call.node, call.callee)?);
            let model = plain_string_literal_value(literal, ctx.source, ctx.language)?;
            Some((call, literal, model_retirement(model)?))
        })
        .collect()
}

impl Rule for ModelDeprecatedRule {
    fn id(&self) -> &'static str {
        "model-deprecated"
    }

    fn severity(&self) -> Severity {
        Severity::High
    }

    fn supported_languages(&self) -> &'static [Language] {
        &[Language::Python, Language::Typescript, Language::Javascript]
    }

    fn check(&self, source: &str, language: Language, path: &str) -> Vec<Finding> {
        if is_test_fixture(path) || uses_non_vendor_endpoint(source) {
            return vec![];
        }
        let Ok(tree) = parse_cached(source, language) else {
            return vec![];
        };
        let ctx = FileCtx::new(&tree, source, language);

        let mut findings = Vec::new();
        for (call, _, retired) in retired_calls(&ctx, &tree) {
            // A model that still answers today is a warning, not a failure.
            let severity = if retired.is_shut_down() {
                Severity::High
            } else {
                Severity::Medium
            };
            findings.push(Finding {
                rule_id: self.id().to_string(),
                severity,
                file: path.to_string(),
                line: call.line,
                message: format!(
                    "{}'s shutdown date for `{}` is {}. Requests to it fail from that date.",
                    retired.vendor, retired.model, retired.shutdown
                ),
                confidence: 0.97,
                fix_hint: Some(if retired.name_change_only {
                    format!(
                        "Move to `{}` or another current {} model, and check your prompts against it.",
                        retired.replacement, retired.vendor
                    )
                } else {
                    format!(
                        "Move to `{}`. This needs request changes as well as a new model name.",
                        retired.replacement
                    )
                }),
            });
        }
        findings
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn py(source: &str) -> Vec<Finding> {
        ModelDeprecatedRule::new().check(source, Language::Python, "/src/app.py")
    }

    fn ts(source: &str) -> Vec<Finding> {
        ModelDeprecatedRule::new().check(source, Language::Typescript, "/src/app.ts")
    }

    #[test]
    fn reports_shut_down_and_announced_models_with_their_date() {
        let f = py("client.chat.completions.create(model=\"gpt-4\", messages=[])\n");
        assert_eq!(f.len(), 1);
        assert_eq!(f[0].severity, Severity::High);
        assert!(
            f[0].message.contains("`gpt-4` is 2026-10-23"),
            "{}",
            f[0].message
        );

        let f = py("client.chat.completions.create(model=\"gpt-4o\", messages=[])\n");
        assert_eq!(f[0].severity, Severity::Medium);
        assert!(f[0].message.contains("2027-01-14"), "{}", f[0].message);

        let f = ts("c.messages.create({ model: 'claude-3-5-sonnet-20241022', messages: [] });\n");
        assert!(
            f[0].message.starts_with("Anthropic's shutdown date"),
            "{}",
            f[0].message
        );
    }

    #[test]
    fn names_the_model_actually_used() {
        let f = py("client.chat.completions.create(model=\"gpt-4-1106-preview\", messages=[])\n");
        assert!(
            f[0].message.contains("`gpt-4-1106-preview`"),
            "{}",
            f[0].message
        );
    }

    #[test]
    fn follows_a_name_bound_once_but_not_twice() {
        assert_eq!(
            py("MODEL = \"gpt-4\"\nclient.chat.completions.create(model=MODEL, messages=[])\n")
                .len(),
            1
        );
        assert!(py(
            "MODEL = \"gpt-4\"\nMODEL = pick()\nclient.chat.completions.create(model=MODEL, messages=[])\n"
        )
        .is_empty());
        assert!(py(
            "def run(model=\"gpt-4\"):\n    client.chat.completions.create(model=model, messages=[])\n"
        )
        .is_empty());
    }

    #[test]
    fn ignores_a_model_name_outside_the_model_argument() {
        assert!(ts(
            "c.chat.completions.create({ model: m, max_tokens: m === 'gpt-4-vision-preview' ? 4096 : null, messages: [] });\n"
        )
        .is_empty());
    }

    #[test]
    fn skips_clients_that_do_not_talk_to_the_vendor() {
        for client in [
            "AzureOpenAI()",
            "OpenAI(base_url=\"http://localhost:1234/v1\")",
            "OpenAI(base_url=os.environ[\"LLM_URL\"])",
        ] {
            let src = format!(
                "client = {client}\nclient.chat.completions.create(model=\"gpt-4\", messages=[])\n"
            );
            assert!(py(&src).is_empty(), "fired for {client}");
        }
        assert_eq!(
            py("client = OpenAI(base_url=\"https://api.openai.com/v1\")\nclient.chat.completions.create(model=\"gpt-4\", messages=[])\n").len(),
            1
        );
    }

    #[test]
    fn covers_langchain_and_vercel_ai_sdk() {
        assert_eq!(
            py("llm = ChatOpenAI(model_name=\"gpt-3.5-turbo\")\n").len(),
            1
        );
        assert_eq!(
            ts("const llm = new ChatOpenAI({ modelName: 'gpt-4' });\n").len(),
            1
        );
        assert_eq!(
            ts("import { openai } from '@ai-sdk/openai';\nstreamText({ model: openai('gpt-4-turbo') });\n").len(),
            1
        );
        assert!(ts("const x = openai('gpt-4-turbo');\n").is_empty());
    }

    #[test]
    fn current_models_do_not_fire() {
        assert!(py("client.chat.completions.create(model=\"gpt-5.4\", messages=[])\n").is_empty());
        assert!(
            ts("c.messages.create({ model: \"claude-sonnet-4-6\", messages: [] });\n").is_empty()
        );
        assert!(py("m = genai.GenerativeModel(\"gemini-2.5-pro\")\n").is_empty());
    }
}
