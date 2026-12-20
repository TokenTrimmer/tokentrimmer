//! Shared tree-sitter AST helpers for Tier-1 Inspect rules.

use tt_inspect_core::tree_sitter::{Node, Tree};
use tt_inspect_core::Language;

/// Return `true` when the file path indicates a test fixture that should be
/// excluded from production rule checks.
pub(crate) fn is_test_fixture(path: &str) -> bool {
    path.contains("/tests/")
        || path.contains("/should-detect/")
        || path.contains("/should-not-detect/")
}

/// Return all named children of `node`, excluding comments.
pub(crate) fn non_comment_named_children<'a>(node: Node<'a>) -> Vec<Node<'a>> {
    let mut cursor = node.walk();
    node.named_children(&mut cursor)
        .filter(|c| c.kind() != "comment")
        .collect()
}

/// Unwrap transparent TypeScript/JS expression wrappers (`as`, `satisfies`,
/// parentheses, non-null assertions) to reach the underlying value node.
pub(crate) fn unwrap_wrappers<'a>(mut node: Node<'a>) -> Node<'a> {
    loop {
        match node.kind() {
            "as_expression"
            | "satisfies_expression"
            | "parenthesized_expression"
            | "non_null_expression" => {
                let children = non_comment_named_children(node);
                let Some(first) = children.first().copied() else {
                    return node;
                };
                node = first;
            }
            _ => return node,
        }
    }
}

/// Strip matching surrounding quotes from a plain string literal token.
pub(crate) fn unquote_string_literal(raw: &str) -> Option<&str> {
    let s = raw.trim();
    if s.len() >= 6
        && ((s.starts_with("\"\"\"") && s.ends_with("\"\"\""))
            || (s.starts_with("'''") && s.ends_with("'''")))
    {
        return Some(&s[3..s.len() - 3]);
    }
    if s.len() >= 2
        && ((s.starts_with('"') && s.ends_with('"'))
            || (s.starts_with('\'') && s.ends_with('\''))
            || (s.starts_with('`') && s.ends_with('`')))
    {
        return Some(&s[1..s.len() - 1]);
    }
    None
}

/// Extract the static key name from a Python dictionary `pair` or JS/TS object `pair`.
pub(crate) fn pair_key_name<'a>(pair: Node<'a>, source: &'a str) -> Option<&'a str> {
    let key = pair.child_by_field_name("key")?;
    let raw = key.utf8_text(source.as_bytes()).ok()?.trim();
    match key.kind() {
        "property_identifier" | "identifier" => Some(raw),
        "string" => unquote_string_literal(raw),
        _ => unquote_string_literal(raw),
    }
}

/// Extract the unquoted value of a simple string literal AST node (rejecting
/// interpolated f-strings / template literals with substitutions).
pub(crate) fn plain_string_literal_value<'a>(
    node: Node<'a>,
    source: &'a str,
    language: Language,
) -> Option<&'a str> {
    let node = unwrap_wrappers(node);
    let bytes = source.as_bytes();
    match language {
        Language::Python => {
            if node.kind() != "string" {
                return None;
            }
            if has_descendant_kind(node, "interpolation") {
                return None;
            }
            let raw = node.utf8_text(bytes).ok()?.trim();
            // Reject f/b-prefixed strings; allow optional raw/unicode prefix.
            let stripped = strip_python_plain_prefix(raw)?;
            unquote_string_literal(stripped)
        }
        Language::Typescript | Language::Javascript => match node.kind() {
            "string" => {
                let raw = node.utf8_text(bytes).ok()?.trim();
                unquote_string_literal(raw)
            }
            "template_string" => {
                if has_descendant_kind(node, "template_substitution") {
                    return None;
                }
                let raw = node.utf8_text(bytes).ok()?.trim();
                unquote_string_literal(raw)
            }
            _ => None,
        },
        Language::Markdown => None,
    }
}

/// Strip Python `r`/`R`/`u`/`U` prefixes while rejecting `f`/`F`/`b`/`B`.
fn strip_python_plain_prefix(raw: &str) -> Option<&str> {
    let mut s = raw;
    for _ in 0..2 {
        let first = s.as_bytes().first().copied()?;
        if matches!(first, b'"' | b'\'') {
            return Some(s);
        }
        if matches!(first, b'r' | b'R' | b'u' | b'U') {
            s = &s[1..];
        } else {
            return None;
        }
    }
    if matches!(s.as_bytes().first(), Some(b'"' | b'\'')) {
        Some(s)
    } else {
        None
    }
}

/// Return `true` if any descendant (including `node`) has `kind`.
pub(crate) fn has_descendant_kind(node: Node<'_>, kind: &str) -> bool {
    let mut stack = vec![node];
    while let Some(cur) = stack.pop() {
        if cur.kind() == kind {
            return true;
        }
        let mut cursor = cur.walk();
        for child in cur.children(&mut cursor) {
            stack.push(child);
        }
    }
    false
}

/// Return `true` when `node` is a nullish literal (`None`, `null`, `undefined`).
pub(crate) fn is_nullish_literal(node: Node<'_>, source: &str, language: Language) -> bool {
    let node = unwrap_wrappers(node);
    let raw = node.utf8_text(source.as_bytes()).unwrap_or("").trim();
    match language {
        Language::Python => node.kind() == "none" || raw == "None",
        Language::Typescript | Language::Javascript => {
            matches!(node.kind(), "null" | "undefined") || matches!(raw, "null" | "undefined")
        }
        Language::Markdown => false,
    }
}

/// Return `true` when `node` is a literal boolean `True` (Python) or `true` (TS/JS).
pub(crate) fn is_boolean_true(node: Node<'_>, source: &str, language: Language) -> bool {
    let node = unwrap_wrappers(node);
    let raw = node.utf8_text(source.as_bytes()).unwrap_or("").trim();
    match language {
        Language::Python => node.kind() == "true" || raw == "True",
        Language::Typescript | Language::Javascript => node.kind() == "true" || raw == "true",
        Language::Markdown => false,
    }
}

/// Return `true` when `node` is a literal boolean `False` (Python) or `false` (TS/JS).
pub(crate) fn is_boolean_false(node: Node<'_>, source: &str, language: Language) -> bool {
    let node = unwrap_wrappers(node);
    let raw = node.utf8_text(source.as_bytes()).unwrap_or("").trim();
    match language {
        Language::Python => node.kind() == "false" || raw == "False",
        Language::Typescript | Language::Javascript => node.kind() == "false" || raw == "false",
        Language::Markdown => false,
    }
}

/// Parse a non-negative base-10 integer literal AST node (supporting Python and
/// JS/TS numeric separators like `16_000` and `24_576`).
pub(crate) fn parse_unsigned_int_literal(
    node: Node<'_>,
    source: &str,
    language: Language,
) -> Option<u64> {
    let node = unwrap_wrappers(node);
    let expected_kind = match language {
        Language::Python => "integer",
        Language::Typescript | Language::Javascript => "number",
        Language::Markdown => return None,
    };
    if node.kind() != expected_kind {
        return None;
    }
    let raw = node.utf8_text(source.as_bytes()).ok()?.trim();
    if raw.is_empty() || raw.starts_with('_') || raw.ends_with('_') {
        return None;
    }
    if !raw.bytes().all(|b| b.is_ascii_digit() || b == b'_') {
        return None;
    }
    if !raw.bytes().any(|b| b.is_ascii_digit()) {
        return None;
    }
    let digits: String = raw.chars().filter(|&c| c != '_').collect();
    digits.parse::<u64>().ok()
}

/// Extract the full static string text from either a plain non-interpolated
/// string literal OR a Python implicit `concatenated_string` whose every piece
/// is a plain non-interpolated string literal.
///
/// Deliberately returns `None` for variables, function calls, binary `+` / `*`
/// expressions, f-strings with interpolations, and JS/TS template literals with
/// `${...}` substitutions to prevent false positives on dynamic prompts.
pub(crate) fn static_plain_string_text(
    node: Node<'_>,
    source: &str,
    language: Language,
) -> Option<String> {
    let node = unwrap_wrappers(node);
    if let Some(s) = plain_string_literal_value(node, source, language) {
        return Some(s.to_string());
    }
    if language == Language::Python && node.kind() == "concatenated_string" {
        let pieces = non_comment_named_children(node);
        if pieces.is_empty() {
            return None;
        }
        let mut combined = String::new();
        for piece in pieces {
            let s = plain_string_literal_value(piece, source, language)?;
            combined.push_str(s);
        }
        return Some(combined);
    }
    None
}

/// Return `true` if `call` contains an opaque splat/spread (`**kwargs`, `*args`,
/// or `...opts`) that could supply hidden parameters at runtime.
pub(crate) fn has_opaque_spread_or_splat(call: Node<'_>, language: Language) -> bool {
    let Some(args) = call.child_by_field_name("arguments") else {
        return false;
    };
    let children = non_comment_named_children(args);
    match language {
        Language::Python => {
            for child in children {
                match child.kind() {
                    "list_splat" => return true,
                    "dictionary_splat" => {
                        let inner = non_comment_named_children(child);
                        match inner.first().copied() {
                            Some(dict) if dict.kind() == "dictionary" => {
                                if non_comment_named_children(dict)
                                    .iter()
                                    .any(|c| c.kind() == "dictionary_splat")
                                {
                                    return true;
                                }
                            }
                            _ => return true,
                        }
                    }
                    _ => {}
                }
            }
            false
        }
        Language::Typescript | Language::Javascript => {
            let Some(first_arg) = children.first().copied() else {
                return false;
            };
            let first_arg = unwrap_wrappers(first_arg);
            if first_arg.kind() != "object" {
                return true;
            }
            non_comment_named_children(first_arg)
                .iter()
                .any(|p| p.kind() == "spread_element")
        }
        Language::Markdown => false,
    }
}

/// Heuristic quick check for files importing or instantiating the OpenAI SDK.
pub(crate) fn looks_like_openai_sdk(source: &str) -> bool {
    source.contains("from openai")
        || source.contains("import openai")
        || source.contains("\"openai\"")
        || source.contains("'openai'")
        || source.contains("OpenAI(")
        || source.contains("new OpenAI")
        || source.contains("AsyncOpenAI")
        || source.contains("AzureOpenAI")
}

/// Heuristic quick check for files importing or instantiating the Anthropic SDK.
pub(crate) fn looks_like_anthropic_sdk(source: &str) -> bool {
    source.contains("import anthropic")
        || source.contains("from anthropic")
        || source.contains("@anthropic-ai/sdk")
        || source.contains("Anthropic(")
        || source.contains("new Anthropic")
        || source.contains("AsyncAnthropic")
        || source.contains("/v1/messages")
}

/// Heuristic quick check for files importing or instantiating a Google Gemini SDK.
pub(crate) fn looks_like_gemini_sdk(source: &str) -> bool {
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

/// Matched argument value inside a call or dict/object literal.
#[derive(Debug, Clone, Copy)]
pub(crate) enum ArgMatch<'a> {
    /// Explicit key/value assignment (`key=val` or `key: val`).
    Value(Node<'a>),
    /// JS/TS object property shorthand (`{ key }`).
    JsShorthand,
}

/// Find a key in a Python `dictionary` or JS/TS `object` literal.
pub(crate) fn find_pair_in_map<'a>(
    map: Node<'a>,
    source: &'a str,
    names: &[&str],
) -> Option<ArgMatch<'a>> {
    let bytes = source.as_bytes();
    for prop in non_comment_named_children(map) {
        match prop.kind() {
            "pair" => {
                if let Some(key) = pair_key_name(prop, source) {
                    if names.contains(&key) {
                        if let Some(val) = prop.child_by_field_name("value") {
                            return Some(ArgMatch::Value(val));
                        }
                    }
                }
            }
            "shorthand_property_identifier" => {
                if let Ok(ident) = prop.utf8_text(bytes) {
                    if names.contains(&ident.trim()) {
                        return Some(ArgMatch::JsShorthand);
                    }
                }
            }
            _ => {}
        }
    }
    None
}

/// Find a named top-level argument inside a Python call (`keyword_argument` or
/// inline `**{...}` dictionary splat) or JS/TS call (first-arg `object` literal).
pub(crate) fn find_top_level_arg<'a>(
    call: Node<'a>,
    source: &'a str,
    language: Language,
    names: &[&str],
) -> Option<ArgMatch<'a>> {
    let args = call.child_by_field_name("arguments")?;
    let bytes = source.as_bytes();

    match language {
        Language::Python => {
            for child in non_comment_named_children(args) {
                match child.kind() {
                    "keyword_argument" => {
                        let Some(name_node) = child.child_by_field_name("name") else {
                            continue;
                        };
                        let Ok(name) = name_node.utf8_text(bytes) else {
                            continue;
                        };
                        if names.contains(&name.trim()) {
                            if let Some(val) = child.child_by_field_name("value") {
                                return Some(ArgMatch::Value(val));
                            }
                        }
                    }
                    "dictionary_splat" => {
                        if let Some(dict) = non_comment_named_children(child)
                            .into_iter()
                            .find(|n| n.kind() == "dictionary")
                        {
                            if let Some(found) = find_pair_in_map(dict, source, names) {
                                return Some(found);
                            }
                        }
                    }
                    _ => {}
                }
            }
            None
        }
        Language::Typescript | Language::Javascript => {
            let first_arg = non_comment_named_children(args).into_iter().next()?;
            let first_arg = unwrap_wrappers(first_arg);
            if first_arg.kind() != "object" {
                return None;
            }
            find_pair_in_map(first_arg, source, names)
        }
        Language::Markdown => None,
    }
}

/// A matched AST call expression node.
#[derive(Debug, Clone, Copy)]
pub(crate) struct MatchedCall<'a> {
    pub(crate) node: Node<'a>,
    pub(crate) callee: &'a str,
    pub(crate) line: u32,
}

/// Collect every `call` / `call_expression` node in `tree` satisfying
/// `predicate(callee, call_text)` in ascending source byte order.
pub(crate) fn collect_matching_call_nodes<'a>(
    tree: &'a Tree,
    source: &'a str,
    predicate: impl Fn(&str, &str) -> bool,
) -> Vec<MatchedCall<'a>> {
    let bytes = source.as_bytes();
    let mut out = Vec::new();
    let mut stack = vec![tree.root_node()];

    while let Some(node) = stack.pop() {
        if matches!(node.kind(), "call" | "call_expression") {
            if let Some(func) = node.child_by_field_name("function") {
                let callee = func.utf8_text(bytes).unwrap_or("");
                let text = node.utf8_text(bytes).unwrap_or("");
                if predicate(callee, text) {
                    out.push(MatchedCall {
                        node,
                        callee,
                        line: node.start_position().row as u32 + 1,
                    });
                }
            }
        }
        let mut cursor = node.walk();
        let children: Vec<Node<'a>> = node.children(&mut cursor).collect();
        for child in children.into_iter().rev() {
            stack.push(child);
        }
    }

    out.sort_by_key(|c| (c.node.start_byte(), c.node.end_byte()));
    out
}

/// Collect every `call`, `call_expression`, or JS/TS `new_expression` node in
/// `tree` satisfying `predicate(callee, call_text)` in ascending byte order.
pub(crate) fn collect_matching_call_or_new_nodes<'a>(
    tree: &'a Tree,
    source: &'a str,
    predicate: impl Fn(&str, &str) -> bool,
) -> Vec<MatchedCall<'a>> {
    let bytes = source.as_bytes();
    let mut out = Vec::new();
    let mut stack = vec![tree.root_node()];

    while let Some(node) = stack.pop() {
        let callee_node = match node.kind() {
            "call" | "call_expression" => node.child_by_field_name("function"),
            "new_expression" => node.child_by_field_name("constructor"),
            _ => None,
        };
        if let Some(func) = callee_node {
            let callee = func.utf8_text(bytes).unwrap_or("");
            let text = node.utf8_text(bytes).unwrap_or("");
            if predicate(callee, text) {
                out.push(MatchedCall {
                    node,
                    callee,
                    line: node.start_position().row as u32 + 1,
                });
            }
        }
        let mut cursor = node.walk();
        let children: Vec<Node<'a>> = node.children(&mut cursor).collect();
        for child in children.into_iter().rev() {
            stack.push(child);
        }
    }

    out.sort_by_key(|c| (c.node.start_byte(), c.node.end_byte()));
    out
}

/// Return `true` when a JS/TS AST imports `module_name` via an ES
/// `import ... from "<module>"` (excluding `import type`), CommonJS
/// `require("<module>")`, or dynamic `import("<module>")`.
pub(crate) fn js_imports_module(
    tree: &Tree,
    source: &str,
    language: Language,
    module_name: &str,
) -> bool {
    if !matches!(language, Language::Typescript | Language::Javascript) {
        return false;
    }
    let bytes = source.as_bytes();
    let mut stack = vec![tree.root_node()];

    while let Some(node) = stack.pop() {
        match node.kind() {
            "import_statement" => {
                let stmt_text = node.utf8_text(bytes).unwrap_or("").trim_start();
                if !stmt_text.starts_with("import type ") && !stmt_text.starts_with("import type{")
                {
                    if let Some(src_node) = node.child_by_field_name("source") {
                        if plain_string_literal_value(src_node, source, language)
                            == Some(module_name)
                        {
                            return true;
                        }
                    }
                }
            }
            "call_expression" => {
                if let Some(func) = node.child_by_field_name("function") {
                    let callee = func.utf8_text(bytes).unwrap_or("").trim();
                    if matches!(callee, "require" | "import") {
                        if let Some(args) = node.child_by_field_name("arguments") {
                            if let Some(first) = non_comment_named_children(args).first().copied() {
                                if plain_string_literal_value(first, source, language)
                                    == Some(module_name)
                                {
                                    return true;
                                }
                            }
                        }
                    }
                }
            }
            _ => {}
        }

        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            stack.push(child);
        }
    }

    false
}

/// Return `true` when a JS/TS AST imports any module matching `prefix`
/// (`src == prefix || src.starts_with("{prefix}/")`) via ES `import`
/// (excluding `import type`), CommonJS `require(...)`, or dynamic `import(...)`.
pub(crate) fn js_imports_module_prefix(
    tree: &Tree,
    source: &str,
    language: Language,
    prefix: &str,
) -> bool {
    if !matches!(language, Language::Typescript | Language::Javascript) {
        return false;
    }
    let matches_prefix = |s: &str| {
        s == prefix
            || (s.len() > prefix.len()
                && s.starts_with(prefix)
                && s.as_bytes()[prefix.len()] == b'/')
    };
    let bytes = source.as_bytes();
    let mut stack = vec![tree.root_node()];

    while let Some(node) = stack.pop() {
        match node.kind() {
            "import_statement" => {
                let stmt_text = node.utf8_text(bytes).unwrap_or("").trim_start();
                if !stmt_text.starts_with("import type ") && !stmt_text.starts_with("import type{")
                {
                    if let Some(src_node) = node.child_by_field_name("source") {
                        if plain_string_literal_value(src_node, source, language)
                            .is_some_and(matches_prefix)
                        {
                            return true;
                        }
                    }
                }
            }
            "call_expression" => {
                if let Some(func) = node.child_by_field_name("function") {
                    let callee = func.utf8_text(bytes).unwrap_or("").trim();
                    if matches!(callee, "require" | "import") {
                        if let Some(args) = node.child_by_field_name("arguments") {
                            if let Some(first) = non_comment_named_children(args).first().copied() {
                                if plain_string_literal_value(first, source, language)
                                    .is_some_and(matches_prefix)
                                {
                                    return true;
                                }
                            }
                        }
                    }
                }
            }
            _ => {}
        }

        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            stack.push(child);
        }
    }

    false
}

/// Return `true` when a Python AST imports any non-relative module matching
/// `prefix` (`module == prefix || module.starts_with("{prefix}.")`).
pub(crate) fn py_imports_module_prefix(
    tree: &Tree,
    source: &str,
    language: Language,
    prefix: &str,
) -> bool {
    if language != Language::Python {
        return false;
    }
    let matches_prefix = |m: &str| {
        let m = m.trim();
        m == prefix
            || (m.len() > prefix.len()
                && m.starts_with(prefix)
                && m.as_bytes()[prefix.len()] == b'.')
    };
    let bytes = source.as_bytes();
    let mut stack = vec![tree.root_node()];

    while let Some(node) = stack.pop() {
        match node.kind() {
            "import_statement" => {
                for child in non_comment_named_children(node) {
                    match child.kind() {
                        "dotted_name" => {
                            if child.utf8_text(bytes).is_ok_and(matches_prefix) {
                                return true;
                            }
                        }
                        "aliased_import" => {
                            if let Some(name) = child.child_by_field_name("name") {
                                if name.utf8_text(bytes).is_ok_and(matches_prefix) {
                                    return true;
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
            "import_from_statement" => {
                // Only match absolute `dotted_name` imports, never `relative_import` (`from .agents ...`).
                if let Some(mod_node) = node.child_by_field_name("module_name") {
                    if mod_node.kind() == "dotted_name"
                        && mod_node.utf8_text(bytes).is_ok_and(matches_prefix)
                    {
                        return true;
                    }
                }
            }
            _ => {}
        }

        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            stack.push(child);
        }
    }

    false
}
