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
