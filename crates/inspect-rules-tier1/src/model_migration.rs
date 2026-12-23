//! What it takes to move code off a retired model.
//!
//! [`retired_model_calls`] lists the calls that are certain to use one, and what
//! besides the model name has to change. [`retired_model_mentions`] lists every
//! other place a retired model is named. Those may be a default, a setting or a
//! price table, so a person has to look at them.

use tt_inspect_core::parse::parse_cached;
use tt_inspect_core::tree_sitter::Node;
use tt_inspect_core::Language;

use crate::model_retirements::{model_retirement, ModelRetirement};
use crate::rules::ast_util::{find_top_level_arg, non_comment_named_children, ArgMatch};
use crate::rules::model_deprecated::retired_calls;
use crate::rules::openai_reasoning_deprecated_max_tokens::is_reasoning_or_gpt56_model;
use crate::rules::resolve::FileCtx;

/// A call that names a retired model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetiredCall {
    /// 1-based line the call starts on.
    pub line: u32,
    /// 1-based line of the model name, which is where the edit goes. Differs
    /// from `line` when the call uses a constant.
    pub model_line: u32,
    /// The model, its shutdown date and its replacement.
    pub retirement: ModelRetirement,
    /// What has to change besides the model name; see [`rename_obstacles`].
    pub obstacles: Vec<String>,
}

/// Every call in `source` that is certain to use a retired model.
///
/// This does not check which service the client talks to; see
/// [`talks_to_another_service`].
#[must_use]
pub fn retired_model_calls(source: &str, language: Language) -> Vec<RetiredCall> {
    let Ok(tree) = parse_cached(source, language) else {
        return vec![];
    };
    let ctx = FileCtx::new(&tree, source, language);
    retired_calls(&ctx, &tree)
        .into_iter()
        .map(|(call, literal, retirement)| RetiredCall {
            line: call.line,
            model_line: literal.start_position().row as u32 + 1,
            obstacles: rename_obstacles(
                source,
                call.node,
                call.callee,
                language,
                retirement.model,
                retirement.replacement,
            ),
            retirement,
        })
        .collect()
}

/// `true` when the file points its client at something other than the vendor's
/// own API, such as Azure, Bedrock or a proxy. That service sets its own dates.
#[must_use]
pub fn talks_to_another_service(source: &str) -> bool {
    crate::rules::resolve::uses_non_vendor_endpoint(source)
}

/// Parameters that `model` accepts and its replacement may reject.
fn rejected_parameters(model: &str, replacement: &str) -> &'static [&'static str] {
    if is_reasoning_or_gpt56_model(model) {
        &[]
    } else if replacement.starts_with("gpt-") {
        &[
            "max_tokens",
            "temperature",
            "top_p",
            "presence_penalty",
            "frequency_penalty",
            "logit_bias",
            "logprobs",
            "stop",
        ]
    } else if replacement.starts_with("claude-") && !replacement.starts_with("claude-haiku-4") {
        // https://platform.claude.com/docs/en/about-claude/model-deprecations#api-parameter-deprecations
        &["temperature", "top_p", "top_k", "thinking"]
    } else {
        &[]
    }
}

/// Why changing only the model name in this call may not be enough. Empty when
/// nothing in the call stands in the way.
#[must_use]
pub fn rename_obstacles(
    source: &str,
    call: Node<'_>,
    callee: &str,
    language: Language,
    model: &str,
    replacement: &str,
) -> Vec<String> {
    let arg_text = |name: &str| {
        find_top_level_arg(call, source, language, &[name]).map(|found| match found {
            ArgMatch::Value(value) => &source[value.byte_range()],
            ArgMatch::JsShorthand => "",
        })
    };
    let mut obstacles: Vec<String> = rejected_parameters(model, replacement)
        .iter()
        .filter(|name| arg_text(name).is_some())
        .map(|name| format!("this call sets `{name}`, which `{replacement}` may reject"))
        .collect();

    let spreads_arguments = call
        .child_by_field_name("arguments")
        .map(non_comment_named_children)
        .unwrap_or_default()
        .into_iter()
        .flat_map(|arg| match arg.kind() {
            "object" => non_comment_named_children(arg),
            _ => vec![arg],
        })
        .any(|arg| matches!(arg.kind(), "dictionary_splat" | "spread_element"));
    if spreads_arguments {
        obstacles.push(
            "this call takes some arguments from another object, so its parameters cannot be checked"
                .into(),
        );
    }
    if !replacement.starts_with("gpt-") {
        return obstacles;
    }

    // https://developers.openai.com/api/docs/guides/migrate-to-responses: from
    // GPT-5.4 on, Chat Completions takes tools only with reasoning effort
    // `none`, which some of the replacements reject.
    let builds_chat_model = ["ChatOpenAI", "openai.chat"]
        .iter()
        .any(|suffix| callee.ends_with(suffix));
    let sends_chat_request = callee.contains("ompletion");
    if (sends_chat_request && (arg_text("tools").is_some() || arg_text("functions").is_some()))
        || (builds_chat_model && source.contains("tools"))
    {
        obstacles.push(
            "current OpenAI models limit tool calls on Chat Completions; move the call to the Responses API"
                .into(),
        );
    }
    let effort = arg_text("reasoning_effort").or_else(|| arg_text("reasoning"));
    if effort.is_some_and(|e| e.contains("none") || e.contains("minimal")) {
        obstacles.push(
            "this call sets a reasoning effort that some current OpenAI models reject".into(),
        );
    }
    obstacles
}

/// A retired model named somewhere in a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModelMention {
    /// 1-based line.
    pub line: u32,
    /// The model, its shutdown date and its replacement.
    pub retirement: ModelRetirement,
}

/// Every retired model `source` names as a whole value: `"gpt-4o"` or
/// `"openai/gpt-4o"`, and in settings files also `model: gpt-4o` without quotes.
#[must_use]
pub fn retired_model_mentions(source: &str, is_settings_file: bool) -> Vec<ModelMention> {
    let in_id = |c: char| c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_');
    let mut out: Vec<ModelMention> = Vec::new();
    for (row, line) in source.lines().enumerate() {
        let mut at = 0;
        while let Some(start) = line[at..].find(in_id).map(|i| at + i) {
            let end = line[start..]
                .find(|c| !in_id(c))
                .map_or(line.len(), |i| start + i);
            at = end;
            let Some(retirement) = model_retirement(&line[start..end]) else {
                continue;
            };
            if is_whole_value(&line[..start], &line[end..], is_settings_file) {
                let mention = ModelMention {
                    line: row as u32 + 1,
                    retirement,
                };
                if out.last() != Some(&mention) {
                    out.push(mention);
                }
            }
        }
    }
    out
}

/// Whether the text between `before` and `after` is a complete value, allowing
/// a provider prefix such as `openai/`.
fn is_whole_value(before: &str, after: &str, is_settings_file: bool) -> bool {
    const QUOTES: [char; 3] = ['"', '\'', '`'];
    let outside = before.trim_end_matches(|c: char| {
        c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_' | '/' | ':')
    });
    let prefix = &before[outside.len()..];
    let has_provider =
        prefix.is_empty() || (prefix.ends_with(['/', ':']) && !prefix.contains("//"));
    // Notebooks store code as JSON strings, so the quotes are escaped.
    if has_provider
        && outside.ends_with(QUOTES)
        && after
            .strip_prefix('\\')
            .unwrap_or(after)
            .starts_with(QUOTES)
    {
        return true;
    }
    if !is_settings_file {
        return false;
    }
    let rest = after.trim_start();
    let ends = rest.is_empty() || (rest.starts_with('#') && rest.len() < after.len());
    let key = before[..before.rfind([' ', '=', '\t']).map_or(0, |i| i + 1)].trim_end();
    ends && !prefix.contains("//")
        && (key.ends_with([':', '=']) || key.trim_start() == "-" || before.trim_start().is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn py(source: &str) -> Vec<RetiredCall> {
        retired_model_calls(source, Language::Python)
    }

    #[test]
    fn a_plain_call_only_needs_a_new_name() {
        let calls = py("client.responses.create(model=\"gpt-4o\", input=q)\n");
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].retirement.shutdown, "2027-01-14");
        assert_eq!(calls[0].obstacles, Vec::<String>::new());
    }

    #[test]
    fn lists_everything_else_that_has_to_change() {
        let calls = py("client.chat.completions.create(\n    model=\"gpt-4o\",\n    temperature=0,\n    max_tokens=5,\n    tools=T,\n    messages=m,\n)\n");
        let text = calls[0].obstacles.join("\n");
        for expected in ["`max_tokens`", "`temperature`", "Responses API"] {
            assert!(text.contains(expected), "{text}");
        }
        assert_eq!(calls[0].obstacles.len(), 3);
    }

    #[test]
    fn points_at_the_constant_when_there_is_one() {
        let calls = py("MODEL = \"gpt-4o\"\n\ndef f(q):\n    return c.responses.create(model=MODEL, input=q)\n");
        assert_eq!((calls[0].line, calls[0].model_line), (4, 1));
    }

    #[test]
    fn mentions_are_whole_values_only() {
        let lines = |source: &str, settings: bool| -> Vec<u32> {
            retired_model_mentions(source, settings)
                .iter()
                .map(|m| m.line)
                .collect()
        };
        for source in [
            "def f(model=\"gpt-4o\"): ...",
            "const m = 'openai/gpt-4o';",
            "x = `anthropic:claude-3-opus-20240229`",
            r#""source": ["client.create(model=\"gpt-4o\")\n"]"#,
        ] {
            assert_eq!(lines(source, false), [1], "missed in {source}");
        }
        for source in [
            "# gpt-4o was good at this",
            "\"gpt-4o-custom-deployment\"",
            "\"my-gpt-4o\"",
            "\"https://example.com/models/gpt-4o\"",
            "model: gpt-4o",
            "\"use gpt-4o here\"",
        ] {
            assert_eq!(lines(source, false), [0; 0], "fired for {source}");
        }
        for source in [
            "model: gpt-4o",
            "  - gpt-4o",
            "OPENAI_MODEL=gpt-4o",
            "model = \"gpt-4o\"",
            "model: openai/gpt-4o  # cheap",
        ] {
            assert_eq!(lines(source, true), [1], "missed in {source}");
        }
        for source in ["note: we left gpt-4o behind", "about: moving to gpt-4o"] {
            assert_eq!(lines(source, true), [0; 0], "fired for {source}");
        }
    }
}
