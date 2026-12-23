//! Conservative value resolution for the default rule set.
//!
//! The default rules may only report facts, so these helpers answer "what text
//! does this argument hold?" only when the file leaves no room for doubt, and
//! return nothing otherwise. A name is followed to its value only when the file
//! binds that name exactly once.

use std::cell::{Cell, OnceCell};
use std::collections::HashMap;
use std::sync::OnceLock;

use regex::Regex;
use tt_inspect_core::tree_sitter::{Node, Tree};
use tt_inspect_core::Language;

use super::ast_util::{
    find_top_level_arg, non_comment_named_children, plain_string_literal_value, unwrap_wrappers,
    ArgMatch,
};

/// How many variable hops to follow before giving up.
const MAX_HOPS: usize = 4;

/// Work allowed per file, in bytes of text copied. Names that refer to each
/// other multiply, so a small file could otherwise use unlimited time and memory.
const FILE_BUDGET: usize = 64 * 1024 * 1024;

/// What visiting one syntax node costs, on the same scale.
const NODE_COST: usize = 512;

/// One piece of a prompt expression, in source order.
#[derive(Debug, Clone)]
pub(crate) enum PromptPart<'a> {
    /// Text that is fixed in the source.
    Static(String),
    /// A value computed at runtime.
    Dynamic(DynamicPart<'a>),
}

/// A runtime value inside a prompt.
#[derive(Debug, Clone, Copy)]
pub(crate) struct DynamicPart<'a> {
    /// The expression that produces the value.
    pub(crate) expr: Node<'a>,
    /// The string or template literal the value is interpolated into, if any.
    pub(crate) literal: Option<Node<'a>>,
    /// The Python format spec following the expression (`:%Y-%m-%d`), if any.
    pub(crate) format_spec: Option<Node<'a>>,
}

impl<'a> From<Node<'a>> for DynamicPart<'a> {
    fn from(expr: Node<'a>) -> Self {
        Self {
            expr,
            literal: None,
            format_spec: None,
        }
    }
}

/// Whether `node` is certain to hold fixed text: a literal, or a name its file
/// binds once to literal text. Autofixers use this to decide what they may wrap.
#[must_use]
pub fn is_fixed_text(node: Node<'_>, source: &str, language: Language) -> bool {
    let mut root = node;
    while let Some(parent) = root.parent() {
        root = parent;
    }
    FileCtx::at_root(root, source, language)
        .static_text(node)
        .is_some()
}

/// Parsed file plus its source, passed around together.
pub(crate) struct FileCtx<'a> {
    pub(crate) root: Node<'a>,
    pub(crate) source: &'a str,
    pub(crate) language: Language,
    /// Every name the file binds, with its value when that value is certain.
    bindings: OnceCell<HashMap<&'a str, Option<Node<'a>>>>,
    /// What is left of [`FILE_BUDGET`].
    budget: Cell<usize>,
}

impl<'a> FileCtx<'a> {
    pub(crate) fn new(tree: &'a Tree, source: &'a str, language: Language) -> Self {
        Self::at_root(tree.root_node(), source, language)
    }

    fn at_root(root: Node<'a>, source: &'a str, language: Language) -> Self {
        Self {
            root,
            source,
            language,
            bindings: OnceCell::new(),
            budget: Cell::new(FILE_BUDGET),
        }
    }

    pub(crate) fn text(&self, node: Node<'_>) -> &'a str {
        self.source.get(node.byte_range()).unwrap_or("")
    }

    /// Follow `node` through names that are bound exactly once.
    pub(crate) fn resolve(&self, node: Node<'a>) -> Node<'a> {
        let mut node = self.unwrap(node);
        for _ in 0..MAX_HOPS {
            if node.kind() != "identifier" {
                break;
            }
            match self.single_binding(self.text(node)) {
                // Whoever asked may read the whole value, once for every use.
                Some(value) if self.spend(value.byte_range().len()) => node = self.unwrap(value),
                _ => break,
            }
        }
        node
    }

    /// Remove parentheses and type casts, charging the budget for each layer.
    fn unwrap(&self, mut node: Node<'a>) -> Node<'a> {
        while matches!(
            node.kind(),
            "as_expression"
                | "satisfies_expression"
                | "parenthesized_expression"
                | "non_null_expression"
        ) && self.spend(NODE_COST * (1 + node.named_child_count()))
        {
            match non_comment_named_children(node).first() {
                Some(inner) => node = *inner,
                None => break,
            }
        }
        node
    }

    /// The value bound to `name`, when this file binds that name exactly once
    /// and does so with a plain assignment. Parameters, imports, loop targets,
    /// reassignment and `+=` all make the value uncertain and yield `None`.
    fn single_binding(&self, name: &str) -> Option<Node<'a>> {
        self.bindings
            .get_or_init(|| self.collect_bindings())
            .get(name)
            .copied()
            .flatten()
    }

    fn collect_bindings(&self) -> HashMap<&'a str, Option<Node<'a>>> {
        let mut bindings = HashMap::new();
        // Parents travel with each node: `Node::parent` walks down from the root.
        let mut stack = vec![(self.root, None, None)];
        while let Some((node, parent, grandparent)) = stack.pop() {
            if matches!(
                node.kind(),
                "identifier" | "shorthand_property_identifier_pattern"
            ) {
                match binding_role(node, parent, grandparent) {
                    BindingRole::Use => {}
                    BindingRole::Opaque => {
                        bindings.insert(self.text(node), None);
                    }
                    BindingRole::Value(value) => {
                        bindings
                            .entry(self.text(node))
                            .and_modify(|known| *known = None)
                            .or_insert(Some(value));
                    }
                }
            }
            let mut cursor = node.walk();
            stack.extend(
                node.named_children(&mut cursor)
                    .map(|child| (child, Some(node), parent)),
            );
        }
        bindings
    }

    /// Split a prompt expression into fixed text and runtime values.
    pub(crate) fn prompt_parts(&self, node: Node<'a>) -> Vec<PromptPart<'a>> {
        let mut out = Vec::new();
        // A work list and not recursion: a long `a + b + c` chain nests deeply
        // enough to overflow the stack.
        let mut todo = vec![(node, MAX_HOPS)];
        while let Some((node, hops)) = todo.pop() {
            if !self.spend(NODE_COST) {
                // Too large to follow. Say the rest is unknown, not absent.
                out.push(PromptPart::Dynamic(node.into()));
                break;
            }
            self.expand(node, hops, &mut todo, &mut out);
        }
        out
    }

    /// The full text of a prompt expression, when all of it is fixed.
    pub(crate) fn static_text(&self, node: Node<'a>) -> Option<String> {
        let mut text = String::new();
        for part in self.prompt_parts(node) {
            match part {
                PromptPart::Static(s) => text.push_str(&s),
                PromptPart::Dynamic(_) => return None,
            }
        }
        Some(text)
    }

    /// The literal model name an argument holds, following single bindings.
    pub(crate) fn literal_string(&self, node: Node<'a>) -> Option<&'a str> {
        plain_string_literal_value(self.resolve(node), self.source, self.language)
    }

    /// Take `cost` from this file's budget, or return `false` when it is used up.
    fn spend(&self, cost: usize) -> bool {
        let left = self.budget.get().checked_sub(cost);
        self.budget.set(left.unwrap_or(0));
        left.is_some()
    }

    /// Handle one node: add its text or value to `out`, or queue the pieces it
    /// is made of. `todo` is a stack, so pieces are queued last to first.
    fn expand(
        &self,
        node: Node<'a>,
        hops: usize,
        todo: &mut Vec<(Node<'a>, usize)>,
        out: &mut Vec<PromptPart<'a>>,
    ) {
        let node = self.unwrap(node);
        // Text is copied or read, so it costs its length; a joined expression
        // only costs its pieces, which are charged one by one.
        let is_joined = matches!(
            node.kind(),
            "concatenated_string" | "binary_operator" | "binary_expression"
        );
        let text = if is_joined {
            0
        } else {
            node.byte_range().len()
        };
        if !self.spend(text + node.named_child_count() * NODE_COST) {
            out.push(PromptPart::Dynamic(node.into()));
            return;
        }
        if let Some(s) = plain_string_literal_value(node, self.source, self.language) {
            out.push(PromptPart::Static(s.to_string()));
            return;
        }
        if node.kind() == "template_string" || node.kind() == "string" {
            self.push_interpolated(node, out);
            return;
        }
        let mut queue =
            |pieces: Vec<Node<'a>>| todo.extend(pieces.into_iter().rev().map(|n| (n, hops)));
        match node.kind() {
            "identifier" if hops > 0 => {
                if let Some(value) = self.single_binding(self.text(node)) {
                    todo.push((value, hops - 1));
                    return;
                }
            }
            "concatenated_string" => {
                queue(non_comment_named_children(node));
                return;
            }
            "binary_operator" | "binary_expression" => {
                let op = node.child_by_field_name("operator").map(|o| self.text(o));
                if let (Some("+"), Some(l), Some(r)) = (
                    op,
                    node.child_by_field_name("left"),
                    node.child_by_field_name("right"),
                ) {
                    queue(vec![l, r]);
                    return;
                }
            }
            "call" | "call_expression" => {
                if let Some(pieces) = self.text_preserving_call(node) {
                    if self.spend(pieces.len() * NODE_COST) {
                        queue(pieces);
                        return;
                    }
                }
            }
            _ => {}
        }
        if is_joined {
            // Not joined after all, so whoever judges the value reads all of it.
            self.spend(node.byte_range().len());
        }
        out.push(PromptPart::Dynamic(node.into()));
    }

    /// Split an f-string or template literal at its interpolations.
    fn push_interpolated(&self, node: Node<'a>, out: &mut Vec<PromptPart<'a>>) {
        let mut start = node.start_byte();
        let mut end = node.end_byte();
        let mut holes = Vec::new();
        for child in non_comment_named_children(node) {
            match child.kind() {
                "string_start" => start = child.end_byte(),
                "string_end" => end = child.start_byte(),
                "interpolation" | "template_substitution" => holes.push(child),
                _ => {}
            }
        }
        if node.kind() == "template_string" {
            start += 1;
            end = end.saturating_sub(1).max(start);
        }
        let mut at = start;
        for hole in holes {
            if let Some(s) = self.source.get(at..hole.start_byte()) {
                if !s.is_empty() {
                    out.push(PromptPart::Static(s.to_string()));
                }
            }
            let inner = non_comment_named_children(hole);
            let expr = hole
                .child_by_field_name("expression")
                .or_else(|| inner.first().copied())
                .unwrap_or(hole);
            out.push(PromptPart::Dynamic(DynamicPart {
                expr,
                literal: Some(node),
                format_spec: inner.into_iter().find(|c| c.kind() == "format_specifier"),
            }));
            at = hole.end_byte();
        }
        if let Some(s) = self.source.get(at..end) {
            if !s.is_empty() {
                out.push(PromptPart::Static(s.to_string()));
            }
        }
    }

    /// Calls that leave the text of a prompt essentially unchanged:
    /// `x.strip()`, `x.trim()`, `textwrap.dedent(x)`, `[a, b].join("\n")`.
    fn text_preserving_call(&self, call: Node<'a>) -> Option<Vec<Node<'a>>> {
        let func = call.child_by_field_name("function")?;
        let args = call.child_by_field_name("arguments")?;
        let only_arg = || match non_comment_named_children(args).as_slice() {
            [arg] => Some(*arg),
            _ => None,
        };
        if matches!(
            self.text(func),
            "dedent" | "textwrap.dedent" | "inspect.cleandoc"
        ) {
            return only_arg().map(|arg| vec![arg]);
        }
        let object = func.child_by_field_name("object")?;
        let method = func
            .child_by_field_name("attribute")
            .or_else(|| func.child_by_field_name("property"))
            .map(|m| self.text(m))?;
        match method {
            "strip" | "lstrip" | "rstrip" | "trim" | "trimStart" | "trimEnd"
                if args.named_child_count() == 0 =>
            {
                Some(vec![object])
            }
            // JavaScript: `[a, b].join(sep)`.
            "join" if object.kind() == "array" => Some(non_comment_named_children(object)),
            // Python: `sep.join([a, b])`.
            "join" => only_arg()
                .filter(|arg| matches!(arg.kind(), "list" | "tuple"))
                .map(non_comment_named_children),
            _ => None,
        }
    }
}

enum BindingRole<'a> {
    Use,
    Opaque,
    Value(Node<'a>),
}

/// Decide whether an identifier node binds a name, and to what.
fn binding_role<'a>(
    node: Node<'a>,
    parent: Option<Node<'a>>,
    grandparent: Option<Node<'a>>,
) -> BindingRole<'a> {
    if node.kind() == "shorthand_property_identifier_pattern" {
        return BindingRole::Opaque;
    }
    let Some(parent) = parent else {
        return BindingRole::Use;
    };
    let is_field =
        |field: &str| parent.child_by_field_name(field).map(|n| n.id()) == Some(node.id());
    match parent.kind() {
        // Python `x = value`; a bare annotation `x: str` binds nothing.
        "assignment" if is_field("left") => match parent.child_by_field_name("right") {
            Some(v) => BindingRole::Value(v),
            None => BindingRole::Use,
        },
        "variable_declarator" if is_field("name") => match parent.child_by_field_name("value") {
            Some(v) => BindingRole::Value(v),
            None => BindingRole::Use,
        },
        "assignment_expression" if is_field("left") => match parent.child_by_field_name("right") {
            Some(v) => BindingRole::Value(v),
            None => BindingRole::Opaque,
        },
        "augmented_assignment" | "augmented_assignment_expression" if is_field("left") => {
            BindingRole::Opaque
        }
        "for_statement" | "for_in_clause" | "for_in_statement" if is_field("left") => {
            BindingRole::Opaque
        }
        "default_parameter"
        | "typed_default_parameter"
        | "named_expression"
        | "function_definition"
        | "function_declaration"
        | "class_definition"
        | "class_declaration"
            if is_field("name") =>
        {
            BindingRole::Opaque
        }
        "arrow_function" | "catch_clause" if is_field("parameter") => BindingRole::Opaque,
        "assignment_pattern" if is_field("left") => BindingRole::Opaque,
        "pair_pattern" if is_field("value") => BindingRole::Opaque,
        "parameters"
        | "lambda_parameters"
        | "typed_parameter"
        | "list_splat_pattern"
        | "dictionary_splat_pattern"
        | "pattern_list"
        | "tuple_pattern"
        | "list_pattern"
        | "as_pattern_target"
        | "formal_parameters"
        | "required_parameter"
        | "optional_parameter"
        | "rest_pattern"
        | "array_pattern"
        | "object_pattern"
        | "import_specifier"
        | "namespace_import"
        | "import_clause"
        | "aliased_import" => BindingRole::Opaque,
        // `from m import NAME` / `import NAME`: the name sits in a dotted_name.
        "dotted_name"
            if grandparent.is_some_and(|g| {
                matches!(
                    g.kind(),
                    "import_from_statement" | "import_statement" | "aliased_import"
                )
            }) =>
        {
            BindingRole::Opaque
        }
        _ => BindingRole::Use,
    }
}

/// `true` when the file points an SDK client somewhere other than the vendor's
/// own API (a proxy, Azure, a local server, Bedrock, Vertex). Model lifecycles
/// and supported parameters then belong to that service, so vendor facts do not
/// apply.
pub(crate) fn uses_non_vendor_endpoint(source: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(
            r#"(?i)["']?\b(?:base_?url|api_base|openai_api_base|anthropic_api_url)\b["']?\s*[=:]\s*(?:str\s*=\s*)?([^\n]{0,160})"#,
        )
        .expect("endpoint regex is valid")
    });
    if [
        "AzureOpenAI",
        "AzureChatOpenAI",
        "azure_endpoint",
        "api_type",
        "AnthropicBedrock",
        "AnthropicVertex",
        "AnthropicFoundry",
        "OPENAI_BASE_URL",
        "ANTHROPIC_BASE_URL",
    ]
    .iter()
    .any(|marker| source.contains(marker))
    {
        return true;
    }
    re.captures_iter(source).any(|c| {
        let target = c.get(1).map_or("", |m| m.as_str());
        !(target.contains("://api.openai.com") || target.contains("://api.anthropic.com"))
    })
}

/// Why a runtime value differs on every request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Volatility {
    /// Reads the clock at a resolution finer than a day.
    Clock,
    /// Generates a random identifier or number.
    Random,
}

impl Volatility {
    pub(crate) fn describe(self) -> &'static str {
        match self {
            Volatility::Clock => "the current time",
            Volatility::Random => "a random value",
        }
    }
}

/// Classify a runtime value, or return `None` when it is not certain to change
/// from one request to the next. Values that only change daily (a date without
/// a time) leave the cache usable all day, so they do not count.
pub(crate) fn volatility(ctx: &FileCtx<'_>, part: &DynamicPart<'_>) -> Option<Volatility> {
    let expr = part.expr;
    let text: String = ctx
        .text(expr)
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    let spec = part.format_spec.map(|n| ctx.text(n)).unwrap_or("");

    static RANDOM: OnceLock<Regex> = OnceLock::new();
    let random = RANDOM.get_or_init(|| {
        Regex::new(
            r"^(?:str\(|String\(|\()*(?:uuid\.uuid[14]\(|uuid[14]\(|uuidv[147]\(|crypto\.randomUUID\(|randomUUID\(|nanoid\(|Math\.random\(|random\.(?:random|randint|randrange|getrandbits|uniform)\(|secrets\.token_\w+\()",
        )
        .expect("random regex is valid")
    });
    if random.is_match(&text) {
        return Some(Volatility::Random);
    }

    static CLOCK: OnceLock<Regex> = OnceLock::new();
    let clock = CLOCK.get_or_init(|| {
        Regex::new(
            r"^(?:str\(|int\(|round\(|String\(|\()*(?:(?:datetime\.|dt\.)?datetime\.(?:now|utcnow|today)\(|dt\.(?:now|utcnow)\(|timezone\.now\(|time\.time(?:_ns)?\(\)|time\.(?:strftime|ctime|asctime)\(|Date\.now\(\)|newDate\(\)|dayjs\(\)|moment\(\))",
        )
        .expect("clock regex is valid")
    });
    if !clock.is_match(&text) {
        return None;
    }
    (reads_time_of_day(&text, spec)).then_some(Volatility::Clock)
}

/// Whether a clock expression keeps the time of day once formatted.
fn reads_time_of_day(text: &str, format_spec: &str) -> bool {
    static STRFTIME: OnceLock<Regex> = OnceLock::new();
    let strftime = STRFTIME
        .get_or_init(|| Regex::new(r#"\.strftime\(([^)]*)"#).expect("strftime regex is valid"));
    static FORMAT: OnceLock<Regex> = OnceLock::new();
    let js_format =
        FORMAT.get_or_init(|| Regex::new(r#"\.format\(([^)]*)"#).expect("format regex is valid"));
    static SUB_DAILY: OnceLock<Regex> = OnceLock::new();
    let sub_daily = SUB_DAILY
        .get_or_init(|| Regex::new(r"%[-#]?[HIMSfpXcTsRrk]").expect("directive regex is valid"));

    if !format_spec.is_empty() && format_spec != ":" {
        return sub_daily.is_match(format_spec);
    }
    if let Some(c) = strftime.captures(text) {
        // An unreadable format (a variable) is not certain, so it does not count.
        return sub_daily.is_match(c.get(1).map_or("", |m| m.as_str()));
    }
    if let Some(c) = js_format.captures(text) {
        let fmt = c.get(1).map_or("", |m| m.as_str());
        return fmt.is_empty()
            || (fmt.starts_with(['"', '\'', '`'])
                && ["H", "h", "mm", "ss", "LT", "LLL"]
                    .iter()
                    .any(|t| fmt.contains(t)));
    }
    let daily_only = [
        ".date()",
        ".year",
        ".month",
        ".day",
        ".weekday(",
        ".isoweekday(",
        ".isocalendar(",
        ".replace(",
        ".toDateString(",
        ".getFullYear(",
        ".getMonth(",
        ".getDate(",
        ".getDay(",
        ".getUTC",
        "[:10]",
        "slice(0,10)",
        "substring(0,10)",
        "substr(0,10)",
        "split('T')[0]",
        "split(\"T\")[0]",
        "split(`T`)[0]",
        ".split('T').at(0)",
        ".split(\"T\").at(0)",
    ];
    if daily_only.iter().any(|d| text.contains(d)) {
        return false;
    }
    let has_time_option = ["hour", "minute", "second", "timeStyle"]
        .iter()
        .any(|o| text.contains(o));
    if text.contains(".toLocaleDateString(") {
        return has_time_option;
    }
    if text.contains(".toLocaleString(") && text.contains('{') {
        return has_time_option;
    }
    true
}

/// `true` for SDK methods that send one request to a model.
pub(crate) fn is_request_callee(callee: &str) -> bool {
    [
        "messages.create",
        "messages.stream",
        "messages.parse",
        "completions.create",
        "completions.parse",
        "completions.stream",
        "responses.create",
        "responses.parse",
        "responses.stream",
    ]
    .iter()
    .any(|s| callee.ends_with(s))
}

/// Whether the value at `expr` is computed again for each run of `call`.
///
/// A value made once at module level, once before a loop, or once in a function
/// that sends several requests stays the same across those requests and caches
/// normally.
pub(crate) fn recomputed_per_call(ctx: &FileCtx<'_>, expr: Node<'_>, call: Node<'_>) -> bool {
    let contains = |outer: Node<'_>| {
        outer.start_byte() <= expr.start_byte() && expr.end_byte() <= outer.end_byte()
    };
    if contains(call) {
        return true;
    }
    // The checks below walk the tree. Without the budget to do that, the answer
    // is unknown, and unknown is not reported.
    if !ctx.spend(ctx.source.len()) {
        return false;
    }
    let Some(function) = ancestors(ctx.root, expr)
        .into_iter()
        .rev()
        .find(|n| is_function(*n))
    else {
        return false;
    };
    if sends_several_requests(ctx, function) {
        return false;
    }
    let made_before_loop = ancestors(ctx.root, call)
        .into_iter()
        .rev()
        .take_while(|n| !is_function(*n))
        .any(|n| {
            matches!(
                n.kind(),
                "while_statement" | "for_statement" | "for_in_statement" | "do_statement"
            ) && !contains(n)
        });
    !made_before_loop
}

/// The nodes around `node`, outermost first. `Node::parent` searches down from
/// the root each time, which is far too slow in a deeply nested file.
fn ancestors<'a>(root: Node<'a>, node: Node<'_>) -> Vec<Node<'a>> {
    let mut out = Vec::new();
    let mut cursor = root.walk();
    while cursor.node().id() != node.id() {
        out.push(cursor.node());
        if cursor
            .goto_first_child_for_byte(node.start_byte())
            .is_none()
        {
            break;
        }
    }
    out
}

fn sends_several_requests(ctx: &FileCtx<'_>, root: Node<'_>) -> bool {
    let mut count = 0;
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        if matches!(node.kind(), "call" | "call_expression")
            && node
                .child_by_field_name("function")
                .is_some_and(|f| is_request_callee(ctx.text(f)))
        {
            count += 1;
            if count > 1 {
                return true;
            }
        }
        let mut cursor = node.walk();
        stack.extend(node.named_children(&mut cursor));
    }
    false
}

fn is_function(node: Node<'_>) -> bool {
    matches!(
        node.kind(),
        "function_definition"
            | "lambda"
            | "function_declaration"
            | "function_expression"
            | "function"
            | "arrow_function"
            | "method_definition"
            | "generator_function_declaration"
    )
}

/// The value of a top-level call argument, treating `{ system }` shorthand as a
/// reference to the variable of the same name.
pub(crate) fn arg_node<'a>(ctx: &FileCtx<'a>, call: Node<'a>, names: &[&str]) -> Option<Node<'a>> {
    match find_top_level_arg(call, ctx.source, ctx.language, names)? {
        ArgMatch::Value(v) => Some(v),
        ArgMatch::JsShorthand => {
            let args = call.child_by_field_name("arguments")?;
            let object = unwrap_wrappers(*non_comment_named_children(args).first()?);
            let ident = non_comment_named_children(object).into_iter().find(|c| {
                c.kind() == "shorthand_property_identifier" && names.contains(&ctx.text(*c))
            })?;
            ctx.single_binding(ctx.text(ident))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tt_inspect_core::parse::parse_cached;

    /// The parts of the expression assigned to `P`, on a small stack like the
    /// ones worker threads use.
    fn kinds_of_p(source: String) -> Vec<bool> {
        std::thread::Builder::new()
            .stack_size(512 * 1024)
            .spawn(move || {
                let tree = parse_cached(&source, Language::Python).expect("parses");
                let ctx = FileCtx::new(&tree, &source, Language::Python);
                let value = ctx.single_binding("P").expect("P is bound once");
                ctx.prompt_parts(value)
                    .iter()
                    .map(|p| matches!(p, PromptPart::Static(_)))
                    .collect()
            })
            .expect("spawns")
            .join()
            .expect("does not overflow the stack")
    }

    #[test]
    fn long_concatenations_do_not_overflow_the_stack() {
        let short = kinds_of_p(format!("P = {}\n", ["\"a\""; 500].join(" + ")));
        assert_eq!(short, vec![true; 500]);
        let long = kinds_of_p(format!("P = {}\n", ["\"a\""; 10_000].join(" + ")));
        assert_eq!(long, vec![true; 10_000]);
    }

    #[test]
    fn names_that_multiply_stay_bounded() {
        let many = |name: &str| vec![name; 200].join(" + ");
        let source = format!(
            "D = \"x\"\nC = {}\nB = {}\nP = {}\n",
            many("D"),
            many("C"),
            many("B")
        );
        let parts = kinds_of_p(source);
        assert!(parts.len() <= FILE_BUDGET / NODE_COST);
        assert_eq!(parts.last(), Some(&false), "the unread rest is unknown");
    }

    #[test]
    fn repeated_interpolations_stay_bounded() {
        let source = format!(
            "A = f\"{}\"\nP = {}\n",
            "{x}".repeat(20_000),
            vec!["A"; 200].join(" + ")
        );
        assert!(kinds_of_p(source).len() <= FILE_BUDGET / NODE_COST);
    }

    #[test]
    fn repeated_reads_of_a_large_value_stay_bounded() {
        let copies = vec!["A"; 20_000].join(" + ");
        for value in [
            format!("g({})", vec!["x"; 20_000].join(",")),
            format!("g('{}')", "y".repeat(100_000)),
            format!("{}x{}", "(".repeat(300), ")".repeat(300)),
            format!("x - '{}'", "y".repeat(100_000)),
        ] {
            let parts = kinds_of_p(format!("A = {value}\nP = {copies}\n"));
            assert!(parts.len() < 20_000, "the budget should run out first");
        }
    }

    #[test]
    fn ancestors_run_from_the_root_to_the_parent() {
        let source = "def f():\n    while True:\n        g(1 + 2)\n";
        let tree = parse_cached(source, Language::Python).expect("parses");
        let two = tree
            .root_node()
            .descendant_for_byte_range(source.len() - 3, source.len() - 2)
            .expect("the literal 2");
        let mut expected = Vec::new();
        let mut parent = two.parent();
        while let Some(node) = parent {
            expected.insert(0, node.id());
            parent = node.parent();
        }
        let found: Vec<_> = ancestors(tree.root_node(), two)
            .iter()
            .map(Node::id)
            .collect();
        assert_eq!(found, expected);
    }

    #[test]
    fn following_a_name_to_a_large_value_stays_bounded() {
        let source = format!("T = \"{}\"\nf(T)\n", "x".repeat(1 << 20));
        let tree = parse_cached(&source, Language::Python).expect("parses");
        let ctx = FileCtx::new(&tree, &source, Language::Python);
        let name = tree
            .root_node()
            .descendant_for_byte_range(source.len() - 3, source.len() - 2)
            .expect("the argument T");
        let followed = (0..1_000)
            .filter(|_| ctx.resolve(name).kind() == "string")
            .count();
        assert!((1..70).contains(&followed), "{followed}");
    }

    #[test]
    fn an_exhausted_budget_reports_nothing_as_recomputed() {
        let source = "def f():\n    s = now()\n    g(s)\n";
        let tree = parse_cached(source, Language::Python).expect("parses");
        let ctx = FileCtx::new(&tree, source, Language::Python);
        let find = |text: &str| {
            let at = source.find(text).expect("in the source");
            tree.root_node()
                .descendant_for_byte_range(at, at + text.len())
                .expect("a node")
        };
        assert!(recomputed_per_call(&ctx, find("now()"), find("g(s)")));
        ctx.spend(FILE_BUDGET);
        assert!(!recomputed_per_call(&ctx, find("now()"), find("g(s)")));
    }

    #[test]
    fn copies_of_a_large_text_stay_bounded() {
        let copies = vec!["T"; 1_000].join(" + ");
        let parts = kinds_of_p(format!("T = \"{}\"\nP = {copies}\n", "x".repeat(1 << 20)));
        assert!(parts.len() < 70, "{}", parts.len());
    }
}
