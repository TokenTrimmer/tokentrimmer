//! Deterministic, AST-verified autofix engine for `tt-inspect --fix` and
//! `tt-inspect --fix-dry-run`.
//!
//! Supported deterministic autofixers (Python, TypeScript, JavaScript):
//! 1. `cache-openai-prompt-cache-key-missing`: inserts a stable kebab-case
//!    `prompt_cache_key` derived from the file path into OpenAI
//!    `chat.completions.create(...)` / `responses.create(...)` calls.
//! 2. `cache-non-deterministic-tools`: wraps unambiguous unordered `tools`
//!    expressions (`list(X.values())`, `X.values()`, `list(set(X))`,
//!    `[*set(X)]`, `Object.values(X)`, `[...new Set(X)]`,
//!    `Array.from(new Set(X))`, `X.filter(...)`) with deterministic sorting.
//! 3. `cache-anthropic-breakpoint-overflow`: trims excess middle
//!    `cache_control` breakpoints on Anthropic calls with >4 breakpoints,
//!    preserving the first 2 (static tools/system prefix) and last 2 (latest
//!    conversation turns).
//! 4. `output-n-greater-than-one`: replaces literal integer `n > 1` /
//!    `candidate_count > 1` / `candidateCount > 1` arguments inside LLM calls
//!    with `1`.
//! 5. `cache-anthropic-ttl-order-invalid`: promotes earlier `cache_control`
//!    breakpoints with `"5m"` or omitted `ttl` before a later `"1h"` block to
//!    `"1h"`, preserving quote style and key syntax.
//! 6. `cache-anthropic-tools-not-cached`: inserts `cache_control` ephemeral
//!    breakpoint into the last inline object/dict literal of an inline `tools`
//!    array literal in Anthropic calls.
//! 7. `cache-anthropic-prompt-cache-missing`: wraps plain non-interpolated
//!    string literal `system` arguments in Anthropic calls into a cached text
//!    content block array.
//! 8. `openai-responses-store-default-true`: replaces explicit `store=True` /
//!    `store: true` with `False` / `false`, or inserts `store=False` /
//!    `store: false` when omitted on `responses.create(...)` calls without
//!    `previous_response_id`.
//! 9. `model-reasoning-effort-default-high`: replaces explicit `"high"`
//!    `reasoning_effort` / `reasoning.effort` with `"medium"` (preserving quote
//!    style), or inserts `reasoning_effort="medium"` /
//!    `reasoning={"effort": "medium"}` when omitted on `o1`/`o3`/`o4-mini`.
//! 10. `model-deprecated`: replaces deprecated OpenAI, Anthropic, and Google
//!     model string literals inside LLM calls with their same-tier modern
//!     replacement from `pricing.toml`, preserving exact quote style.
//! 11. `lib-anthropic-sdk-no-cache-control`: adds an ephemeral `cache_control`
//!     breakpoint on an unambiguous inline static `system` string literal or
//!     inline `tools` array literal in Anthropic `messages.create` calls.
//! 12. `prompt-volatile-in-system-prompt`: for unambiguous Anthropic
//!     `messages.create` / `messages.stream` calls where `system` is a multiline
//!     string / f-string / template literal with a volatile token strictly on a
//!     single leading or trailing line, splits into a 2-block `system` array
//!     (`[{static, cache_control: ephemeral}, {volatile}]`).
//! 13. `openai-stream-missing-include-usage`: inserts
//!     `stream_options={"include_usage": True}` (Python) or
//!     `stream_options: { include_usage: true }` (TS/JS) on streaming OpenAI
//!     `chat.completions.create` calls (or adds/flips `include_usage` inside an
//!     inline `stream_options` dict/object).
//! 14. `model-thinking-budget-excessive`: clamps excessive inline integer
//!     literal `budget_tokens` / `thinking_budget` / `thinkingBudget` (`>= 16000`)
//!     down to `8192` while preserving surrounding formatting.
//! 15. `cache-openai-prompt-cache-retention-eligible`: inserts
//!     `prompt_cache_retention="24h"` (Python) or
//!     `prompt_cache_retention: "24h"` (TS/JS) into eligible OpenAI calls with
//!     large static system/instructions prompts (`>= 4,096` tokens).
//! 16. `openai-reasoning-deprecated-max-tokens`: AST key/kwarg rename
//!     `max_tokens` → `max_completion_tokens` on OpenAI reasoning and GPT-5/6
//!     `chat.completions.create` calls.
//! 17. `vercel-ai-unbounded-tool-steps`: clamps excessive literal
//!     `maxSteps > 25` → `10`, or inserts `maxSteps: 10` on unambiguous Vercel
//!     AI SDK `generateText`/`streamText` options object literals.
//! 18. `vercel-ai-anthropic-cache-missing`: inserts
//!     `providerOptions: { anthropic: { cacheControl: { type: "ephemeral" } } }`
//!     (or merges `cacheControl` into an inline `providerOptions` object) on
//!     unambiguous Vercel AI SDK Anthropic calls.
//! 19. `langgraph-recursion-limit-unbounded`: clamps excessive literal
//!     `recursion_limit` / `recursionLimit` (`> 50`) → `25` on LangGraph calls,
//!     and inserts `max_iterations=15` (Python) / `maxIterations: 15` (TS/JS)
//!     on `AgentExecutor(...)` calls.
//! 20. `gemini-cached-content-excessive-ttl`: clamps literal string `ttl`
//!     (`"86400s"` → `"3600s"`) / `timedelta` (`hours=1`) or inserts
//!     `ttl="3600s"` (Python) / `ttl: "3600s"` (TS/JS) inside Gemini
//!     `caches.create` / `CachedContent.create` calls.
//! 21. `openai-responses-unbounded-tool-calls`: clamps literal
//!     `max_tool_calls > 25` (or nullish) → `10`, or inserts
//!     `max_tool_calls=10` (Python) / `max_tool_calls: 10` (TS/JS) on OpenAI
//!     `responses.create(...)` calls passing non-empty `tools`.
//! 22. `openai-web-search-high-context-size`: replaces literal
//!     `search_context_size` `"high"` → `"medium"` (preserving quote style)
//!     inside `web_search` / `web_search_preview*` tool objects and
//!     `web_search_options`.
//! 23. `anthropic-effort-max-or-high`: replaces literal `output_config.effort`
//!     `"high"` / `"max"` → `"medium"` (preserving quote style) on Anthropic
//!     `messages.create` / `messages.stream` / `beta.messages.create` calls.
//! 24. `cache-openai-volatile-prompt-cache-key`: rewrites unambiguous
//!     `prompt_cache_key` f-strings, template literals, and `+` concatenations
//!     into a stable static key when every dynamic sub-expression is volatile
//!     (strictly skipping any key interpolating tenant/org/user/workspace IDs).
//! 25. `prompt-dynamic-prefix-breaks-cache`: moves a leading volatile
//!     interpolation in a Python f-string or JS/TS template literal to the end
//!     of the prompt (deferring cleanly to `prompt-volatile-in-system-prompt`
//!     whenever it emits a 2-block Anthropic split on the same span).
//!
//! Opt-in autofixer (only active when `--default-max-tokens <N>` is passed):
//! - `output-no-max-tokens`: inserts `max_tokens` (Anthropic),
//!   `max_output_tokens` (OpenAI Responses), or `max_completion_tokens`
//!   (OpenAI Chat Completions) with the requested ceiling.
//!
//! Safety invariants:
//! - Only patches unambiguous AST shapes; complex or uncertain expressions are
//!   left untouched and reported in [`FixReport::skipped_manual`].
//! - Edits are validated for strict non-overlap and applied in reverse byte
//!   order.
//! - Every patched file is re-parsed with tree-sitter (`parse_cached`) before
//!   being accepted; if syntax errors increase relative to the original AST,
//!   the entire file patch is rolled back cleanly.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use regex::Regex;
use tt_inspect_core::ast::is_llm_create_callee;
use tt_inspect_core::output::{
    SarifArtifactChange, SarifReplacement, SarifResultFix, AUTOFIXABLE_RULE_IDS,
};
use tt_inspect_core::parse::parse_cached;
use tt_inspect_core::tree_sitter::{Node, Tree};
use tt_inspect_core::{Engine, Finding, Language};
use tt_inspect_rules_tier1::catalog::RuleFilter;
use tt_inspect_rules_tier1::rules::openai_reasoning_deprecated_max_tokens::is_reasoning_or_gpt56_model;
use tt_inspect_rules_tier1::rules::prompt_dynamic_prefix_breaks_cache::HINT_MOVE_TO_END;
use tt_inspect_rules_tier1::{
    is_fixed_text, is_model_positional_callee, is_model_selecting_callee, model_retirement,
};

/// Rule IDs with default deterministic autofix support (25 rules).
pub const SUPPORTED_AUTOFIX_RULES: &[&str] = AUTOFIXABLE_RULE_IDS;

const RULE_OPENAI_CACHE_KEY: &str = "cache-openai-prompt-cache-key-missing";
const RULE_NON_DETERMINISTIC_TOOLS: &str = "cache-non-deterministic-tools";
const RULE_ANTHROPIC_BREAKPOINT_OVERFLOW: &str = "cache-anthropic-breakpoint-overflow";
const RULE_OUTPUT_N_GT_ONE: &str = "output-n-greater-than-one";
const RULE_ANTHROPIC_TTL_ORDER: &str = "cache-anthropic-ttl-order-invalid";
const RULE_ANTHROPIC_TOOLS_NOT_CACHED: &str = "cache-anthropic-tools-not-cached";
const RULE_ANTHROPIC_PROMPT_CACHE_MISSING: &str = "cache-anthropic-prompt-cache-missing";
const RULE_OPENAI_RESPONSES_STORE_DEFAULT: &str = "openai-responses-store-default-true";
const RULE_MODEL_REASONING_EFFORT_HIGH: &str = "model-reasoning-effort-default-high";
const RULE_MODEL_DEPRECATED: &str = "model-deprecated";
const RULE_LIB_ANTHROPIC_SDK_NO_CACHE_CONTROL: &str = "lib-anthropic-sdk-no-cache-control";
const RULE_PROMPT_VOLATILE_IN_SYSTEM_PROMPT: &str = "prompt-volatile-in-system-prompt";
const RULE_OPENAI_STREAM_MISSING_INCLUDE_USAGE: &str = "openai-stream-missing-include-usage";
const RULE_MODEL_THINKING_BUDGET_EXCESSIVE: &str = "model-thinking-budget-excessive";
const RULE_OPENAI_PROMPT_CACHE_RETENTION_ELIGIBLE: &str =
    "cache-openai-prompt-cache-retention-eligible";
const RULE_OPENAI_REASONING_DEPRECATED_MAX_TOKENS: &str = "openai-reasoning-deprecated-max-tokens";
const RULE_VERCEL_AI_UNBOUNDED_TOOL_STEPS: &str = "vercel-ai-unbounded-tool-steps";
const RULE_VERCEL_AI_ANTHROPIC_CACHE_MISSING: &str = "vercel-ai-anthropic-cache-missing";
const RULE_LANGGRAPH_RECURSION_LIMIT_UNBOUNDED: &str = "langgraph-recursion-limit-unbounded";
const RULE_GEMINI_CACHED_CONTENT_EXCESSIVE_TTL: &str = "gemini-cached-content-excessive-ttl";
const RULE_OPENAI_RESPONSES_UNBOUNDED_TOOL_CALLS: &str = "openai-responses-unbounded-tool-calls";
const RULE_OPENAI_WEB_SEARCH_HIGH_CONTEXT_SIZE: &str = "openai-web-search-high-context-size";
const RULE_ANTHROPIC_EFFORT_MAX_OR_HIGH: &str = "anthropic-effort-max-or-high";
const RULE_OPENAI_VOLATILE_PROMPT_CACHE_KEY: &str = "cache-openai-volatile-prompt-cache-key";
const RULE_PROMPT_DYNAMIC_PREFIX_BREAKS_CACHE: &str = "prompt-dynamic-prefix-breaks-cache";
const RULE_OUTPUT_NO_MAX_TOKENS: &str = "output-no-max-tokens";

const EXCESSIVE_THINKING_BUDGET_THRESHOLD: u64 = 16_000;
const CLAMPED_THINKING_BUDGET_LITERAL: &str = "8192";
const MAX_SAFE_VERCEL_TOOL_STEPS: u64 = 25;
const CLAMPED_VERCEL_TOOL_STEPS_LITERAL: &str = "10";
const MAX_SAFE_OPENAI_TOOL_CALLS: u64 = 25;
const CLAMPED_OPENAI_TOOL_CALLS_LITERAL: &str = "10";
const MAX_SAFE_LANGGRAPH_RECURSION_LIMIT: u64 = 50;
const CLAMPED_LANGGRAPH_RECURSION_LIMIT_LITERAL: &str = "25";
const DEFAULT_AGENT_EXECUTOR_MAX_ITERATIONS: &str = "15";
const MAX_SAFE_GEMINI_CACHE_TTL_SECS: f64 = 3_600.0;
const CLAMPED_GEMINI_CACHE_TTL_STR: &str = "3600s";

const MAX_ANTHROPIC_BREAKPOINTS: usize = 4;
const DIFF_CONTEXT_LINES: usize = 3;

const JS_SORT_SUFFIX: &str =
    r#".toSorted((a, b) => String(a?.name ?? "").localeCompare(String(b?.name ?? "")))"#;

/// Controls whether autofixes are written to disk or only previewed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FixMode {
    /// Apply validated patches to disk in place and re-scan.
    Apply,
    /// Compute patches and unified diffs in memory without modifying disk.
    DryRun,
}

/// Optional configuration controlling opt-in autofixers.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FixOptions {
    /// When `Some(n)` (`n > 0`), also autofix `output-no-max-tokens` using `n`
    /// (`max_tokens` for Anthropic `messages.create`, `max_output_tokens` for
    /// OpenAI `responses.create`, `max_completion_tokens` for OpenAI
    /// `chat.completions.create`).
    pub default_max_tokens: Option<u32>,
}

/// A single atomic UTF-8 byte-range replacement in a source file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextEdit {
    /// Inclusive start byte offset in the original source.
    pub start: usize,
    /// Exclusive end byte offset in the original source.
    pub end: usize,
    /// Replacement UTF-8 text.
    pub replacement: String,
    /// Rule ID that emitted this edit.
    pub rule_id: String,
    /// Short human-readable summary of the change.
    pub description: String,
}

/// A finding that was intentionally left untouched for manual review.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkippedFinding {
    pub file: String,
    pub line: u32,
    pub rule_id: String,
    pub reason: String,
}

/// Result of autofixing a single source file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileFixResult {
    pub path: PathBuf,
    pub original: String,
    pub fixed: String,
    pub applied_edits: Vec<TextEdit>,
    /// Unified-style line diff preview with file header, line numbers, and rule IDs.
    pub diff: String,
    /// `true` iff the fixed content was written to disk (`FixMode::Apply`).
    pub written: bool,
}

/// Outcome of applying autofixes to a single in-memory source string.
#[derive(Debug, Clone)]
pub struct SourceFixOutcome {
    pub fixed: String,
    pub applied_edits: Vec<TextEdit>,
    pub skipped_manual: Vec<SkippedFinding>,
    pub diff: String,
    pub rolled_back_on_syntax_error: bool,
}

/// Aggregate result of running autofix across a file or directory.
#[derive(Debug, Clone)]
pub struct FixReport {
    pub mode: FixMode,
    pub initial_findings: Vec<Finding>,
    pub file_fixes: Vec<FileFixResult>,
    pub skipped_manual: Vec<SkippedFinding>,
    pub remaining_findings: Vec<Finding>,
}

impl FixReport {
    /// Total number of individual edits applied (or planned in dry-run).
    #[must_use]
    pub fn total_edits(&self) -> usize {
        self.file_fixes.iter().map(|f| f.applied_edits.len()).sum()
    }

    /// Number of files modified (or that would be modified in dry-run).
    #[must_use]
    pub fn files_changed(&self) -> usize {
        self.file_fixes.len()
    }
}

/// Output of [`apply_edits_with_ast_guard`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AstGuardedApply {
    pub fixed: String,
    pub applied: Vec<TextEdit>,
    pub skipped_conflicts: Vec<TextEdit>,
}

/// Failure modes for [`apply_edits_with_ast_guard`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AstGuardError {
    /// Original source could not be parsed by tree-sitter.
    OriginalParseFailed(String),
    /// Patched source could not be parsed by tree-sitter.
    PatchedParseFailed(String),
    /// Patched source introduced new tree-sitter syntax errors.
    SyntaxErrorsIncreased {
        original_errors: usize,
        patched_errors: usize,
    },
}

/// Build an [`Engine`] loaded with the default Tier-1 rules.
#[must_use]
pub fn default_engine() -> Engine {
    let mut engine = Engine::new();
    for rule in tt_inspect_rules_tier1::default_rules() {
        engine.add_rule(rule);
    }
    engine
}

/// Build an [`Engine`] loaded only with the Tier-1 rules matching `filter`.
#[must_use]
pub fn engine_with_filter(filter: &RuleFilter) -> Engine {
    if filter.is_empty() {
        return default_engine();
    }
    let mut engine = Engine::new();
    for rule in filter.filter_rules(tt_inspect_rules_tier1::all_rules()) {
        engine.add_rule(rule);
    }
    engine
}

fn scan_paths_dedup(engine: &Engine, paths: &[PathBuf]) -> Vec<Finding> {
    let mut findings = Vec::new();
    let mut seen: HashSet<(String, u32, String)> = HashSet::new();
    for path in paths {
        for f in engine.scan(path) {
            if seen.insert((f.file.clone(), f.line, f.rule_id.clone())) {
                findings.push(f);
            }
        }
    }
    findings.sort_by(|a, b| {
        a.file
            .cmp(&b.file)
            .then_with(|| a.line.cmp(&b.line))
            .then_with(|| a.rule_id.cmp(&b.rule_id))
    });
    findings
}

/// Scan `path` with Tier-1 rules, compute deterministic AST-verified patches,
/// write them if `mode == FixMode::Apply`, and re-scan to report remaining
/// findings.
pub fn fix_path(path: &Path, mode: FixMode) -> anyhow::Result<FixReport> {
    fix_path_with_options(path, mode, FixOptions::default())
}

/// Like [`fix_path`], with explicit [`FixOptions`] (e.g. opt-in
/// `--default-max-tokens`).
pub fn fix_path_with_options(
    path: &Path,
    mode: FixMode,
    opts: FixOptions,
) -> anyhow::Result<FixReport> {
    fix_paths_with_options(&[path.to_path_buf()], mode, opts)
}

/// Scan one or more file/directory `paths`, compute deterministic AST-verified
/// patches across all matched files, write them if `mode == FixMode::Apply`,
/// and re-scan to report remaining findings.
pub fn fix_paths_with_options(
    paths: &[PathBuf],
    mode: FixMode,
    opts: FixOptions,
) -> anyhow::Result<FixReport> {
    fix_paths_with_filter(paths, mode, opts, None)
}

/// Like [`fix_paths_with_options`], restricting initial scan, autofix edit
/// planning, and post-fix re-scan to rules matching `filter`.
pub fn fix_paths_with_filter(
    paths: &[PathBuf],
    mode: FixMode,
    opts: FixOptions,
    filter: Option<&RuleFilter>,
) -> anyhow::Result<FixReport> {
    fix_paths_with_filter_and_ignore(paths, mode, opts, filter, None)
}

/// Like [`fix_paths_with_filter`], also excluding any file matching `ignore`
/// from initial scanning, autofix patching, and post-fix re-scanning.
pub fn fix_paths_with_filter_and_ignore(
    paths: &[PathBuf],
    mode: FixMode,
    opts: FixOptions,
    filter: Option<&RuleFilter>,
    ignore: Option<&crate::config::PathIgnore>,
) -> anyhow::Result<FixReport> {
    let engine = filter
        .filter(|f| !f.is_empty())
        .map(engine_with_filter)
        .unwrap_or_else(default_engine);
    let raw_initial = scan_paths_dedup(&engine, paths);
    let initial_findings = match ignore {
        Some(ign) => ign.filter_findings(raw_initial),
        None => raw_initial,
    };

    let mut by_file: BTreeMap<String, Vec<Finding>> = BTreeMap::new();
    for finding in &initial_findings {
        by_file
            .entry(finding.file.clone())
            .or_default()
            .push(finding.clone());
    }

    let mut file_fixes = Vec::new();
    let mut skipped_manual = Vec::new();
    let mut in_memory_fixed: HashMap<String, (Language, String)> = HashMap::new();

    for (file_str, file_findings) in &by_file {
        let file_path = PathBuf::from(file_str);
        let lang = file_path
            .extension()
            .and_then(|e| e.to_str())
            .and_then(Language::from_extension);

        let Some(language) = lang.filter(|l| {
            matches!(
                l,
                Language::Python | Language::Typescript | Language::Javascript
            )
        }) else {
            for f in file_findings {
                skipped_manual.push(SkippedFinding {
                    file: f.file.clone(),
                    line: f.line,
                    rule_id: f.rule_id.clone(),
                    reason: "unsupported language for AST autofix".to_string(),
                });
            }
            continue;
        };

        let original = match std::fs::read_to_string(&file_path) {
            Ok(s) => s,
            Err(e) => {
                for f in file_findings {
                    skipped_manual.push(SkippedFinding {
                        file: f.file.clone(),
                        line: f.line,
                        rule_id: f.rule_id.clone(),
                        reason: format!("failed to read file: {e}"),
                    });
                }
                continue;
            }
        };

        let outcome =
            fix_source_with_filter(&original, language, file_str, file_findings, opts, filter);
        skipped_manual.extend(outcome.skipped_manual);

        if !outcome.applied_edits.is_empty() && outcome.fixed != original {
            let written = if mode == FixMode::Apply {
                std::fs::write(&file_path, &outcome.fixed).map_err(|e| {
                    anyhow::anyhow!("failed to write fixed file {}: {e}", file_path.display())
                })?;
                true
            } else {
                false
            };

            in_memory_fixed.insert(file_str.clone(), (language, outcome.fixed.clone()));
            file_fixes.push(FileFixResult {
                path: file_path,
                original,
                fixed: outcome.fixed,
                applied_edits: outcome.applied_edits,
                diff: outcome.diff,
                written,
            });
        }
    }

    let raw_remaining = match mode {
        FixMode::Apply => scan_paths_dedup(&engine, paths),
        FixMode::DryRun => rescan_in_memory(&initial_findings, &in_memory_fixed, filter),
    };
    let remaining_findings = match ignore {
        Some(ign) => ign.filter_findings(raw_remaining),
        None => raw_remaining,
    };

    Ok(FixReport {
        mode,
        initial_findings,
        file_fixes,
        skipped_manual,
        remaining_findings,
    })
}

/// Re-evaluate rules in memory for dry-run modified files while keeping
/// unmodified files' initial findings intact.
fn rescan_in_memory(
    initial_findings: &[Finding],
    modified: &HashMap<String, (Language, String)>,
    filter: Option<&RuleFilter>,
) -> Vec<Finding> {
    let engine = filter
        .filter(|f| !f.is_empty())
        .map(engine_with_filter)
        .unwrap_or_else(default_engine);
    let mut remaining: Vec<Finding> = initial_findings
        .iter()
        .filter(|f| !modified.contains_key(&f.file))
        .filter(|f| filter.is_none_or(|rf| rf.matches(&f.rule_id)))
        .cloned()
        .collect();
    let mut seen: HashSet<(String, u32, String)> = remaining
        .iter()
        .map(|f| (f.file.clone(), f.line, f.rule_id.clone()))
        .collect();

    for (file_str, (lang, fixed_src)) in modified {
        for finding in engine.scan_source(fixed_src, *lang, file_str) {
            if seen.insert((finding.file.clone(), finding.line, finding.rule_id.clone())) {
                remaining.push(finding);
            }
        }
    }

    remaining.sort_by(|a, b| {
        a.file
            .cmp(&b.file)
            .then_with(|| a.line.cmp(&b.line))
            .then_with(|| a.rule_id.cmp(&b.rule_id))
    });
    remaining
}

fn rule_fix_priority(rule_id: &str) -> u8 {
    match rule_id {
        RULE_PROMPT_VOLATILE_IN_SYSTEM_PROMPT => 0,
        RULE_OPENAI_STREAM_MISSING_INCLUDE_USAGE
        | RULE_OPENAI_PROMPT_CACHE_RETENTION_ELIGIBLE
        | RULE_VERCEL_AI_ANTHROPIC_CACHE_MISSING
        | RULE_OPENAI_RESPONSES_UNBOUNDED_TOOL_CALLS => 2,
        RULE_OUTPUT_NO_MAX_TOKENS => 3,
        RULE_LIB_ANTHROPIC_SDK_NO_CACHE_CONTROL => 4,
        _ => 1,
    }
}

fn edits_already_cover_span(edits: &[TextEdit], start: usize, end: usize) -> bool {
    edits.iter().any(|e| {
        if e.start == e.end {
            e.start >= start && e.start <= end
        } else {
            e.start < end && start < e.end
        }
    })
}

fn edits_already_insert_at(edits: &[TextEdit], pos: usize) -> bool {
    edits.iter().any(|e| {
        (e.start == e.end && e.start == pos) || (e.start < e.end && pos >= e.start && pos < e.end)
    })
}

fn edits_already_add_cache_control(edits: &[TextEdit]) -> bool {
    edits
        .iter()
        .any(|e| e.replacement.contains("cache_control"))
}

/// Compute and AST-verify deterministic autofixes for a single source string
/// given the findings emitted for it (using default [`FixOptions`]).
#[must_use]
pub fn fix_source(
    source: &str,
    language: Language,
    path: &str,
    findings: &[Finding],
) -> SourceFixOutcome {
    fix_source_with_options(source, language, path, findings, FixOptions::default())
}

/// Like [`fix_source_with_options`], filtering `findings` through `filter` so
/// excluded rules never emit edits or skipped-manual entries.
#[must_use]
pub fn fix_source_with_filter(
    source: &str,
    language: Language,
    path: &str,
    findings: &[Finding],
    opts: FixOptions,
    filter: Option<&RuleFilter>,
) -> SourceFixOutcome {
    if let Some(rf) = filter.filter(|f| !f.is_empty()) {
        let filtered: Vec<Finding> = findings
            .iter()
            .filter(|f| rf.matches(&f.rule_id))
            .cloned()
            .collect();
        return fix_source_with_options(source, language, path, &filtered, opts);
    }
    fix_source_with_options(source, language, path, findings, opts)
}

/// Compute and AST-verify deterministic autofixes for a single source string
/// with explicit [`FixOptions`].
#[must_use]
pub fn fix_source_with_options(
    source: &str,
    language: Language,
    path: &str,
    findings: &[Finding],
    opts: FixOptions,
) -> SourceFixOutcome {
    if !matches!(
        language,
        Language::Python | Language::Typescript | Language::Javascript
    ) {
        let skipped = findings
            .iter()
            .map(|f| SkippedFinding {
                file: f.file.clone(),
                line: f.line,
                rule_id: f.rule_id.clone(),
                reason: "unsupported language for AST autofix".to_string(),
            })
            .collect();
        return SourceFixOutcome {
            fixed: source.to_string(),
            applied_edits: Vec::new(),
            skipped_manual: skipped,
            diff: String::new(),
            rolled_back_on_syntax_error: false,
        };
    }

    let Ok(tree) = parse_cached(source, language) else {
        let skipped = findings
            .iter()
            .map(|f| SkippedFinding {
                file: f.file.clone(),
                line: f.line,
                rule_id: f.rule_id.clone(),
                reason: "failed to parse source with tree-sitter".to_string(),
            })
            .collect();
        return SourceFixOutcome {
            fixed: source.to_string(),
            applied_edits: Vec::new(),
            skipped_manual: skipped,
            diff: String::new(),
            rolled_back_on_syntax_error: false,
        };
    };

    let call_nodes = collect_call_nodes(&tree, source);
    let mut candidate_edits: Vec<TextEdit> = Vec::new();
    let mut skipped_manual: Vec<SkippedFinding> = Vec::new();
    let mut handled_calls: HashSet<(&str, usize, usize)> = HashSet::new();
    let mut openai_key_ordinal = 0usize;

    let mut ordered_findings: Vec<&Finding> = findings.iter().collect();
    ordered_findings.sort_by(|a, b| {
        rule_fix_priority(&a.rule_id)
            .cmp(&rule_fix_priority(&b.rule_id))
            .then_with(|| a.line.cmp(&b.line))
            .then_with(|| a.rule_id.cmp(&b.rule_id))
    });

    for finding in ordered_findings {
        match finding.rule_id.as_str() {
            RULE_OPENAI_CACHE_KEY => {
                match plan_openai_prompt_cache_key_fix(
                    source,
                    language,
                    Path::new(path),
                    finding,
                    &call_nodes,
                    &mut handled_calls,
                    &mut openai_key_ordinal,
                ) {
                    Ok(edit) => candidate_edits.push(edit),
                    Err(reason) => skipped_manual.push(SkippedFinding {
                        file: finding.file.clone(),
                        line: finding.line,
                        rule_id: finding.rule_id.clone(),
                        reason,
                    }),
                }
            }
            RULE_NON_DETERMINISTIC_TOOLS => {
                match plan_non_deterministic_tools_fix(
                    source,
                    language,
                    finding,
                    &call_nodes,
                    &mut handled_calls,
                ) {
                    Ok(edit) => candidate_edits.push(edit),
                    Err(reason) => skipped_manual.push(SkippedFinding {
                        file: finding.file.clone(),
                        line: finding.line,
                        rule_id: finding.rule_id.clone(),
                        reason,
                    }),
                }
            }
            RULE_ANTHROPIC_BREAKPOINT_OVERFLOW => {
                match plan_anthropic_breakpoint_overflow_fix(
                    source,
                    language,
                    finding,
                    &call_nodes,
                    &mut handled_calls,
                ) {
                    Ok(edits) => candidate_edits.extend(edits),
                    Err(reason) => skipped_manual.push(SkippedFinding {
                        file: finding.file.clone(),
                        line: finding.line,
                        rule_id: finding.rule_id.clone(),
                        reason,
                    }),
                }
            }
            RULE_OUTPUT_N_GT_ONE => {
                match plan_output_n_gt_one_fix(
                    source,
                    language,
                    finding,
                    &call_nodes,
                    &mut handled_calls,
                ) {
                    Ok(edits) => candidate_edits.extend(edits),
                    Err(reason) => skipped_manual.push(SkippedFinding {
                        file: finding.file.clone(),
                        line: finding.line,
                        rule_id: finding.rule_id.clone(),
                        reason,
                    }),
                }
            }
            RULE_ANTHROPIC_TTL_ORDER => {
                match plan_anthropic_ttl_order_fix(
                    source,
                    language,
                    finding,
                    &call_nodes,
                    &mut handled_calls,
                ) {
                    Ok(edits) => candidate_edits.extend(edits),
                    Err(reason) => skipped_manual.push(SkippedFinding {
                        file: finding.file.clone(),
                        line: finding.line,
                        rule_id: finding.rule_id.clone(),
                        reason,
                    }),
                }
            }
            RULE_ANTHROPIC_TOOLS_NOT_CACHED => {
                match plan_anthropic_tools_not_cached_fix(
                    source,
                    language,
                    finding,
                    &call_nodes,
                    &mut handled_calls,
                ) {
                    Ok(edit) => candidate_edits.push(edit),
                    Err(reason) => skipped_manual.push(SkippedFinding {
                        file: finding.file.clone(),
                        line: finding.line,
                        rule_id: finding.rule_id.clone(),
                        reason,
                    }),
                }
            }
            RULE_ANTHROPIC_PROMPT_CACHE_MISSING => {
                match plan_anthropic_prompt_cache_missing_fix(
                    source,
                    language,
                    finding,
                    &call_nodes,
                    &mut handled_calls,
                    &candidate_edits,
                ) {
                    Ok(Some(edit)) => candidate_edits.push(edit),
                    Ok(None) => {}
                    Err(reason) => skipped_manual.push(SkippedFinding {
                        file: finding.file.clone(),
                        line: finding.line,
                        rule_id: finding.rule_id.clone(),
                        reason,
                    }),
                }
            }
            RULE_OPENAI_RESPONSES_STORE_DEFAULT => {
                match plan_openai_responses_store_fix(
                    source,
                    language,
                    finding,
                    &call_nodes,
                    &mut handled_calls,
                ) {
                    Ok(edit) => candidate_edits.push(edit),
                    Err(reason) => skipped_manual.push(SkippedFinding {
                        file: finding.file.clone(),
                        line: finding.line,
                        rule_id: finding.rule_id.clone(),
                        reason,
                    }),
                }
            }
            RULE_MODEL_REASONING_EFFORT_HIGH => {
                match plan_model_reasoning_effort_fix(
                    source,
                    language,
                    finding,
                    &call_nodes,
                    &mut handled_calls,
                ) {
                    Ok(edit) => candidate_edits.push(edit),
                    Err(reason) => skipped_manual.push(SkippedFinding {
                        file: finding.file.clone(),
                        line: finding.line,
                        rule_id: finding.rule_id.clone(),
                        reason,
                    }),
                }
            }
            RULE_MODEL_DEPRECATED => {
                match plan_model_deprecated_fix(
                    source,
                    language,
                    finding,
                    &call_nodes,
                    &mut handled_calls,
                ) {
                    Ok(edit) => candidate_edits.push(edit),
                    Err(reason) => skipped_manual.push(SkippedFinding {
                        file: finding.file.clone(),
                        line: finding.line,
                        rule_id: finding.rule_id.clone(),
                        reason,
                    }),
                }
            }
            RULE_LIB_ANTHROPIC_SDK_NO_CACHE_CONTROL => {
                if edits_already_add_cache_control(&candidate_edits) {
                    continue;
                }
                match plan_lib_anthropic_sdk_no_cache_control_fix(
                    source,
                    language,
                    finding,
                    &call_nodes,
                    &mut handled_calls,
                ) {
                    Ok(edit) => candidate_edits.push(edit),
                    Err(reason) => skipped_manual.push(SkippedFinding {
                        file: finding.file.clone(),
                        line: finding.line,
                        rule_id: finding.rule_id.clone(),
                        reason,
                    }),
                }
            }
            RULE_PROMPT_VOLATILE_IN_SYSTEM_PROMPT => {
                match plan_prompt_volatile_in_system_prompt_fix(
                    source,
                    language,
                    finding,
                    &call_nodes,
                    &mut handled_calls,
                ) {
                    Ok(edit) => candidate_edits.push(edit),
                    Err(reason) => skipped_manual.push(SkippedFinding {
                        file: finding.file.clone(),
                        line: finding.line,
                        rule_id: finding.rule_id.clone(),
                        reason,
                    }),
                }
            }
            RULE_OPENAI_STREAM_MISSING_INCLUDE_USAGE => {
                match plan_openai_stream_include_usage_fix(
                    source,
                    language,
                    finding,
                    &call_nodes,
                    &mut handled_calls,
                    &candidate_edits,
                ) {
                    Ok(edit) => candidate_edits.push(edit),
                    Err(reason) => skipped_manual.push(SkippedFinding {
                        file: finding.file.clone(),
                        line: finding.line,
                        rule_id: finding.rule_id.clone(),
                        reason,
                    }),
                }
            }
            RULE_MODEL_THINKING_BUDGET_EXCESSIVE => {
                match plan_model_thinking_budget_excessive_fix(
                    source,
                    language,
                    finding,
                    &call_nodes,
                    &mut handled_calls,
                ) {
                    Ok(edits) => candidate_edits.extend(edits),
                    Err(reason) => skipped_manual.push(SkippedFinding {
                        file: finding.file.clone(),
                        line: finding.line,
                        rule_id: finding.rule_id.clone(),
                        reason,
                    }),
                }
            }
            RULE_OPENAI_PROMPT_CACHE_RETENTION_ELIGIBLE => {
                match plan_openai_prompt_cache_retention_fix(
                    source,
                    language,
                    finding,
                    &call_nodes,
                    &mut handled_calls,
                    &candidate_edits,
                ) {
                    Ok(edit) => candidate_edits.push(edit),
                    Err(reason) => skipped_manual.push(SkippedFinding {
                        file: finding.file.clone(),
                        line: finding.line,
                        rule_id: finding.rule_id.clone(),
                        reason,
                    }),
                }
            }
            RULE_OPENAI_REASONING_DEPRECATED_MAX_TOKENS => {
                match plan_openai_reasoning_deprecated_max_tokens_fix(
                    source,
                    language,
                    finding,
                    &call_nodes,
                    &mut handled_calls,
                ) {
                    Ok(edit) => candidate_edits.push(edit),
                    Err(reason) => skipped_manual.push(SkippedFinding {
                        file: finding.file.clone(),
                        line: finding.line,
                        rule_id: finding.rule_id.clone(),
                        reason,
                    }),
                }
            }
            RULE_VERCEL_AI_UNBOUNDED_TOOL_STEPS => {
                match plan_vercel_ai_unbounded_tool_steps_fix(
                    source,
                    language,
                    finding,
                    &call_nodes,
                    &mut handled_calls,
                    &candidate_edits,
                ) {
                    Ok(edit) => candidate_edits.push(edit),
                    Err(reason) => skipped_manual.push(SkippedFinding {
                        file: finding.file.clone(),
                        line: finding.line,
                        rule_id: finding.rule_id.clone(),
                        reason,
                    }),
                }
            }
            RULE_VERCEL_AI_ANTHROPIC_CACHE_MISSING => {
                match plan_vercel_ai_anthropic_cache_missing_fix(
                    source,
                    language,
                    finding,
                    &call_nodes,
                    &mut handled_calls,
                    &candidate_edits,
                ) {
                    Ok(edit) => candidate_edits.push(edit),
                    Err(reason) => skipped_manual.push(SkippedFinding {
                        file: finding.file.clone(),
                        line: finding.line,
                        rule_id: finding.rule_id.clone(),
                        reason,
                    }),
                }
            }
            RULE_LANGGRAPH_RECURSION_LIMIT_UNBOUNDED => {
                match plan_langgraph_recursion_limit_unbounded_fix(
                    &tree,
                    source,
                    language,
                    finding,
                    &mut handled_calls,
                    &candidate_edits,
                ) {
                    Ok(edits) => candidate_edits.extend(edits),
                    Err(reason) => skipped_manual.push(SkippedFinding {
                        file: finding.file.clone(),
                        line: finding.line,
                        rule_id: finding.rule_id.clone(),
                        reason,
                    }),
                }
            }
            RULE_GEMINI_CACHED_CONTENT_EXCESSIVE_TTL => {
                match plan_gemini_cached_content_excessive_ttl_fix(
                    source,
                    language,
                    finding,
                    &call_nodes,
                    &mut handled_calls,
                    &candidate_edits,
                ) {
                    Ok(edit) => candidate_edits.push(edit),
                    Err(reason) => skipped_manual.push(SkippedFinding {
                        file: finding.file.clone(),
                        line: finding.line,
                        rule_id: finding.rule_id.clone(),
                        reason,
                    }),
                }
            }
            RULE_OPENAI_RESPONSES_UNBOUNDED_TOOL_CALLS => {
                match plan_openai_responses_unbounded_tool_calls_fix(
                    source,
                    language,
                    finding,
                    &call_nodes,
                    &mut handled_calls,
                    &candidate_edits,
                ) {
                    Ok(edit) => candidate_edits.push(edit),
                    Err(reason) => skipped_manual.push(SkippedFinding {
                        file: finding.file.clone(),
                        line: finding.line,
                        rule_id: finding.rule_id.clone(),
                        reason,
                    }),
                }
            }
            RULE_OPENAI_WEB_SEARCH_HIGH_CONTEXT_SIZE => {
                match plan_openai_web_search_high_context_size_fix(
                    &tree,
                    source,
                    language,
                    finding,
                    &mut handled_calls,
                ) {
                    Ok(edit) => candidate_edits.push(edit),
                    Err(reason) => skipped_manual.push(SkippedFinding {
                        file: finding.file.clone(),
                        line: finding.line,
                        rule_id: finding.rule_id.clone(),
                        reason,
                    }),
                }
            }
            RULE_ANTHROPIC_EFFORT_MAX_OR_HIGH => {
                match plan_anthropic_effort_max_or_high_fix(
                    source,
                    language,
                    finding,
                    &call_nodes,
                    &mut handled_calls,
                ) {
                    Ok(edit) => candidate_edits.push(edit),
                    Err(reason) => skipped_manual.push(SkippedFinding {
                        file: finding.file.clone(),
                        line: finding.line,
                        rule_id: finding.rule_id.clone(),
                        reason,
                    }),
                }
            }
            RULE_OPENAI_VOLATILE_PROMPT_CACHE_KEY => {
                match plan_openai_volatile_prompt_cache_key_fix(
                    &tree,
                    source,
                    language,
                    Path::new(path),
                    finding,
                    &mut handled_calls,
                    &mut openai_key_ordinal,
                ) {
                    Ok(edit) => candidate_edits.push(edit),
                    Err(reason) => skipped_manual.push(SkippedFinding {
                        file: finding.file.clone(),
                        line: finding.line,
                        rule_id: finding.rule_id.clone(),
                        reason,
                    }),
                }
            }
            RULE_PROMPT_DYNAMIC_PREFIX_BREAKS_CACHE => {
                match plan_prompt_dynamic_prefix_breaks_cache_fix(
                    &tree,
                    source,
                    language,
                    finding,
                    &mut handled_calls,
                    &candidate_edits,
                ) {
                    Ok(Some(edit)) => candidate_edits.push(edit),
                    Ok(None) => {}
                    Err(reason) => skipped_manual.push(SkippedFinding {
                        file: finding.file.clone(),
                        line: finding.line,
                        rule_id: finding.rule_id.clone(),
                        reason,
                    }),
                }
            }
            RULE_OUTPUT_NO_MAX_TOKENS => match opts.default_max_tokens {
                Some(limit) if limit > 0 => {
                    match plan_output_no_max_tokens_fix(
                        source,
                        language,
                        finding,
                        &call_nodes,
                        &mut handled_calls,
                        &candidate_edits,
                        limit,
                    ) {
                        Ok(edit) => candidate_edits.push(edit),
                        Err(reason) => skipped_manual.push(SkippedFinding {
                            file: finding.file.clone(),
                            line: finding.line,
                            rule_id: finding.rule_id.clone(),
                            reason,
                        }),
                    }
                }
                _ => skipped_manual.push(SkippedFinding {
                    file: finding.file.clone(),
                    line: finding.line,
                    rule_id: finding.rule_id.clone(),
                    reason: "opt-in autofixer disabled (pass --default-max-tokens <N> to enable)"
                        .to_string(),
                }),
            },
            _ => {
                skipped_manual.push(SkippedFinding {
                    file: finding.file.clone(),
                    line: finding.line,
                    rule_id: finding.rule_id.clone(),
                    reason: "no deterministic autofixer for rule (manual review required)"
                        .to_string(),
                });
            }
        }
    }

    if candidate_edits.is_empty() {
        return SourceFixOutcome {
            fixed: source.to_string(),
            applied_edits: Vec::new(),
            skipped_manual,
            diff: String::new(),
            rolled_back_on_syntax_error: false,
        };
    }

    match apply_edits_with_ast_guard(source, language, candidate_edits.clone()) {
        Ok(result) => {
            for conflict in result.skipped_conflicts {
                let line = byte_offset_to_line(source, conflict.start);
                skipped_manual.push(SkippedFinding {
                    file: path.to_string(),
                    line,
                    rule_id: conflict.rule_id,
                    reason: "overlapping edit skipped for safety".to_string(),
                });
            }
            let diff = if result.fixed != source {
                format_unified_diff(path, source, &result.fixed, &result.applied)
            } else {
                String::new()
            };
            SourceFixOutcome {
                fixed: result.fixed,
                applied_edits: result.applied,
                skipped_manual,
                diff,
                rolled_back_on_syntax_error: false,
            }
        }
        Err(err) => {
            let reason = match err {
                AstGuardError::OriginalParseFailed(e) => {
                    format!("original AST parse failed ({e}); patch rolled back")
                }
                AstGuardError::PatchedParseFailed(e) => {
                    format!("patched AST parse failed ({e}); patch rolled back")
                }
                AstGuardError::SyntaxErrorsIncreased {
                    original_errors,
                    patched_errors,
                } => format!(
                    "patched file increased tree-sitter syntax errors ({original_errors} -> {patched_errors}); patch rolled back"
                ),
            };
            let mut reported_rules: HashSet<(String, u32)> = HashSet::new();
            for edit in candidate_edits {
                let line = byte_offset_to_line(source, edit.start);
                if reported_rules.insert((edit.rule_id.clone(), line)) {
                    skipped_manual.push(SkippedFinding {
                        file: path.to_string(),
                        line,
                        rule_id: edit.rule_id,
                        reason: reason.clone(),
                    });
                }
            }
            SourceFixOutcome {
                fixed: source.to_string(),
                applied_edits: Vec::new(),
                skipped_manual,
                diff: String::new(),
                rolled_back_on_syntax_error: true,
            }
        }
    }
}

/// Validate non-overlapping byte ranges, apply edits in reverse byte order,
/// and re-parse with tree-sitter to ensure syntax errors do not increase.
pub fn apply_edits_with_ast_guard(
    source: &str,
    language: Language,
    mut edits: Vec<TextEdit>,
) -> Result<AstGuardedApply, AstGuardError> {
    let orig_tree = parse_cached(source, language)
        .map_err(|e| AstGuardError::OriginalParseFailed(e.to_string()))?;
    let orig_has_error = orig_tree.root_node().has_error();
    let orig_error_count = count_syntax_errors(&orig_tree);

    edits.sort_by(|a, b| a.start.cmp(&b.start).then_with(|| a.end.cmp(&b.end)));

    let mut accepted: Vec<TextEdit> = Vec::with_capacity(edits.len());
    let mut skipped_conflicts: Vec<TextEdit> = Vec::new();

    for edit in edits {
        if edit.start > edit.end
            || edit.end > source.len()
            || !source.is_char_boundary(edit.start)
            || !source.is_char_boundary(edit.end)
        {
            skipped_conflicts.push(edit);
            continue;
        }
        if let Some(prev) = accepted.last() {
            let overlaps =
                edit.start < prev.end || (prev.start == prev.end && edit.start == prev.start);
            if overlaps {
                skipped_conflicts.push(edit);
                continue;
            }
        }
        accepted.push(edit);
    }

    let mut fixed = source.to_string();
    // Apply strictly in reverse byte-offset order so earlier offsets stay valid.
    for edit in accepted.iter().rev() {
        fixed.replace_range(edit.start..edit.end, &edit.replacement);
    }

    let patched_tree = parse_cached(&fixed, language)
        .map_err(|e| AstGuardError::PatchedParseFailed(e.to_string()))?;
    let patched_has_error = patched_tree.root_node().has_error();
    let patched_error_count = count_syntax_errors(&patched_tree);

    if (!orig_has_error && patched_has_error) || patched_error_count > orig_error_count {
        return Err(AstGuardError::SyntaxErrorsIncreased {
            original_errors: orig_error_count,
            patched_errors: patched_error_count,
        });
    }

    Ok(AstGuardedApply {
        fixed,
        applied: accepted,
        skipped_conflicts,
    })
}

fn count_syntax_errors(tree: &Tree) -> usize {
    let mut count = 0usize;
    let mut stack = vec![tree.root_node()];
    while let Some(node) = stack.pop() {
        if node.is_error() || node.is_missing() {
            count += 1;
        }
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            stack.push(child);
        }
    }
    count
}

// ---------------------------------------------------------------------------
// AST call-node collection
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
struct CallNode<'a> {
    node: Node<'a>,
    callee: &'a str,
    start_line: u32,
    callee_end_line: u32,
}

fn collect_call_nodes<'a>(tree: &'a Tree, source: &'a str) -> Vec<CallNode<'a>> {
    let src = source.as_bytes();
    let mut out = Vec::new();
    let mut stack = vec![tree.root_node()];

    while let Some(node) = stack.pop() {
        if node.kind() == "call" || node.kind() == "call_expression" {
            if let Some(func) = node.child_by_field_name("function") {
                let callee = func.utf8_text(src).unwrap_or("");
                out.push(CallNode {
                    node,
                    callee,
                    start_line: node.start_position().row as u32 + 1,
                    callee_end_line: func.end_position().row as u32 + 1,
                });
            }
        }
        let mut cursor = node.walk();
        let children: Vec<Node<'a>> = node.children(&mut cursor).collect();
        // Push in reverse so stack pops left-to-right (source byte order).
        for child in children.into_iter().rev() {
            stack.push(child);
        }
    }

    out.sort_by_key(|c| (c.node.start_byte(), c.node.end_byte()));
    out
}

fn unquote_string_literal(raw: &str) -> Option<&str> {
    let s = raw.trim();
    if s.len() >= 2
        && ((s.starts_with('"') && s.ends_with('"')) || (s.starts_with('\'') && s.ends_with('\'')))
    {
        Some(&s[1..s.len() - 1])
    } else {
        None
    }
}

fn pair_key_name<'a>(pair: Node<'a>, source: &'a str) -> Option<&'a str> {
    let key = pair.child_by_field_name("key")?;
    let raw = key.utf8_text(source.as_bytes()).ok()?.trim();
    match key.kind() {
        "property_identifier" | "identifier" => Some(raw),
        "string" => unquote_string_literal(raw),
        _ => unquote_string_literal(raw),
    }
}

fn non_comment_named_children<'a>(node: Node<'a>) -> Vec<Node<'a>> {
    let mut cursor = node.walk();
    node.named_children(&mut cursor)
        .filter(|c| c.kind() != "comment")
        .collect()
}

fn line_ending_at(source: &str, byte_pos: usize) -> &'static str {
    if let Some(rel) = source[byte_pos..].find('\n') {
        let abs = byte_pos + rel;
        if abs > 0 && source.as_bytes()[abs - 1] == b'\r' {
            return "\r\n";
        }
    }
    "\n"
}

fn line_indent_at(source: &str, byte_pos: usize) -> &str {
    let start = line_start_byte(source, byte_pos);
    let bytes = source.as_bytes();
    let mut i = start;
    while i < bytes.len() && matches!(bytes[i], b' ' | b'\t') {
        i += 1;
    }
    &source[start..i]
}

fn line_start_byte(source: &str, byte_pos: usize) -> usize {
    let clamped = byte_pos.min(source.len());
    match source[..clamped].rfind('\n') {
        Some(nl) => nl + 1,
        None => 0,
    }
}

fn byte_offset_to_line(source: &str, byte_pos: usize) -> u32 {
    let clamped = byte_pos.min(source.len());
    source[..clamped].bytes().filter(|&b| b == b'\n').count() as u32 + 1
}

// ---------------------------------------------------------------------------
// Autofixer 1: cache-openai-prompt-cache-key-missing
// ---------------------------------------------------------------------------

/// Derive a deterministic, sanitized kebab-case `prompt_cache_key`
/// (`[a-z0-9-]`, <= 64 chars) from `path` (and `ordinal` when a file has
/// multiple flagged calls).
///
/// Example: `src/agents/triage.py` (ordinal 0) -> `"triage-v1"`.
#[must_use]
pub fn derive_prompt_cache_key(path: &Path, ordinal: usize) -> String {
    const GENERIC_STEMS: &[&str] = &["index", "main", "app", "client", "__init__", "mod", "lib"];
    const GENERIC_PARENTS: &[&str] = &["src", "lib", "app", "pkg", "packages", "apps"];

    let raw_stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .map(sanitize_kebab)
        .unwrap_or_default();

    let use_parent = raw_stem.is_empty() || GENERIC_STEMS.contains(&raw_stem.as_str());
    let parent_name = if use_parent {
        path.parent()
            .and_then(|p| p.file_name())
            .and_then(|s| s.to_str())
            .filter(|s| !s.starts_with('.'))
            .map(sanitize_kebab)
            .filter(|s| !s.is_empty() && !GENERIC_PARENTS.contains(&s.as_str()))
    } else {
        None
    };

    let mut base = if let Some(parent) = parent_name {
        parent
    } else if !raw_stem.is_empty() && raw_stem != "init" {
        raw_stem
    } else {
        "openai-prompt".to_string()
    };

    if base.len() > 48 {
        base.truncate(48);
        base = base.trim_end_matches('-').to_string();
    }
    if base.is_empty() {
        base = "openai-prompt".to_string();
    }

    if ordinal == 0 {
        format!("{base}-v1")
    } else {
        let num = ordinal + 1;
        format!("{base}-{num}-v1")
    }
}

fn sanitize_kebab(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut prev_dash = false;
    for ch in raw.chars() {
        let lc = ch.to_ascii_lowercase();
        if lc.is_ascii_alphanumeric() {
            out.push(lc);
            prev_dash = false;
        } else if !out.is_empty() && !prev_dash {
            out.push('-');
            prev_dash = true;
        }
    }
    out.trim_matches('-').to_string()
}

fn is_openai_cache_key_callee(callee: &str) -> bool {
    callee.ends_with("chat.completions.create") || callee.ends_with("responses.create")
}

fn plan_openai_prompt_cache_key_fix<'a>(
    source: &'a str,
    language: Language,
    path: &Path,
    finding: &Finding,
    calls: &[CallNode<'a>],
    handled: &mut HashSet<(&'static str, usize, usize)>,
    ordinal: &mut usize,
) -> Result<TextEdit, String> {
    let call = calls
        .iter()
        .find(|c| {
            c.start_line == finding.line
                && is_openai_cache_key_callee(c.callee)
                && !handled.contains(&(
                    RULE_OPENAI_CACHE_KEY,
                    c.node.start_byte(),
                    c.node.end_byte(),
                ))
        })
        .ok_or_else(|| "could not locate unambiguous OpenAI call node in AST".to_string())?;

    let span = (call.node.start_byte(), call.node.end_byte());
    let key = derive_prompt_cache_key(path, *ordinal);

    let edit = match language {
        Language::Python => plan_openai_key_python(source, call.node, &key)?,
        Language::Typescript | Language::Javascript => plan_openai_key_js(source, call.node, &key)?,
        Language::Markdown => return Err("unsupported language".to_string()),
    };

    handled.insert((RULE_OPENAI_CACHE_KEY, span.0, span.1));
    *ordinal += 1;
    Ok(edit)
}

fn plan_openai_key_python(source: &str, call: Node<'_>, key: &str) -> Result<TextEdit, String> {
    let args = call
        .child_by_field_name("arguments")
        .ok_or_else(|| "Python call missing argument_list".to_string())?;
    let args_bytes = source.as_bytes();
    if args.start_byte() >= args_bytes.len() || args_bytes[args.start_byte()] != b'(' {
        return Err("Python argument_list does not begin with '('".to_string());
    }

    let children = non_comment_named_children(args);
    // Reject if a positional argument exists (inserting a keyword arg before a
    // positional argument is a Python SyntaxError).
    let has_positional = children
        .iter()
        .any(|c| !matches!(c.kind(), "keyword_argument" | "dictionary_splat"));
    if has_positional {
        return Err("Python call contains positional arguments; skipping for safety".to_string());
    }

    // Double-check we don't already have prompt_cache_key.
    for child in &children {
        if child.kind() == "keyword_argument" {
            if let Some(name) = child.child_by_field_name("name") {
                if name.utf8_text(args_bytes).ok() == Some("prompt_cache_key") {
                    return Err("prompt_cache_key already present".to_string());
                }
            }
        }
    }

    let open_paren_after = args.start_byte() + 1;
    let first_child = children.first().copied();
    let nl = line_ending_at(source, open_paren_after);

    let (insert_pos, replacement) = if let Some(first) = first_child {
        let between = &source[open_paren_after..first.start_byte()];
        if let Some(rel_nl) = between.find('\n') {
            let after_nl = open_paren_after + rel_nl + 1;
            let indent = line_indent_at(source, first.start_byte());
            let indent_str = if indent.is_empty() {
                format!("{}    ", line_indent_at(source, call.start_byte()))
            } else {
                indent.to_string()
            };
            (
                after_nl,
                format!("{indent_str}prompt_cache_key=\"{key}\",{nl}"),
            )
        } else {
            // Single-line call: `create(model="...", tools=...)`
            let mut pos = open_paren_after;
            while pos < first.start_byte() && matches!(args_bytes[pos], b' ' | b'\t') {
                pos += 1;
            }
            (pos, format!("prompt_cache_key=\"{key}\", "))
        }
    } else {
        return Err("Python call has empty argument list".to_string());
    };

    Ok(TextEdit {
        start: insert_pos,
        end: insert_pos,
        replacement,
        rule_id: RULE_OPENAI_CACHE_KEY.to_string(),
        description: format!("add prompt_cache_key=\"{key}\""),
    })
}

fn plan_openai_key_js(source: &str, call: Node<'_>, key: &str) -> Result<TextEdit, String> {
    let args = call
        .child_by_field_name("arguments")
        .ok_or_else(|| "JS/TS call missing arguments node".to_string())?;
    let arg_children = non_comment_named_children(args);
    let first_arg = arg_children
        .first()
        .copied()
        .ok_or_else(|| "JS/TS call has no arguments".to_string())?;

    if first_arg.kind() != "object" {
        return Err(
            "first argument is not an object literal; cannot safely insert prompt_cache_key"
                .to_string(),
        );
    }

    let bytes = source.as_bytes();
    if first_arg.start_byte() >= bytes.len() || bytes[first_arg.start_byte()] != b'{' {
        return Err("JS/TS object literal does not begin with '{'".to_string());
    }

    let props = non_comment_named_children(first_arg);
    for prop in &props {
        match prop.kind() {
            "pair" if pair_key_name(*prop, source) == Some("prompt_cache_key") => {
                return Err("prompt_cache_key already present".to_string());
            }
            "shorthand_property_identifier"
                if prop.utf8_text(bytes).ok() == Some("prompt_cache_key") =>
            {
                return Err("prompt_cache_key already present".to_string());
            }
            _ => {}
        }
    }

    let open_brace_after = first_arg.start_byte() + 1;
    let first_prop = props
        .first()
        .copied()
        .ok_or_else(|| "JS/TS payload object is empty".to_string())?;
    let nl = line_ending_at(source, open_brace_after);

    let between = &source[open_brace_after..first_prop.start_byte()];
    let (insert_pos, replacement) = if let Some(rel_nl) = between.find('\n') {
        let after_nl = open_brace_after + rel_nl + 1;
        let indent = line_indent_at(source, first_prop.start_byte());
        let indent_str = if indent.is_empty() {
            format!("{}  ", line_indent_at(source, call.start_byte()))
        } else {
            indent.to_string()
        };
        (
            after_nl,
            format!("{indent_str}prompt_cache_key: \"{key}\",{nl}"),
        )
    } else if bytes.get(open_brace_after) == Some(&b' ') {
        (open_brace_after, format!(" prompt_cache_key: \"{key}\","))
    } else {
        (open_brace_after, format!("prompt_cache_key: \"{key}\", "))
    };

    Ok(TextEdit {
        start: insert_pos,
        end: insert_pos,
        replacement,
        rule_id: RULE_OPENAI_CACHE_KEY.to_string(),
        description: format!("add prompt_cache_key: \"{key}\""),
    })
}

// ---------------------------------------------------------------------------
// Autofixer 2: cache-non-deterministic-tools
// ---------------------------------------------------------------------------

fn is_non_deterministic_tools_callee(callee: &str) -> bool {
    callee.ends_with("messages.create")
        || callee.ends_with("messages.stream")
        || callee.ends_with("chat.completions.create")
        || callee.ends_with("responses.create")
}

fn plan_non_deterministic_tools_fix<'a>(
    source: &'a str,
    language: Language,
    finding: &Finding,
    calls: &[CallNode<'a>],
    handled: &mut HashSet<(&'static str, usize, usize)>,
) -> Result<TextEdit, String> {
    let call = calls
        .iter()
        .find(|c| {
            c.start_line == finding.line
                && is_non_deterministic_tools_callee(c.callee)
                && !handled.contains(&(
                    RULE_NON_DETERMINISTIC_TOOLS,
                    c.node.start_byte(),
                    c.node.end_byte(),
                ))
        })
        .ok_or_else(|| "could not locate flagged LLM call node in AST".to_string())?;

    let tools_val = find_tools_value_node(source, call.node, language)
        .ok_or_else(|| "could not locate unambiguous `tools` argument node".to_string())?;

    let replacement = match language {
        Language::Python => rewrite_python_tools_expr(source, tools_val),
        Language::Typescript | Language::Javascript => rewrite_js_tools_expr(source, tools_val),
        Language::Markdown => None,
    }
    .ok_or_else(|| {
        "complex or dynamic `tools` expression (comprehension/spread/etc.); requires manual refactor"
            .to_string()
    })?;

    handled.insert((
        RULE_NON_DETERMINISTIC_TOOLS,
        call.node.start_byte(),
        call.node.end_byte(),
    ));

    Ok(TextEdit {
        start: tools_val.start_byte(),
        end: tools_val.end_byte(),
        replacement,
        rule_id: RULE_NON_DETERMINISTIC_TOOLS.to_string(),
        description: "sort `tools` deterministically by tool name".to_string(),
    })
}

fn find_tools_value_node<'a>(
    source: &'a str,
    call: Node<'a>,
    language: Language,
) -> Option<Node<'a>> {
    let args = call.child_by_field_name("arguments")?;
    let bytes = source.as_bytes();

    match language {
        Language::Python => {
            for child in non_comment_named_children(args) {
                if child.kind() == "keyword_argument" {
                    let name = child.child_by_field_name("name")?;
                    if name.utf8_text(bytes).ok() == Some("tools") {
                        return child.child_by_field_name("value");
                    }
                } else if child.kind() == "dictionary_splat" {
                    if let Some(dict) = non_comment_named_children(child)
                        .into_iter()
                        .find(|n| n.kind() == "dictionary")
                    {
                        for pair in non_comment_named_children(dict) {
                            if pair.kind() == "pair" && pair_key_name(pair, source) == Some("tools")
                            {
                                return pair.child_by_field_name("value");
                            }
                        }
                    }
                }
            }
            None
        }
        Language::Typescript | Language::Javascript => {
            let first_arg = non_comment_named_children(args).into_iter().next()?;
            if first_arg.kind() != "object" {
                return None;
            }
            for prop in non_comment_named_children(first_arg) {
                if prop.kind() == "pair" && pair_key_name(prop, source) == Some("tools") {
                    return prop.child_by_field_name("value");
                }
            }
            None
        }
        Language::Markdown => None,
    }
}

fn is_python_values_call(node: Node<'_>, source: &str) -> bool {
    if node.kind() != "call" {
        return false;
    }
    let Some(func) = node.child_by_field_name("function") else {
        return false;
    };
    if func.kind() != "attribute" {
        return false;
    }
    let Some(attr) = func.child_by_field_name("attribute") else {
        return false;
    };
    if attr.utf8_text(source.as_bytes()).ok() != Some("values") {
        return false;
    }
    let Some(args) = node.child_by_field_name("arguments") else {
        return false;
    };
    non_comment_named_children(args).is_empty()
}

fn is_python_set_call(node: Node<'_>, source: &str) -> bool {
    if node.kind() != "call" {
        return false;
    }
    let Some(func) = node.child_by_field_name("function") else {
        return false;
    };
    if func.utf8_text(source.as_bytes()).ok() != Some("set") {
        return false;
    }
    let Some(args) = node.child_by_field_name("arguments") else {
        return false;
    };
    let arg_children = non_comment_named_children(args);
    arg_children.len() == 1
        && !matches!(
            arg_children[0].kind(),
            "keyword_argument" | "dictionary_splat" | "list_splat"
        )
}

fn rewrite_python_tools_expr(source: &str, expr: Node<'_>) -> Option<String> {
    if expr.has_error() {
        return None;
    }
    let bytes = source.as_bytes();

    // Case 1: `X.values()`
    if is_python_values_call(expr, source) {
        let inner = expr.utf8_text(bytes).ok()?.trim();
        return Some(format!(
            "sorted({inner}, key=lambda t: t.get(\"name\", \"\"))"
        ));
    }

    // Case 2: `set(X)`
    if is_python_set_call(expr, source) {
        let inner = expr.utf8_text(bytes).ok()?.trim();
        return Some(format!(
            "sorted({inner}, key=lambda t: t.get(\"name\", \"\"))"
        ));
    }

    // Case 3: `list(X.values())` or `list(set(X))`
    if expr.kind() == "call" {
        let func = expr.child_by_field_name("function")?;
        if func.utf8_text(bytes).ok() == Some("list") {
            let args = expr.child_by_field_name("arguments")?;
            let arg_children = non_comment_named_children(args);
            if arg_children.len() == 1 {
                let inner_node = arg_children[0];
                if is_python_values_call(inner_node, source)
                    || is_python_set_call(inner_node, source)
                {
                    let inner = inner_node.utf8_text(bytes).ok()?.trim();
                    return Some(format!(
                        "sorted({inner}, key=lambda t: t.get(\"name\", \"\"))"
                    ));
                }
            }
        }
    }

    // Case 4: `[*set(X)]` or `[*X.values()]`
    // Note: in tree-sitter-python, `*set(X)` inside `[...]` can parse either as
    // `(list (list_splat (call ...)))` or as
    // `(list (call function: (list_splat (identifier)) arguments: ...))`.
    if expr.kind() == "list" {
        let elems = non_comment_named_children(expr);
        if elems.len() == 1 {
            let elem = elems[0];
            if elem.kind() == "list_splat" {
                let splat_children = non_comment_named_children(elem);
                if splat_children.len() == 1 {
                    let inner_node = splat_children[0];
                    if is_python_set_call(inner_node, source)
                        || is_python_values_call(inner_node, source)
                    {
                        let inner = inner_node.utf8_text(bytes).ok()?.trim();
                        return Some(format!(
                            "sorted({inner}, key=lambda t: t.get(\"name\", \"\"))"
                        ));
                    }
                }
            } else if elem.kind() == "call" {
                let elem_text = elem.utf8_text(bytes).ok()?.trim();
                if let Some(stripped) = elem_text.strip_prefix('*') {
                    let func = elem.child_by_field_name("function")?;
                    let args = elem.child_by_field_name("arguments")?;
                    let arg_children = non_comment_named_children(args);
                    let is_splat_set = func.kind() == "list_splat"
                        && non_comment_named_children(func)
                            .first()
                            .and_then(|n| n.utf8_text(bytes).ok())
                            == Some("set")
                        && arg_children.len() == 1
                        && !matches!(
                            arg_children[0].kind(),
                            "keyword_argument" | "dictionary_splat" | "list_splat"
                        );
                    let is_splat_values = func.kind() == "attribute"
                        && func
                            .child_by_field_name("attribute")
                            .and_then(|a| a.utf8_text(bytes).ok())
                            == Some("values")
                        && arg_children.is_empty();
                    if is_splat_set || is_splat_values {
                        let inner = stripped.trim();
                        return Some(format!(
                            "sorted({inner}, key=lambda t: t.get(\"name\", \"\"))"
                        ));
                    }
                }
            }
        }
    }

    None
}

fn is_js_new_set(node: Node<'_>, source: &str) -> bool {
    if node.kind() != "new_expression" {
        return false;
    }
    let Some(ctor) = node.child_by_field_name("constructor") else {
        return false;
    };
    ctor.utf8_text(source.as_bytes()).ok() == Some("Set")
}

fn is_js_values_call(node: Node<'_>, source: &str) -> bool {
    if node.kind() != "call_expression" {
        return false;
    }
    let Some(func) = node.child_by_field_name("function") else {
        return false;
    };
    if func.kind() != "member_expression" {
        return false;
    }
    let Some(prop) = func.child_by_field_name("property") else {
        return false;
    };
    if prop.utf8_text(source.as_bytes()).ok() != Some("values") {
        return false;
    }
    let Some(args) = node.child_by_field_name("arguments") else {
        return false;
    };
    non_comment_named_children(args).is_empty()
}

fn rewrite_js_tools_expr(source: &str, expr: Node<'_>) -> Option<String> {
    if expr.has_error() {
        return None;
    }
    let bytes = source.as_bytes();
    let raw = expr.utf8_text(bytes).ok()?.trim();

    match expr.kind() {
        // Case 1: `[...new Set(X)]` or `[...X.values()]`
        "array" => {
            let elems = non_comment_named_children(expr);
            if elems.len() == 1 && elems[0].kind() == "spread_element" {
                let spread_children = non_comment_named_children(elems[0]);
                if spread_children.len() == 1
                    && (is_js_new_set(spread_children[0], source)
                        || is_js_values_call(spread_children[0], source))
                {
                    return Some(format!("{raw}{JS_SORT_SUFFIX}"));
                }
            }
            None
        }
        // Case 2: `Object.values(X)`, `Array.from(new Set(X))`, `Array.from(X.values())`, `X.filter(...)`
        "call_expression" => {
            let func = expr.child_by_field_name("function")?;
            if func.kind() != "member_expression" {
                return None;
            }
            let obj = func.child_by_field_name("object")?;
            let prop = func.child_by_field_name("property")?;
            let obj_text = obj.utf8_text(bytes).ok()?.trim();
            let prop_text = prop.utf8_text(bytes).ok()?.trim();
            let args = expr.child_by_field_name("arguments")?;
            let arg_children = non_comment_named_children(args);

            if obj_text == "Object" && prop_text == "values" && arg_children.len() == 1 {
                return Some(format!("{raw}{JS_SORT_SUFFIX}"));
            }

            if obj_text == "Array"
                && prop_text == "from"
                && arg_children.len() == 1
                && (is_js_new_set(arg_children[0], source)
                    || is_js_values_call(arg_children[0], source))
            {
                return Some(format!("{raw}{JS_SORT_SUFFIX}"));
            }

            if prop_text == "filter" && !arg_children.is_empty() {
                return Some(format!("{raw}{JS_SORT_SUFFIX}"));
            }

            None
        }
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Autofixer 3: cache-anthropic-breakpoint-overflow
// ---------------------------------------------------------------------------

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

fn cache_control_decl_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r#"(?:["']cache_control["']\s*:|\bcache_control\s*(?::|=[^=]))"#)
            .expect("cache_control declaration regex is valid")
    })
}

fn strip_comments_for_count(src: &str, language: Language) -> String {
    let bytes = src.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut i = 0;

    while i < len {
        let b = bytes[i];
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
        if language == Language::Python && b == b'#' {
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if language != Language::Python && b == b'/' && i + 1 < len && bytes[i + 1] == b'/' {
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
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
        let ch = src[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn is_well_formed_cache_control_value(node: Node<'_>, language: Language) -> bool {
    if node.has_error() {
        return false;
    }
    match language {
        Language::Python => node.kind() == "dictionary",
        Language::Typescript | Language::Javascript => match node.kind() {
            "object" => true,
            "as_expression" | "satisfies_expression" | "parenthesized_expression" => {
                non_comment_named_children(node)
                    .first()
                    .is_some_and(|inner| is_well_formed_cache_control_value(*inner, language))
            }
            _ => false,
        },
        Language::Markdown => false,
    }
}

/// Collect all `cache_control` property AST nodes (`pair` / `keyword_argument`)
/// inside `root` in document byte order.
fn collect_cache_control_props<'a>(
    root: Node<'a>,
    source: &'a str,
    language: Language,
) -> Vec<(Node<'a>, bool)> {
    let bytes = source.as_bytes();
    let mut props = Vec::new();
    let mut stack = vec![root];

    while let Some(node) = stack.pop() {
        let mut matched = false;
        match node.kind() {
            "pair" if pair_key_name(node, source) == Some("cache_control") => {
                let is_literal_obj = node
                    .child_by_field_name("value")
                    .is_some_and(|v| is_well_formed_cache_control_value(v, language));
                props.push((node, is_literal_obj));
                matched = true;
            }
            "keyword_argument"
                if language == Language::Python
                    && node
                        .child_by_field_name("name")
                        .and_then(|n| n.utf8_text(bytes).ok())
                        == Some("cache_control") =>
            {
                let is_literal_obj = node
                    .child_by_field_name("value")
                    .is_some_and(|v| is_well_formed_cache_control_value(v, language));
                props.push((node, is_literal_obj));
                matched = true;
            }
            _ => {}
        }

        if !matched {
            let mut cursor = node.walk();
            let children: Vec<Node<'a>> = node.children(&mut cursor).collect();
            for child in children.into_iter().rev() {
                stack.push(child);
            }
        }
    }

    props.sort_by_key(|(n, _)| n.start_byte());
    props
}

fn plan_anthropic_breakpoint_overflow_fix<'a>(
    source: &'a str,
    language: Language,
    finding: &Finding,
    calls: &[CallNode<'a>],
    handled: &mut HashSet<(&'static str, usize, usize)>,
) -> Result<Vec<TextEdit>, String> {
    let bytes = source.as_bytes();
    let call = calls
        .iter()
        .find(|c| {
            c.start_line == finding.line
                && is_anthropic_messages_call(c.callee, c.node.utf8_text(bytes).unwrap_or(""))
                && !handled.contains(&(
                    RULE_ANTHROPIC_BREAKPOINT_OVERFLOW,
                    c.node.start_byte(),
                    c.node.end_byte(),
                ))
        })
        .ok_or_else(|| "could not locate Anthropic messages call node in AST".to_string())?;

    let call_text = call
        .node
        .utf8_text(bytes)
        .map_err(|_| "non-UTF-8 call span".to_string())?;
    let cleaned = strip_comments_for_count(call_text, language);
    let rule_count = cache_control_decl_regex().find_iter(&cleaned).count();

    let props = collect_cache_control_props(call.node, source, language);
    if props.len() <= MAX_ANTHROPIC_BREAKPOINTS {
        return Err(format!(
            "found {} parsed cache_control property node(s), expected > {MAX_ANTHROPIC_BREAKPOINTS}",
            props.len()
        ));
    }
    if props.len() != rule_count {
        return Err(format!(
            "ambiguous cache_control declarations ({} AST properties vs {rule_count} detected); skipping for safety",
            props.len()
        ));
    }

    // Keep first 2 (static tool/system prefix) and last 2 (latest turns);
    // remove excess middle properties: indices [2 .. props.len() - 2].
    let remove_slice = &props[2..props.len() - 2];
    let mut edits = Vec::with_capacity(remove_slice.len());

    for &(prop_node, is_literal_obj) in remove_slice {
        if !is_literal_obj {
            return Err(
                "excess cache_control uses non-literal/variable value; skipping for safety"
                    .to_string(),
            );
        }
        let Some((rm_start, rm_end)) = compute_property_removal_span(source, prop_node) else {
            return Err("could not compute clean removal span for cache_control".to_string());
        };
        edits.push(TextEdit {
            start: rm_start,
            end: rm_end,
            replacement: String::new(),
            rule_id: RULE_ANTHROPIC_BREAKPOINT_OVERFLOW.to_string(),
            description: format!(
                "remove excess middle cache_control breakpoint (keeping first 2 and last 2 of {})",
                props.len()
            ),
        });
    }

    handled.insert((
        RULE_ANTHROPIC_BREAKPOINT_OVERFLOW,
        call.node.start_byte(),
        call.node.end_byte(),
    ));

    Ok(edits)
}

/// Compute a syntax- and formatting-clean deletion span `(start, end)` for a
/// dictionary/object `pair` or Python `keyword_argument` node, cleanly
/// handling standalone lines, trailing commas, and inline properties.
fn compute_property_removal_span(source: &str, prop: Node<'_>) -> Option<(usize, usize)> {
    let parent = prop.parent()?;
    if !matches!(parent.kind(), "dictionary" | "object" | "argument_list") {
        return None;
    }

    let bytes = source.as_bytes();
    let len = bytes.len();
    let p_start = prop.start_byte();
    let p_end = prop.end_byte();

    // Check whether `prop` occupies standalone line(s):
    // only horizontal whitespace before p_start on its start line, and
    // only optional trailing comma + horizontal whitespace + newline after p_end.
    let start_line_begin = line_start_byte(source, p_start);
    let leading_only_ws = bytes[start_line_begin..p_start]
        .iter()
        .all(|&b| matches!(b, b' ' | b'\t'));

    if leading_only_ws {
        let mut after = p_end;
        while after < len && matches!(bytes[after], b' ' | b'\t') {
            after += 1;
        }
        if after < len && bytes[after] == b',' {
            after += 1;
        }
        while after < len && matches!(bytes[after], b' ' | b'\t') {
            after += 1;
        }
        if after < len && bytes[after] == b'\r' && after + 1 < len && bytes[after + 1] == b'\n' {
            return Some((start_line_begin, after + 2));
        }
        if after < len && bytes[after] == b'\n' {
            return Some((start_line_begin, after + 1));
        }
    }

    // Inline property inside `{ ... }` or `(...)`.
    // Scan past optional horizontal whitespace after p_end for a comma.
    let mut after = p_end;
    while after < len && matches!(bytes[after], b' ' | b'\t') {
        after += 1;
    }
    let has_trailing_comma = after < len && bytes[after] == b',';
    let after_comma = if has_trailing_comma {
        let mut j = after + 1;
        while j < len && matches!(bytes[j], b' ' | b'\t') {
            j += 1;
        }
        j
    } else {
        after
    };

    // Check if there is a next sibling property after `prop` (i.e. next non-ws char is not `}` or `)`).
    let mut next_sig = after_comma;
    while next_sig < len && bytes[next_sig].is_ascii_whitespace() {
        next_sig += 1;
    }
    let is_last_in_container = next_sig >= len || matches!(bytes[next_sig], b'}' | b')');

    if !is_last_in_container && has_trailing_comma {
        // First or middle inline property: remove `prop, ` (up to next property on same line).
        return Some((p_start, after_comma));
    }

    // Last inline property: check for a preceding comma before `prop`.
    let mut before = p_start;
    while before > parent.start_byte() && bytes[before - 1].is_ascii_whitespace() {
        before -= 1;
    }
    if before > parent.start_byte() && bytes[before - 1] == b',' {
        let comma_pos = before - 1;
        let rm_end = if has_trailing_comma { after + 1 } else { p_end };
        return Some((comma_pos, rm_end));
    }

    // Sole property in container: remove `prop` (+ optional trailing comma).
    let rm_end = if has_trailing_comma { after + 1 } else { p_end };
    Some((p_start, rm_end))
}

// ---------------------------------------------------------------------------
// Autofixer 4: output-n-greater-than-one
// ---------------------------------------------------------------------------

fn is_output_n_callee(callee: &str) -> bool {
    callee.ends_with("chat.completions.create")
        || callee.ends_with("completions.create")
        || callee.ends_with("messages.create")
        || callee.ends_with("generate_content")
        || callee.ends_with("generateContent")
}

fn is_multi_output_key(key: &str) -> bool {
    matches!(key, "n" | "candidate_count" | "candidateCount")
}

fn is_config_container_key(key: &str) -> bool {
    matches!(
        key,
        "generation_config" | "generationConfig" | "config" | "extra_body" | "json" | "body"
    )
}

fn parse_positive_int_gt_one(node: Node<'_>, source: &str, language: Language) -> Option<u64> {
    let expected_kind = match language {
        Language::Python => "integer",
        Language::Typescript | Language::Javascript => "number",
        Language::Markdown => return None,
    };
    if node.kind() != expected_kind {
        return None;
    }
    let text = node.utf8_text(source.as_bytes()).ok()?.trim();
    if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let val: u64 = text.parse().ok()?;
    (val > 1).then_some(val)
}

fn collect_n_literal_nodes<'a>(
    container: Node<'a>,
    source: &'a str,
    language: Language,
    allow_nested_config: bool,
    out: &mut Vec<(Node<'a>, String, u64)>,
) {
    let bytes = source.as_bytes();
    for child in non_comment_named_children(container) {
        match child.kind() {
            "keyword_argument" if language == Language::Python => {
                let Some(name) = child
                    .child_by_field_name("name")
                    .and_then(|n| n.utf8_text(bytes).ok())
                else {
                    continue;
                };
                let Some(val) = child.child_by_field_name("value") else {
                    continue;
                };
                if is_multi_output_key(name) {
                    if let Some(n) = parse_positive_int_gt_one(val, source, language) {
                        out.push((val, name.to_string(), n));
                    }
                } else if allow_nested_config && is_config_container_key(name) {
                    if val.kind() == "dictionary" {
                        collect_n_literal_nodes(val, source, language, false, out);
                    } else if val.kind() == "call" {
                        if let Some(inner_args) = val.child_by_field_name("arguments") {
                            collect_n_literal_nodes(inner_args, source, language, false, out);
                        }
                    }
                }
            }
            "dictionary_splat" if language == Language::Python => {
                if let Some(dict) = non_comment_named_children(child)
                    .into_iter()
                    .find(|n| n.kind() == "dictionary")
                {
                    collect_n_literal_nodes(dict, source, language, allow_nested_config, out);
                }
            }
            "object" if language != Language::Python => {
                collect_n_literal_nodes(child, source, language, allow_nested_config, out);
            }
            "pair" => {
                let Some(key) = pair_key_name(child, source) else {
                    continue;
                };
                let Some(val) = child.child_by_field_name("value") else {
                    continue;
                };
                if is_multi_output_key(key) {
                    if let Some(n) = parse_positive_int_gt_one(val, source, language) {
                        out.push((val, key.to_string(), n));
                    }
                } else if allow_nested_config
                    && is_config_container_key(key)
                    && matches!(val.kind(), "dictionary" | "object")
                {
                    collect_n_literal_nodes(val, source, language, false, out);
                }
            }
            _ => {}
        }
    }
}

fn plan_output_n_gt_one_fix<'a>(
    source: &'a str,
    language: Language,
    finding: &Finding,
    calls: &[CallNode<'a>],
    handled: &mut HashSet<(&'static str, usize, usize)>,
) -> Result<Vec<TextEdit>, String> {
    let call = calls
        .iter()
        .find(|c| {
            c.start_line == finding.line
                && is_output_n_callee(c.callee)
                && !handled.contains(&(
                    RULE_OUTPUT_N_GT_ONE,
                    c.node.start_byte(),
                    c.node.end_byte(),
                ))
        })
        .or_else(|| {
            calls.iter().find(|c| {
                c.start_line <= finding.line
                    && finding.line <= c.callee_end_line
                    && is_output_n_callee(c.callee)
                    && !handled.contains(&(
                        RULE_OUTPUT_N_GT_ONE,
                        c.node.start_byte(),
                        c.node.end_byte(),
                    ))
            })
        })
        .ok_or_else(|| {
            "could not locate LLM call node for output-n-greater-than-one".to_string()
        })?;

    let args = call
        .node
        .child_by_field_name("arguments")
        .ok_or_else(|| "LLM call missing arguments node".to_string())?;

    let mut targets = Vec::new();
    collect_n_literal_nodes(args, source, language, true, &mut targets);

    if targets.is_empty() {
        return Err("no literal integer n > 1 found inside call arguments".to_string());
    }

    handled.insert((
        RULE_OUTPUT_N_GT_ONE,
        call.node.start_byte(),
        call.node.end_byte(),
    ));

    Ok(targets
        .into_iter()
        .map(|(val_node, key_name, old_val)| TextEdit {
            start: val_node.start_byte(),
            end: val_node.end_byte(),
            replacement: "1".to_string(),
            rule_id: RULE_OUTPUT_N_GT_ONE.to_string(),
            description: format!("set {key_name} from {old_val} to 1"),
        })
        .collect())
}

// ---------------------------------------------------------------------------
// Shared AST helpers for autofixers #5–#9
// ---------------------------------------------------------------------------

fn unwrap_ts_wrappers<'a>(mut node: Node<'a>) -> Node<'a> {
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

fn has_descendant_kind(node: Node<'_>, kind: &str) -> bool {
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

fn is_nullish_literal(node: Node<'_>, source: &str, language: Language) -> bool {
    let node = unwrap_ts_wrappers(node);
    let raw = node.utf8_text(source.as_bytes()).unwrap_or("").trim();
    match language {
        Language::Python => node.kind() == "none" || raw == "None",
        Language::Typescript | Language::Javascript => {
            matches!(node.kind(), "null" | "undefined") || matches!(raw, "null" | "undefined")
        }
        Language::Markdown => false,
    }
}

fn unquote_any_string_literal(raw: &str) -> Option<&str> {
    let s = raw.trim();
    if s.len() >= 2
        && ((s.starts_with('"') && s.ends_with('"'))
            || (s.starts_with('\'') && s.ends_with('\''))
            || (s.starts_with('`') && s.ends_with('`')))
    {
        Some(&s[1..s.len() - 1])
    } else {
        None
    }
}

fn plain_simple_string_value<'a>(
    node: Node<'a>,
    source: &'a str,
    language: Language,
) -> Option<&'a str> {
    let node = unwrap_ts_wrappers(node);
    let bytes = source.as_bytes();
    match language {
        Language::Python => {
            if node.kind() != "string" || has_descendant_kind(node, "interpolation") {
                return None;
            }
            let raw = node.utf8_text(bytes).ok()?.trim();
            unquote_string_literal(raw)
        }
        Language::Typescript | Language::Javascript => match node.kind() {
            "string" => unquote_string_literal(node.utf8_text(bytes).ok()?.trim()),
            "template_string" => {
                if has_descendant_kind(node, "template_substitution") {
                    return None;
                }
                unquote_any_string_literal(node.utf8_text(bytes).ok()?.trim())
            }
            _ => None,
        },
        Language::Markdown => None,
    }
}

fn replace_string_preserving_quotes(
    source: &str,
    node: Node<'_>,
    new_inner: &str,
) -> Result<String, String> {
    let raw = node
        .utf8_text(source.as_bytes())
        .map_err(|_| "non-UTF-8 string literal".to_string())?
        .trim();
    if raw.starts_with('\'') && raw.ends_with('\'') && raw.len() >= 2 {
        Ok(format!("'{new_inner}'"))
    } else if raw.starts_with('`') && raw.ends_with('`') && raw.len() >= 2 {
        Ok(format!("`{new_inner}`"))
    } else if raw.starts_with('"') && raw.ends_with('"') && raw.len() >= 2 {
        Ok(format!("\"{new_inner}\""))
    } else {
        Err("target value is not a simple quoted string literal".to_string())
    }
}

/// Find a key in a Python `dictionary` or JS/TS `object` literal, returning
/// `(pair_or_shorthand_node, Option<value_node>)`.
fn find_map_pair<'a>(
    map: Node<'a>,
    source: &'a str,
    key: &str,
) -> Option<(Node<'a>, Option<Node<'a>>)> {
    let bytes = source.as_bytes();
    for prop in non_comment_named_children(map) {
        match prop.kind() {
            "pair" if pair_key_name(prop, source) == Some(key) => {
                return Some((prop, prop.child_by_field_name("value")));
            }
            "shorthand_property_identifier" if prop.utf8_text(bytes).ok() == Some(key) => {
                return Some((prop, None));
            }
            _ => {}
        }
    }
    None
}

/// Locate a named top-level argument inside a Python call (`keyword_argument`
/// or inline `**{...}` dict splat) or JS/TS call (first-arg `object` literal).
/// Returns `(container_node, entry_node, Option<value_node>)`.
fn find_call_named_arg<'a>(
    source: &'a str,
    call: Node<'a>,
    language: Language,
    key: &str,
) -> Option<(Node<'a>, Node<'a>, Option<Node<'a>>)> {
    let args = call.child_by_field_name("arguments")?;
    let bytes = source.as_bytes();

    match language {
        Language::Python => {
            for child in non_comment_named_children(args) {
                match child.kind() {
                    "keyword_argument" => {
                        let name = child.child_by_field_name("name")?;
                        if name.utf8_text(bytes).ok() == Some(key) {
                            return Some((args, child, child.child_by_field_name("value")));
                        }
                    }
                    "dictionary_splat" => {
                        if let Some(dict) = non_comment_named_children(child)
                            .into_iter()
                            .find(|n| n.kind() == "dictionary")
                        {
                            if let Some((pair, val)) = find_map_pair(dict, source, key) {
                                return Some((dict, pair, val));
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
            let first_arg = unwrap_ts_wrappers(first_arg);
            if first_arg.kind() != "object" {
                return None;
            }
            let (entry, val) = find_map_pair(first_arg, source, key)?;
            Some((first_arg, entry, val))
        }
        Language::Markdown => None,
    }
}

/// Resolve the inline argument container for inserting a new named argument into
/// a call: returns `(container_node, is_map_container)`.
/// Rejects calls with opaque `*args` / `**kwargs` / `...spread` or non-object
/// JS/TS payloads.
fn resolve_call_insert_container(
    call: Node<'_>,
    language: Language,
) -> Result<(Node<'_>, bool), String> {
    let args = call
        .child_by_field_name("arguments")
        .ok_or_else(|| "call missing arguments node".to_string())?;
    let children = non_comment_named_children(args);
    if children.is_empty() {
        return Err("call has empty arguments; skipping for safety".to_string());
    }

    match language {
        Language::Python => {
            // Special case: single `**{...}` inline dict splat.
            if children.len() == 1 && children[0].kind() == "dictionary_splat" {
                let inner = non_comment_named_children(children[0]);
                if let Some(dict) = inner.first().copied().filter(|n| n.kind() == "dictionary") {
                    if non_comment_named_children(dict)
                        .iter()
                        .any(|c| c.kind() == "dictionary_splat")
                    {
                        return Err("inline dict contains opaque splat; skipping".to_string());
                    }
                    return Ok((dict, true));
                }
                return Err("opaque **kwargs splat; skipping for safety".to_string());
            }

            if children
                .iter()
                .any(|c| matches!(c.kind(), "dictionary_splat" | "list_splat"))
            {
                return Err("call contains splat argument; skipping for safety".to_string());
            }
            Ok((args, false))
        }
        Language::Typescript | Language::Javascript => {
            let first_arg = unwrap_ts_wrappers(children[0]);
            if first_arg.kind() != "object" {
                return Err(
                    "first argument is not an inline object literal; skipping for safety"
                        .to_string(),
                );
            }
            let props = non_comment_named_children(first_arg);
            if props.iter().any(|p| p.kind() == "spread_element") {
                return Err("object literal contains spread element; skipping".to_string());
            }
            Ok((first_arg, true))
        }
        Language::Markdown => Err("unsupported language".to_string()),
    }
}

/// Returns `true` if `tail` (single line fragment up to `\n`) contains a `,`
/// before any comment marker.
fn line_tail_has_comma_before_comment(tail: &str, language: Language) -> bool {
    let code_part = match language {
        Language::Python => tail.split('#').next().unwrap_or(tail),
        Language::Typescript | Language::Javascript => {
            let no_line = tail.split("//").next().unwrap_or(tail);
            no_line.split("/*").next().unwrap_or(no_line)
        }
        Language::Markdown => tail,
    };
    code_part.contains(',')
}

/// Insert `entry_text` at the end of a `dictionary`, `object`, or Python
/// `argument_list` container, cleanly preserving single-line vs multi-line
/// layout, indentation, and trailing comma style.
fn insert_entry_at_container_end(
    source: &str,
    container: Node<'_>,
    language: Language,
    entry_text: &str,
    rule_id: &str,
    description: String,
) -> Result<TextEdit, String> {
    let bytes = source.as_bytes();
    if container.end_byte() < 2 || container.end_byte() > bytes.len() {
        return Err("invalid container span".to_string());
    }
    let close_pos = container.end_byte() - 1;
    let children = non_comment_named_children(container);

    let Some(last) = children.last().copied() else {
        // Empty container `{}` or `()`.
        let replacement = if language == Language::Python {
            entry_text.to_string()
        } else {
            format!(" {entry_text} ")
        };
        return Ok(TextEdit {
            start: close_pos,
            end: close_pos,
            replacement,
            rule_id: rule_id.to_string(),
            description,
        });
    };

    let between = &source[last.end_byte()..close_pos];
    if let Some(rel_nl) = between.find('\n') {
        let after_nl = last.end_byte() + rel_nl + 1;
        let nl = line_ending_at(source, last.end_byte());
        let same_line_tail = &source[last.end_byte()..after_nl];

        let last_line_start = line_start_byte(source, last.start_byte());
        let container_line_start = line_start_byte(source, container.start_byte());
        let indent = if last_line_start == container_line_start {
            let step = if language == Language::Python {
                "    "
            } else {
                "  "
            };
            format!("{}{step}", line_indent_at(source, container.start_byte()))
        } else {
            line_indent_at(source, last.start_byte()).to_string()
        };

        if line_tail_has_comma_before_comment(same_line_tail, language) {
            Ok(TextEdit {
                start: after_nl,
                end: after_nl,
                replacement: format!("{indent}{entry_text},{nl}"),
                rule_id: rule_id.to_string(),
                description,
            })
        } else {
            Ok(TextEdit {
                start: last.end_byte(),
                end: after_nl,
                replacement: format!(",{same_line_tail}{indent}{entry_text}{nl}"),
                rule_id: rule_id.to_string(),
                description,
            })
        }
    } else if let Some(rel_comma) = between.find(',') {
        let after_comma = last.end_byte() + rel_comma + 1;
        Ok(TextEdit {
            start: after_comma,
            end: after_comma,
            replacement: format!(" {entry_text},"),
            rule_id: rule_id.to_string(),
            description,
        })
    } else {
        Ok(TextEdit {
            start: last.end_byte(),
            end: last.end_byte(),
            replacement: format!(", {entry_text}"),
            rule_id: rule_id.to_string(),
            description,
        })
    }
}

/// Insert `entry_text` directly after `sibling` (and before `next_sibling`).
fn insert_entry_after_sibling(
    source: &str,
    sibling: Node<'_>,
    next_sibling: Node<'_>,
    entry_text: &str,
    rule_id: &str,
    description: String,
) -> Result<TextEdit, String> {
    let between = &source[sibling.end_byte()..next_sibling.start_byte()];
    if let Some(rel_nl) = between.find('\n') {
        let after_nl = sibling.end_byte() + rel_nl + 1;
        let nl = line_ending_at(source, sibling.end_byte());
        let indent = line_indent_at(source, next_sibling.start_byte());
        Ok(TextEdit {
            start: after_nl,
            end: after_nl,
            replacement: format!("{indent}{entry_text},{nl}"),
            rule_id: rule_id.to_string(),
            description,
        })
    } else if let Some(rel_comma) = between.find(',') {
        let after_comma = sibling.end_byte() + rel_comma + 1;
        let replacement = if source.as_bytes().get(after_comma) == Some(&b' ') {
            format!(" {entry_text},")
        } else {
            format!(" {entry_text}, ")
        };
        Ok(TextEdit {
            start: after_comma,
            end: after_comma,
            replacement,
            rule_id: rule_id.to_string(),
            description,
        })
    } else {
        Err("could not locate comma separator after sibling argument".to_string())
    }
}

/// Insert `entry_text` directly before `sibling`.
fn insert_entry_before_sibling(
    source: &str,
    sibling: Node<'_>,
    entry_text: &str,
    rule_id: &str,
    description: String,
) -> TextEdit {
    let line_start = line_start_byte(source, sibling.start_byte());
    let only_ws_before = source.as_bytes()[line_start..sibling.start_byte()]
        .iter()
        .all(|&b| matches!(b, b' ' | b'\t'));

    if only_ws_before {
        let indent = line_indent_at(source, sibling.start_byte());
        let nl = line_ending_at(source, line_start);
        TextEdit {
            start: line_start,
            end: line_start,
            replacement: format!("{indent}{entry_text},{nl}"),
            rule_id: rule_id.to_string(),
            description,
        }
    } else {
        TextEdit {
            start: sibling.start_byte(),
            end: sibling.start_byte(),
            replacement: format!("{entry_text}, "),
            rule_id: rule_id.to_string(),
            description,
        }
    }
}

// ---------------------------------------------------------------------------
// Autofixer 5: cache-anthropic-ttl-order-invalid
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
enum FixBreakpointTtl<'a> {
    OneHour,
    FiveMinExplicit(Node<'a>),
    OmittedTtl(Node<'a>),
    Unknown,
}

#[derive(Debug, Clone, Copy)]
struct FixBreakpointEntry<'a> {
    section_rank: u8,
    start_byte: usize,
    ttl: FixBreakpointTtl<'a>,
}

fn ttl_section_rank(key: &str) -> Option<u8> {
    match key {
        "tools" => Some(0),
        "system" => Some(1),
        "messages" => Some(2),
        _ => None,
    }
}

fn inspect_fix_cache_control_ttl<'a>(
    val_node: Node<'a>,
    source: &'a str,
    language: Language,
) -> FixBreakpointTtl<'a> {
    let inner = unwrap_ts_wrappers(val_node);
    let is_map = match language {
        Language::Python => inner.kind() == "dictionary",
        Language::Typescript | Language::Javascript => inner.kind() == "object",
        Language::Markdown => false,
    };
    if !is_map || inner.has_error() {
        return FixBreakpointTtl::Unknown;
    }

    match find_map_pair(inner, source, "ttl") {
        None => FixBreakpointTtl::OmittedTtl(inner),
        Some((_, None)) => FixBreakpointTtl::Unknown,
        Some((_, Some(ttl_val))) => {
            let Some(text) = plain_simple_string_value(ttl_val, source, language) else {
                return FixBreakpointTtl::Unknown;
            };
            if text.eq_ignore_ascii_case("1h") {
                FixBreakpointTtl::OneHour
            } else if text.eq_ignore_ascii_case("5m") {
                FixBreakpointTtl::FiveMinExplicit(unwrap_ts_wrappers(ttl_val))
            } else {
                FixBreakpointTtl::Unknown
            }
        }
    }
}

fn collect_fix_ttl_breakpoints<'a>(
    root: Node<'a>,
    source: &'a str,
    language: Language,
    out: &mut Vec<FixBreakpointEntry<'a>>,
) {
    let bytes = source.as_bytes();
    let mut stack = vec![(root, 3u8)];

    while let Some((node, section)) = stack.pop() {
        let mut next_section = section;
        let mut matched_cc = false;

        match node.kind() {
            "pair" => {
                if let Some(key) = pair_key_name(node, source) {
                    if key == "cache_control" {
                        let ttl = node
                            .child_by_field_name("value")
                            .map_or(FixBreakpointTtl::Unknown, |v| {
                                inspect_fix_cache_control_ttl(v, source, language)
                            });
                        out.push(FixBreakpointEntry {
                            section_rank: section,
                            start_byte: node.start_byte(),
                            ttl,
                        });
                        matched_cc = true;
                    } else if section == 3 {
                        if let Some(rank) = ttl_section_rank(key) {
                            next_section = rank;
                        }
                    }
                }
            }
            "keyword_argument" if language == Language::Python => {
                if let Some(name) = node
                    .child_by_field_name("name")
                    .and_then(|n| n.utf8_text(bytes).ok())
                    .map(str::trim)
                {
                    if name == "cache_control" {
                        let ttl = node
                            .child_by_field_name("value")
                            .map_or(FixBreakpointTtl::Unknown, |v| {
                                inspect_fix_cache_control_ttl(v, source, language)
                            });
                        out.push(FixBreakpointEntry {
                            section_rank: section,
                            start_byte: node.start_byte(),
                            ttl,
                        });
                        matched_cc = true;
                    } else if section == 3 {
                        if let Some(rank) = ttl_section_rank(name) {
                            next_section = rank;
                        }
                    }
                }
            }
            _ => {}
        }

        if !matched_cc {
            let children = non_comment_named_children(node);
            for child in children.into_iter().rev() {
                stack.push((child, next_section));
            }
        }
    }
}

/// Format `"ttl": "1h"` / `'ttl': '1h'` / `ttl: "1h"` / `ttl: '1h'` matching
/// the quote style and key syntax of existing properties in `map`.
fn format_ttl_1h_property(map: Node<'_>, source: &str, language: Language) -> String {
    let bytes = source.as_bytes();
    let mut key_quote = '"';
    let mut val_quote = '"';
    let mut quote_key = language == Language::Python;

    for prop in non_comment_named_children(map) {
        if prop.kind() != "pair" {
            continue;
        }
        if let Some(k) = prop.child_by_field_name("key") {
            let raw_k = k.utf8_text(bytes).unwrap_or("").trim();
            if language == Language::Python || k.kind() == "string" {
                quote_key = true;
                if raw_k.starts_with('\'') {
                    key_quote = '\'';
                }
            } else {
                quote_key = false;
            }
        }
        if let Some(v) = prop.child_by_field_name("value") {
            let raw_v = v.utf8_text(bytes).unwrap_or("").trim();
            if raw_v.starts_with('\'') {
                val_quote = '\'';
            }
        }
        break;
    }

    if quote_key {
        format!("{key_quote}ttl{key_quote}: {val_quote}1h{val_quote}")
    } else {
        format!("ttl: {val_quote}1h{val_quote}")
    }
}

fn plan_anthropic_ttl_order_fix<'a>(
    source: &'a str,
    language: Language,
    finding: &Finding,
    calls: &[CallNode<'a>],
    handled: &mut HashSet<(&'static str, usize, usize)>,
) -> Result<Vec<TextEdit>, String> {
    let bytes = source.as_bytes();
    let call = calls
        .iter()
        .find(|c| {
            c.start_line == finding.line
                && is_anthropic_messages_call(c.callee, c.node.utf8_text(bytes).unwrap_or(""))
                && !handled.contains(&(
                    RULE_ANTHROPIC_TTL_ORDER,
                    c.node.start_byte(),
                    c.node.end_byte(),
                ))
        })
        .ok_or_else(|| "could not locate Anthropic messages call node in AST".to_string())?;

    let args = call
        .node
        .child_by_field_name("arguments")
        .ok_or_else(|| "Anthropic call missing arguments node".to_string())?;

    let mut entries = Vec::new();
    collect_fix_ttl_breakpoints(args, source, language, &mut entries);
    entries.sort_by_key(|e| (e.section_rank, e.start_byte));

    let Some(last_1h_idx) = entries
        .iter()
        .rposition(|e| matches!(e.ttl, FixBreakpointTtl::OneHour))
    else {
        return Err("no literal \"1h\" cache_control breakpoint found".to_string());
    };

    let mut edits = Vec::new();
    for entry in &entries[..last_1h_idx] {
        match entry.ttl {
            FixBreakpointTtl::OneHour => {}
            FixBreakpointTtl::FiveMinExplicit(val_node) => {
                let replacement = replace_string_preserving_quotes(source, val_node, "1h")?;
                edits.push(TextEdit {
                    start: val_node.start_byte(),
                    end: val_node.end_byte(),
                    replacement,
                    rule_id: RULE_ANTHROPIC_TTL_ORDER.to_string(),
                    description: "promote earlier cache_control ttl from 5m to 1h".to_string(),
                });
            }
            FixBreakpointTtl::OmittedTtl(map_node) => {
                let prop = format_ttl_1h_property(map_node, source, language);
                edits.push(insert_entry_at_container_end(
                    source,
                    map_node,
                    language,
                    &prop,
                    RULE_ANTHROPIC_TTL_ORDER,
                    "promote earlier cache_control breakpoint to ttl \"1h\"".to_string(),
                )?);
            }
            FixBreakpointTtl::Unknown => {
                return Err(
                    "earlier cache_control uses non-literal value or dynamic ttl; skipping for safety"
                        .to_string(),
                );
            }
        }
    }

    if edits.is_empty() {
        return Err("no earlier shorter-TTL breakpoints required promotion".to_string());
    }

    handled.insert((
        RULE_ANTHROPIC_TTL_ORDER,
        call.node.start_byte(),
        call.node.end_byte(),
    ));
    Ok(edits)
}

// ---------------------------------------------------------------------------
// Autofixer 6: cache-anthropic-tools-not-cached
// ---------------------------------------------------------------------------

fn plan_anthropic_inline_tools_cache_edit(
    source: &str,
    call: Node<'_>,
    language: Language,
    rule_id: &str,
) -> Result<TextEdit, String> {
    let tools_node = find_tools_value_node(source, call, language)
        .ok_or_else(|| "could not locate `tools` argument in Anthropic call".to_string())?;
    let tools_val = unwrap_ts_wrappers(tools_node);

    let is_inline_array = match language {
        Language::Python => tools_val.kind() == "list",
        Language::Typescript | Language::Javascript => tools_val.kind() == "array",
        Language::Markdown => false,
    };
    if !is_inline_array {
        return Err(
            "`tools` is not an inline array literal; skipping for manual review".to_string(),
        );
    }

    let elems = non_comment_named_children(tools_val);
    let last_raw = elems
        .last()
        .copied()
        .ok_or_else(|| "`tools` array literal is empty; skipping".to_string())?;
    let last_elem = unwrap_ts_wrappers(last_raw);

    let is_inline_map = match language {
        Language::Python => last_elem.kind() == "dictionary",
        Language::Typescript | Language::Javascript => last_elem.kind() == "object",
        Language::Markdown => false,
    };
    if !is_inline_map {
        return Err(
            "last element of `tools` is not an inline dict/object literal; skipping for manual review"
                .to_string(),
        );
    }

    if find_map_pair(last_elem, source, "cache_control").is_some() {
        return Err("last tool already defines cache_control".to_string());
    }

    let prop_text = match language {
        Language::Python => r#""cache_control": {"type": "ephemeral"}"#,
        Language::Typescript | Language::Javascript => r#"cache_control: { type: "ephemeral" }"#,
        Language::Markdown => return Err("unsupported language".to_string()),
    };

    insert_entry_at_container_end(
        source,
        last_elem,
        language,
        prop_text,
        rule_id,
        "add ephemeral cache_control breakpoint to last tool definition".to_string(),
    )
}

fn plan_anthropic_tools_not_cached_fix<'a>(
    source: &'a str,
    language: Language,
    finding: &Finding,
    calls: &[CallNode<'a>],
    handled: &mut HashSet<(&'static str, usize, usize)>,
) -> Result<TextEdit, String> {
    let call = calls
        .iter()
        .find(|c| {
            c.start_line == finding.line
                && (c.callee.ends_with("messages.create") || c.callee.ends_with("messages.stream"))
                && !handled.contains(&(
                    RULE_ANTHROPIC_TOOLS_NOT_CACHED,
                    c.node.start_byte(),
                    c.node.end_byte(),
                ))
        })
        .ok_or_else(|| "could not locate Anthropic messages call node in AST".to_string())?;

    let edit = plan_anthropic_inline_tools_cache_edit(
        source,
        call.node,
        language,
        RULE_ANTHROPIC_TOOLS_NOT_CACHED,
    )?;

    handled.insert((
        RULE_ANTHROPIC_TOOLS_NOT_CACHED,
        call.node.start_byte(),
        call.node.end_byte(),
    ));
    Ok(edit)
}

// ---------------------------------------------------------------------------
// Autofixer 7: cache-anthropic-prompt-cache-missing
// ---------------------------------------------------------------------------

fn is_plain_python_string_node(node: Node<'_>, source: &str) -> bool {
    if node.has_error() {
        return false;
    }
    match node.kind() {
        "string" => {
            if has_descendant_kind(node, "interpolation") {
                return false;
            }
            let Ok(raw) = node.utf8_text(source.as_bytes()) else {
                return false;
            };
            let trimmed = raw.trim();
            // Reject f-strings (`f`, `F`, `rf`, `fr`) and byte literals (`b`, `B`).
            let mut s = trimmed;
            for _ in 0..2 {
                let Some(first) = s.as_bytes().first().copied() else {
                    return false;
                };
                if matches!(first, b'"' | b'\'') {
                    return true;
                }
                if matches!(first, b'r' | b'R' | b'u' | b'U') {
                    s = &s[1..];
                } else {
                    return false;
                }
            }
            matches!(s.as_bytes().first(), Some(b'"' | b'\''))
        }
        "concatenated_string" => {
            let parts = non_comment_named_children(node);
            !parts.is_empty()
                && parts
                    .into_iter()
                    .all(|p| is_plain_python_string_node(p, source))
        }
        "parenthesized_expression" => {
            let inner = non_comment_named_children(node);
            inner.len() == 1 && is_plain_python_string_node(inner[0], source)
        }
        _ => false,
    }
}

fn is_plain_non_interpolated_string_literal(
    node: Node<'_>,
    source: &str,
    language: Language,
) -> bool {
    if node.has_error() {
        return false;
    }
    match language {
        Language::Python => is_plain_python_string_node(node, source),
        Language::Typescript | Language::Javascript => match node.kind() {
            "string" => true,
            "template_string" => !has_descendant_kind(node, "template_substitution"),
            _ => false,
        },
        Language::Markdown => false,
    }
}

fn plan_anthropic_inline_system_cache_edit(
    source: &str,
    call: Node<'_>,
    language: Language,
    rule_id: &str,
) -> Result<TextEdit, String> {
    let Some((_, _, Some(sys_val))) = find_call_named_arg(source, call, language, "system") else {
        return Err("could not locate inline `system` argument in Anthropic call".to_string());
    };

    let wrappable = is_plain_non_interpolated_string_literal(sys_val, source, language)
        || (sys_val.kind() == "identifier" && is_fixed_text(sys_val, source, language));
    if !wrappable {
        return Err(
            "`system` is not a plain non-interpolated string literal; skipping for manual review"
                .to_string(),
        );
    }

    let orig = sys_val
        .utf8_text(source.as_bytes())
        .map_err(|_| "non-UTF-8 system literal".to_string())?;
    let replacement = match language {
        Language::Python => {
            format!(
                r#"[{{"type": "text", "text": {orig}, "cache_control": {{"type": "ephemeral"}}}}]"#
            )
        }
        Language::Typescript | Language::Javascript => {
            format!(r#"[{{ type: "text", text: {orig}, cache_control: {{ type: "ephemeral" }} }}]"#)
        }
        Language::Markdown => return Err("unsupported language".to_string()),
    };

    Ok(TextEdit {
        start: sys_val.start_byte(),
        end: sys_val.end_byte(),
        replacement,
        rule_id: rule_id.to_string(),
        description: "wrap static system prompt literal in cached content block".to_string(),
    })
}

fn plan_anthropic_prompt_cache_missing_fix<'a>(
    source: &'a str,
    language: Language,
    finding: &Finding,
    calls: &[CallNode<'a>],
    handled: &mut HashSet<(&'static str, usize, usize)>,
    existing_edits: &[TextEdit],
) -> Result<Option<TextEdit>, String> {
    let call = calls
        .iter()
        .find(|c| {
            c.start_line == finding.line
                && (c.callee.ends_with("messages.create") || c.callee.ends_with("messages.stream"))
                && !handled.contains(&(
                    RULE_ANTHROPIC_PROMPT_CACHE_MISSING,
                    c.node.start_byte(),
                    c.node.end_byte(),
                ))
        })
        .ok_or_else(|| "could not locate Anthropic messages call node in AST".to_string())?;

    if let Some((_, _, Some(sys_val))) = find_call_named_arg(source, call.node, language, "system")
    {
        if edits_already_cover_span(existing_edits, sys_val.start_byte(), sys_val.end_byte()) {
            handled.insert((
                RULE_ANTHROPIC_PROMPT_CACHE_MISSING,
                call.node.start_byte(),
                call.node.end_byte(),
            ));
            return Ok(None);
        }
    }

    let edit = plan_anthropic_inline_system_cache_edit(
        source,
        call.node,
        language,
        RULE_ANTHROPIC_PROMPT_CACHE_MISSING,
    )?;

    handled.insert((
        RULE_ANTHROPIC_PROMPT_CACHE_MISSING,
        call.node.start_byte(),
        call.node.end_byte(),
    ));

    Ok(Some(edit))
}

// ---------------------------------------------------------------------------
// Autofixer 8: openai-responses-store-default-true
// ---------------------------------------------------------------------------

fn plan_openai_responses_store_fix<'a>(
    source: &'a str,
    language: Language,
    finding: &Finding,
    calls: &[CallNode<'a>],
    handled: &mut HashSet<(&'static str, usize, usize)>,
) -> Result<TextEdit, String> {
    let call = calls
        .iter()
        .find(|c| {
            c.start_line == finding.line
                && c.callee.ends_with("responses.create")
                && !handled.contains(&(
                    RULE_OPENAI_RESPONSES_STORE_DEFAULT,
                    c.node.start_byte(),
                    c.node.end_byte(),
                ))
        })
        .ok_or_else(|| "could not locate OpenAI responses.create call node in AST".to_string())?;

    // Guard: never alter calls resuming a thread via `previous_response_id`.
    if let Some((_, _, prev_val_opt)) =
        find_call_named_arg(source, call.node, language, "previous_response_id")
    {
        let is_null = prev_val_opt.is_some_and(|v| is_nullish_literal(v, source, language));
        if !is_null {
            return Err("call specifies previous_response_id; skipping".to_string());
        }
    }

    let edit = if let Some((_, _, store_val_opt)) =
        find_call_named_arg(source, call.node, language, "store")
    {
        let Some(store_val) = store_val_opt else {
            return Err("shorthand `store` property is dynamic; skipping".to_string());
        };
        let inner = unwrap_ts_wrappers(store_val);
        let raw = inner.utf8_text(source.as_bytes()).unwrap_or("").trim();
        let is_true = match language {
            Language::Python => inner.kind() == "true" || raw == "True",
            Language::Typescript | Language::Javascript => inner.kind() == "true" || raw == "true",
            Language::Markdown => false,
        };
        if !is_true {
            return Err("`store` is not literal true; skipping for safety".to_string());
        }
        let replacement = if language == Language::Python {
            "False".to_string()
        } else {
            "false".to_string()
        };
        TextEdit {
            start: inner.start_byte(),
            end: inner.end_byte(),
            replacement,
            rule_id: RULE_OPENAI_RESPONSES_STORE_DEFAULT.to_string(),
            description: "set `store` to false on stateless responses.create() call".to_string(),
        }
    } else {
        let (container, is_map) = resolve_call_insert_container(call.node, language)?;
        let entry_text = match (language, is_map) {
            (Language::Python, false) => "store=False",
            (Language::Python, true) => "\"store\": False",
            (Language::Typescript | Language::Javascript, _) => "store: false",
            (Language::Markdown, _) => return Err("unsupported language".to_string()),
        };
        insert_entry_at_container_end(
            source,
            container,
            language,
            entry_text,
            RULE_OPENAI_RESPONSES_STORE_DEFAULT,
            "add `store` false to stateless responses.create() call".to_string(),
        )?
    };

    handled.insert((
        RULE_OPENAI_RESPONSES_STORE_DEFAULT,
        call.node.start_byte(),
        call.node.end_byte(),
    ));
    Ok(edit)
}

// ---------------------------------------------------------------------------
// Autofixer 9: model-reasoning-effort-default-high
// ---------------------------------------------------------------------------

fn is_default_high_reasoning_model_id(model: &str) -> bool {
    model == "o1"
        || model.starts_with("o1-")
        || model == "o3"
        || model.starts_with("o3-")
        || model == "o4-mini"
        || model.starts_with("o4-mini-")
}

fn plan_model_reasoning_effort_fix<'a>(
    source: &'a str,
    language: Language,
    finding: &Finding,
    calls: &[CallNode<'a>],
    handled: &mut HashSet<(&'static str, usize, usize)>,
) -> Result<TextEdit, String> {
    let call = calls
        .iter()
        .find(|c| {
            c.start_line == finding.line
                && is_llm_create_callee(c.callee)
                && !handled.contains(&(
                    RULE_MODEL_REASONING_EFFORT_HIGH,
                    c.node.start_byte(),
                    c.node.end_byte(),
                ))
        })
        .ok_or_else(|| "could not locate LLM call node for reasoning effort fix".to_string())?;

    // Case 1: explicit `reasoning_effort="high"` / `reasoning_effort: "high"`
    if let Some((_, _, eff_val_opt)) =
        find_call_named_arg(source, call.node, language, "reasoning_effort")
    {
        let Some(eff_val) = eff_val_opt else {
            return Err("dynamic shorthand `reasoning_effort`; skipping".to_string());
        };
        let inner = unwrap_ts_wrappers(eff_val);
        let Some(val_str) = plain_simple_string_value(inner, source, language) else {
            return Err("non-literal `reasoning_effort` value; skipping".to_string());
        };
        if !val_str.eq_ignore_ascii_case("high") {
            return Err("`reasoning_effort` is not \"high\"".to_string());
        }
        let replacement = replace_string_preserving_quotes(source, inner, "medium")?;
        handled.insert((
            RULE_MODEL_REASONING_EFFORT_HIGH,
            call.node.start_byte(),
            call.node.end_byte(),
        ));
        return Ok(TextEdit {
            start: inner.start_byte(),
            end: inner.end_byte(),
            replacement,
            rule_id: RULE_MODEL_REASONING_EFFORT_HIGH.to_string(),
            description: "lower reasoning_effort from high to medium".to_string(),
        });
    }

    // Case 2: Responses API `reasoning={"effort": "high"}` / `reasoning: { effort: "high" }`
    if let Some((_, _, reasoning_val_opt)) =
        find_call_named_arg(source, call.node, language, "reasoning")
    {
        let Some(reasoning_val) = reasoning_val_opt else {
            return Err("dynamic shorthand `reasoning`; skipping".to_string());
        };
        let map_node = unwrap_ts_wrappers(reasoning_val);
        let is_map = match language {
            Language::Python => map_node.kind() == "dictionary",
            Language::Typescript | Language::Javascript => map_node.kind() == "object",
            Language::Markdown => false,
        };
        if !is_map {
            return Err("non-literal `reasoning` argument; skipping for safety".to_string());
        }

        let edit = match find_map_pair(map_node, source, "effort") {
            Some((_, Some(eff_val))) => {
                let inner = unwrap_ts_wrappers(eff_val);
                let Some(val_str) = plain_simple_string_value(inner, source, language) else {
                    return Err("non-literal `reasoning.effort` value; skipping".to_string());
                };
                if !val_str.eq_ignore_ascii_case("high") {
                    return Err("`reasoning.effort` is not \"high\"".to_string());
                }
                let replacement = replace_string_preserving_quotes(source, inner, "medium")?;
                TextEdit {
                    start: inner.start_byte(),
                    end: inner.end_byte(),
                    replacement,
                    rule_id: RULE_MODEL_REASONING_EFFORT_HIGH.to_string(),
                    description: "lower reasoning.effort from high to medium".to_string(),
                }
            }
            Some((_, None)) => {
                return Err("dynamic shorthand `effort` in reasoning; skipping".to_string());
            }
            None => {
                let prop_text = match language {
                    Language::Python => r#""effort": "medium""#,
                    Language::Typescript | Language::Javascript => r#"effort: "medium""#,
                    Language::Markdown => return Err("unsupported language".to_string()),
                };
                insert_entry_at_container_end(
                    source,
                    map_node,
                    language,
                    prop_text,
                    RULE_MODEL_REASONING_EFFORT_HIGH,
                    "set reasoning.effort to medium".to_string(),
                )?
            }
        };

        handled.insert((
            RULE_MODEL_REASONING_EFFORT_HIGH,
            call.node.start_byte(),
            call.node.end_byte(),
        ));
        return Ok(edit);
    }

    // Case 3: Omitted effort on `o1`/`o3`/`o4-mini` -> insert right after `model`.
    let Some((container, model_entry, Some(model_val))) =
        find_call_named_arg(source, call.node, language, "model")
    else {
        return Err(
            "could not locate inline `model` argument to anchor reasoning_effort".to_string(),
        );
    };
    let Some(model_id) = plain_simple_string_value(model_val, source, language) else {
        return Err("non-literal `model` argument; skipping for safety".to_string());
    };
    if !is_default_high_reasoning_model_id(model_id) {
        return Err(format!(
            "model `{model_id}` does not default to high reasoning effort"
        ));
    }

    let (_, is_map) = resolve_call_insert_container(call.node, language)?;
    let is_responses = call.callee.ends_with("responses.create");
    let (entry_text, desc) = match (is_responses, language, is_map) {
        (true, Language::Python, false) => (
            r#"reasoning={"effort": "medium"}"#,
            "add reasoning={\"effort\": \"medium\"}",
        ),
        (true, Language::Python, true) => (
            r#""reasoning": {"effort": "medium"}"#,
            "add \"reasoning\": {\"effort\": \"medium\"}",
        ),
        (true, Language::Typescript | Language::Javascript, _) => (
            r#"reasoning: { effort: "medium" }"#,
            "add reasoning: { effort: \"medium\" }",
        ),
        (false, Language::Python, false) => (
            r#"reasoning_effort="medium""#,
            "add reasoning_effort=\"medium\"",
        ),
        (false, Language::Python, true) => (
            r#""reasoning_effort": "medium""#,
            "add \"reasoning_effort\": \"medium\"",
        ),
        (false, Language::Typescript | Language::Javascript, _) => (
            r#"reasoning_effort: "medium""#,
            "add reasoning_effort: \"medium\"",
        ),
        (_, Language::Markdown, _) => return Err("unsupported language".to_string()),
    };

    let siblings = non_comment_named_children(container);
    let model_idx = siblings
        .iter()
        .position(|s| {
            s.start_byte() == model_entry.start_byte() && s.end_byte() == model_entry.end_byte()
        })
        .ok_or_else(|| "could not locate model entry inside argument container".to_string())?;

    let edit = if model_idx + 1 < siblings.len() {
        insert_entry_after_sibling(
            source,
            model_entry,
            siblings[model_idx + 1],
            entry_text,
            RULE_MODEL_REASONING_EFFORT_HIGH,
            desc.to_string(),
        )?
    } else if model_idx > 0 {
        insert_entry_before_sibling(
            source,
            model_entry,
            entry_text,
            RULE_MODEL_REASONING_EFFORT_HIGH,
            desc.to_string(),
        )
    } else {
        insert_entry_at_container_end(
            source,
            container,
            language,
            entry_text,
            RULE_MODEL_REASONING_EFFORT_HIGH,
            desc.to_string(),
        )?
    };

    handled.insert((
        RULE_MODEL_REASONING_EFFORT_HIGH,
        call.node.start_byte(),
        call.node.end_byte(),
    ));
    Ok(edit)
}

// ---------------------------------------------------------------------------
// Autofixer 10: model-deprecated
// ---------------------------------------------------------------------------

/// The current model to move a retired one to, when changing the name is enough.
#[must_use]
pub fn deprecated_model_replacement(model: &str) -> Option<&'static str> {
    model_retirement(model)
        .filter(|r| r.name_change_only)
        .map(|r| r.replacement)
}

/// Parameters that `model` accepts and its replacement rejects, so that renaming
/// the model alone would swap one failing request for another.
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

/// Why renaming the model in this call would break it even though no single
/// parameter is rejected, or `None` when the rename is enough.
fn rename_blocker(
    source: &str,
    call: CallNode<'_>,
    language: Language,
    replacement: &str,
) -> Option<&'static str> {
    let arg_text = |name: &str| {
        find_call_named_arg(source, call.node, language, name)
            .map(|(_, _, value)| value.map_or("", |v| &source[v.byte_range()]))
    };
    let spreads_arguments = call
        .node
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
        return Some("this call takes some arguments from another object, so its parameters cannot be checked");
    }
    if !replacement.starts_with("gpt-") {
        return None;
    }
    // https://developers.openai.com/api/docs/guides/migrate-to-responses: from
    // GPT-5.4 on, Chat Completions takes tools only with reasoning effort
    // `none`, which some of the replacements reject.
    let builds_chat_model = ["ChatOpenAI", "openai.chat"]
        .iter()
        .any(|suffix| call.callee.ends_with(suffix));
    let sends_chat_request = call.callee.contains("ompletion");
    if (sends_chat_request && (arg_text("tools").is_some() || arg_text("functions").is_some()))
        || (builds_chat_model && source.contains("tools"))
    {
        return Some(
            "current OpenAI models limit tool calls on Chat Completions; move the call to the Responses API",
        );
    }
    let effort = arg_text("reasoning_effort").or_else(|| arg_text("reasoning"));
    if effort.is_some_and(|e| e.contains("none") || e.contains("minimal")) {
        return Some("this call sets a reasoning effort that some current OpenAI models reject");
    }
    None
}

fn find_deprecated_model_value_node<'a>(
    source: &'a str,
    call: CallNode<'a>,
    language: Language,
) -> Option<Node<'a>> {
    if let Some((_, _, Some(val))) = find_call_named_arg(source, call.node, language, "model") {
        return Some(val);
    }
    for name in ["model_name", "modelName"] {
        if let Some((_, _, Some(val))) = find_call_named_arg(source, call.node, language, name) {
            return Some(val);
        }
    }
    if is_model_positional_callee(call.callee) {
        let args = call.node.child_by_field_name("arguments")?;
        let first = non_comment_named_children(args).into_iter().next()?;
        if !matches!(
            first.kind(),
            "keyword_argument" | "dictionary_splat" | "list_splat" | "object"
        ) {
            return Some(first);
        }
    }
    None
}

fn plan_model_deprecated_fix<'a>(
    source: &'a str,
    language: Language,
    finding: &Finding,
    calls: &[CallNode<'a>],
    handled: &mut HashSet<(&'static str, usize, usize)>,
) -> Result<TextEdit, String> {
    let call = calls
        .iter()
        .find(|c| {
            c.start_line == finding.line
                && is_model_selecting_callee(c.callee)
                && !handled.contains(&(
                    RULE_MODEL_DEPRECATED,
                    c.node.start_byte(),
                    c.node.end_byte(),
                ))
        })
        .or_else(|| {
            calls.iter().find(|c| {
                c.start_line <= finding.line
                    && finding.line <= c.callee_end_line
                    && is_model_selecting_callee(c.callee)
                    && !handled.contains(&(
                        RULE_MODEL_DEPRECATED,
                        c.node.start_byte(),
                        c.node.end_byte(),
                    ))
            })
        })
        .ok_or_else(|| "could not locate LLM call node for model-deprecated".to_string())?;

    let val_node = find_deprecated_model_value_node(source, *call, language)
        .ok_or_else(|| "could not locate inline `model` argument in LLM call".to_string())?;
    let inner = unwrap_ts_wrappers(val_node);
    let Some(model_id) = plain_simple_string_value(inner, source, language) else {
        return Err("non-literal `model` argument; skipping for manual review".to_string());
    };
    let Some(target_model) = deprecated_model_replacement(model_id) else {
        return Err(format!(
            "moving off `{model_id}` needs more than a new model name; skipping for manual review"
        ));
    };
    for name in rejected_parameters(model_id, target_model) {
        if find_call_named_arg(source, call.node, language, name).is_some() {
            return Err(format!(
                "this call sets `{name}`, which `{target_model}` may reject; skipping for manual review"
            ));
        }
    }

    if let Some(reason) = rename_blocker(source, *call, language, target_model) {
        return Err(format!("{reason}; skipping for manual review"));
    }

    let replacement = replace_string_preserving_quotes(source, inner, target_model)?;
    handled.insert((
        RULE_MODEL_DEPRECATED,
        call.node.start_byte(),
        call.node.end_byte(),
    ));
    Ok(TextEdit {
        start: inner.start_byte(),
        end: inner.end_byte(),
        replacement,
        rule_id: RULE_MODEL_DEPRECATED.to_string(),
        description: format!("migrate deprecated model `{model_id}` to `{target_model}`"),
    })
}

// ---------------------------------------------------------------------------
// Autofixer 11: lib-anthropic-sdk-no-cache-control
// ---------------------------------------------------------------------------

fn plan_lib_anthropic_sdk_no_cache_control_fix<'a>(
    source: &'a str,
    language: Language,
    finding: &Finding,
    calls: &[CallNode<'a>],
    handled: &mut HashSet<(&'static str, usize, usize)>,
) -> Result<TextEdit, String> {
    let mut anthropic_calls: Vec<&CallNode<'a>> = calls
        .iter()
        .filter(|c| {
            (c.callee.ends_with("messages.create") || c.callee.ends_with("messages.stream"))
                && !handled.contains(&(
                    RULE_LIB_ANTHROPIC_SDK_NO_CACHE_CONTROL,
                    c.node.start_byte(),
                    c.node.end_byte(),
                ))
        })
        .collect();

    if anthropic_calls.is_empty() {
        return Err("could not locate Anthropic messages.create call node in AST".to_string());
    }

    // Prefer the call at finding.line first, then fall back to remaining calls
    // in document order (the rule is file-level and may report a comment/first line).
    anthropic_calls.sort_by_key(|c| {
        let exact = usize::from(c.start_line != finding.line);
        (exact, c.node.start_byte())
    });

    for call in anthropic_calls {
        if let Ok(edit) = plan_anthropic_inline_system_cache_edit(
            source,
            call.node,
            language,
            RULE_LIB_ANTHROPIC_SDK_NO_CACHE_CONTROL,
        ) {
            handled.insert((
                RULE_LIB_ANTHROPIC_SDK_NO_CACHE_CONTROL,
                call.node.start_byte(),
                call.node.end_byte(),
            ));
            return Ok(edit);
        }
        if let Ok(edit) = plan_anthropic_inline_tools_cache_edit(
            source,
            call.node,
            language,
            RULE_LIB_ANTHROPIC_SDK_NO_CACHE_CONTROL,
        ) {
            handled.insert((
                RULE_LIB_ANTHROPIC_SDK_NO_CACHE_CONTROL,
                call.node.start_byte(),
                call.node.end_byte(),
            ));
            return Ok(edit);
        }
    }

    Err(
        "no Anthropic call has an unambiguous inline static `system` string literal or inline `tools` array literal; skipping for manual review"
            .to_string(),
    )
}

// ---------------------------------------------------------------------------
// Autofixer 12: prompt-volatile-in-system-prompt
// ---------------------------------------------------------------------------

fn volatile_interpolated_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)(?:\{|\$\{)[^{}]*?(datetime|utcnow|now\(|\.now\b|today|timestamp|uuid|uuid4|randuuid|random|date\.now|time\.time|toisostring|monotonic|perf_counter|new\s+date)",
        )
        .expect("volatile-interpolated regex is valid")
    })
}

fn volatile_iso_timestamp_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"\d{4}-\d{2}-\d{2}[T ]\d{2}:\d{2}").expect("iso-timestamp regex is valid")
    })
}

fn volatile_uuid_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)\b[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}\b")
            .expect("uuid regex is valid")
    })
}

fn volatile_hex_token_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\b[0-9a-fA-F]{32,}\b").expect("hex-token regex is valid"))
}

fn line_has_volatile_token(line: &str) -> bool {
    volatile_interpolated_regex().is_match(line)
        || volatile_uuid_regex().is_match(line)
        || volatile_iso_timestamp_regex().is_match(line)
        || volatile_hex_token_regex().is_match(line)
}

fn line_has_prompt_context_word(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    lower.contains("system") || lower.contains("prompt") || lower.contains("instruction")
}

/// Split `body` into logical lines on either real newlines (`\r\n`/`\n`) or
/// unescaped `\n` escape sequences, ignoring separators inside `{...}` or
/// `${...}` interpolations.
fn split_logical_lines(body: &str, use_real_newlines: bool, js_template: bool) -> Vec<&str> {
    let bytes = body.as_bytes();
    let len = bytes.len();
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut i = 0usize;
    let mut brace_depth = 0usize;

    while i < len {
        if brace_depth == 0 {
            if js_template && bytes[i] == b'$' && i + 1 < len && bytes[i + 1] == b'{' {
                brace_depth = 1;
                i += 2;
                continue;
            }
            if !js_template && bytes[i] == b'{' {
                if i + 1 < len && bytes[i + 1] == b'{' {
                    i += 2;
                    continue;
                }
                brace_depth = 1;
                i += 1;
                continue;
            }
            if use_real_newlines {
                if bytes[i] == b'\r' && i + 1 < len && bytes[i + 1] == b'\n' {
                    parts.push(&body[start..i]);
                    i += 2;
                    start = i;
                    continue;
                }
                if bytes[i] == b'\n' {
                    parts.push(&body[start..i]);
                    i += 1;
                    start = i;
                    continue;
                }
            } else if bytes[i] == b'\\' && i + 1 < len {
                if bytes[i + 1] == b'n' {
                    parts.push(&body[start..i]);
                    i += 2;
                    start = i;
                    continue;
                }
                // Skip escaped pair (e.g. `\\`, `\"`, `\t`) so `\\n` is NOT split.
                i += 2;
                continue;
            }
        } else {
            if bytes[i] == b'\\' && i + 1 < len {
                i += 2;
                continue;
            }
            if bytes[i] == b'{' {
                brace_depth += 1;
            } else if bytes[i] == b'}' {
                brace_depth = brace_depth.saturating_sub(1);
            }
        }
        i += 1;
    }

    parts.push(&body[start..]);
    parts
}

fn ends_with_odd_backslashes(s: &str) -> bool {
    s.bytes().rev().take_while(|&b| b == b'\\').count() % 2 == 1
}

/// Extract `(static_segment, volatile_line)` iff `lines` has >= 2 non-empty
/// lines and exactly ONE volatile line strictly at the leading or trailing
/// non-empty position.
fn split_static_and_boundary_volatile(
    lines: &[&str],
    join_sep: &str,
) -> Result<(String, String), String> {
    let non_empty: Vec<usize> = lines
        .iter()
        .enumerate()
        .filter(|(_, l)| !l.trim().is_empty())
        .map(|(i, _)| i)
        .collect();
    if non_empty.len() < 2 {
        return Err(
            "system prompt does not have separate static and volatile lines; skipping for manual review"
                .to_string(),
        );
    }

    let volatile_idxs: Vec<usize> = non_empty
        .iter()
        .copied()
        .filter(|&idx| line_has_volatile_token(lines[idx]))
        .collect();
    if volatile_idxs.len() != 1 {
        return Err(
            "system prompt has zero or multiple volatile lines; skipping for manual review"
                .to_string(),
        );
    }

    let v_idx = volatile_idxs[0];
    let first_ne = non_empty[0];
    let last_ne = *non_empty.last().unwrap();

    let static_slice = if v_idx == first_ne {
        let static_start = non_empty[1];
        &lines[static_start..=last_ne]
    } else if v_idx == last_ne {
        let static_end = non_empty[non_empty.len() - 2];
        &lines[first_ne..=static_end]
    } else {
        return Err(
            "volatile token sits mid-prompt rather than on a single leading or trailing line; skipping for manual review"
                .to_string(),
        );
    };

    let static_text = static_slice.join(join_sep);
    let volatile_text = lines[v_idx].trim().to_string();

    if static_text.trim().is_empty() || volatile_text.is_empty() {
        return Err("empty static or volatile segment after split; skipping".to_string());
    }
    if line_has_prompt_context_word(&volatile_text) {
        return Err(
            "volatile line itself contains prompt-context keywords; skipping for manual review"
                .to_string(),
        );
    }
    if ends_with_odd_backslashes(&static_text) || ends_with_odd_backslashes(&volatile_text) {
        return Err("segment ends with dangling backslash; skipping for safety".to_string());
    }

    Ok((static_text, volatile_text))
}

struct ParsedPythonString<'a> {
    is_f: bool,
    is_raw: bool,
    delim: &'static str,
    body: &'a str,
}

fn parse_python_string_literal(raw: &str) -> Result<ParsedPythonString<'_>, String> {
    let trimmed = raw.trim();
    let bytes = trimmed.as_bytes();
    let mut prefix_end = 0usize;
    let mut is_f = false;
    let mut is_raw = false;

    while prefix_end < bytes.len() && prefix_end < 2 {
        match bytes[prefix_end] {
            b'"' | b'\'' => break,
            b'f' | b'F' => {
                is_f = true;
                prefix_end += 1;
            }
            b'r' | b'R' => {
                is_raw = true;
                prefix_end += 1;
            }
            b'u' | b'U' => {
                prefix_end += 1;
            }
            _ => return Err("unsupported Python string prefix (e.g. bytes); skipping".to_string()),
        }
    }

    let rest = &trimmed[prefix_end..];
    let delim = if rest.starts_with("\"\"\"") && rest.ends_with("\"\"\"") && rest.len() >= 6 {
        "\"\"\""
    } else if rest.starts_with("'''") && rest.ends_with("'''") && rest.len() >= 6 {
        "'''"
    } else if rest.starts_with('"') && rest.ends_with('"') && rest.len() >= 2 {
        "\""
    } else if rest.starts_with('\'') && rest.ends_with('\'') && rest.len() >= 2 {
        "'"
    } else {
        return Err("unrecognized Python string delimiter; skipping".to_string());
    };

    let body = &rest[delim.len()..rest.len() - delim.len()];
    Ok(ParsedPythonString {
        is_f,
        is_raw,
        delim,
        body,
    })
}

fn split_python_volatile_system(
    source: &str,
    sys_val: Node<'_>,
) -> Result<(String, String), String> {
    if sys_val.has_error() || sys_val.kind() != "string" {
        return Err(
            "`system` is not a single Python string/f-string literal; skipping for manual review"
                .to_string(),
        );
    }

    let raw = sys_val
        .utf8_text(source.as_bytes())
        .map_err(|_| "non-UTF-8 system literal".to_string())?;
    let parsed = parse_python_string_literal(raw)?;

    let is_triple = parsed.delim.len() == 3;
    let use_real_newlines = is_triple && parsed.body.contains('\n');
    if !use_real_newlines && parsed.is_raw {
        return Err("single-line raw Python string has no newline separator; skipping".to_string());
    }

    let join_sep = if use_real_newlines { "\n" } else { "\\n" };
    let lines = split_logical_lines(parsed.body, use_real_newlines, false);
    let (static_text, volatile_text) = split_static_and_boundary_volatile(&lines, join_sep)?;

    if parsed.is_f && (static_text.contains('{') || static_text.contains('}')) {
        return Err(
            "static section of f-string contains additional interpolations/braces; skipping for manual review"
                .to_string(),
        );
    }

    if is_triple {
        let q_char = parsed.delim.chars().next().unwrap();
        if static_text.starts_with(q_char)
            || static_text.ends_with(q_char)
            || volatile_text.starts_with(q_char)
            || volatile_text.ends_with(q_char)
        {
            return Err("triple-quoted split hits boundary quote; skipping for safety".to_string());
        }
    }

    let raw_prefix = if parsed.is_raw { "r" } else { "" };
    let static_lit = format!("{raw_prefix}{}{static_text}{}", parsed.delim, parsed.delim);

    let vol_needs_f = parsed.is_f && (volatile_text.contains('{') || volatile_text.contains('}'));
    let vol_f_prefix = if vol_needs_f { "f" } else { "" };
    let vol_delim = if is_triple
        && !volatile_text.contains('"')
        && !volatile_text.contains('\n')
        && !volatile_text.contains('\r')
    {
        "\""
    } else {
        parsed.delim
    };
    let volatile_lit = format!("{raw_prefix}{vol_f_prefix}{vol_delim}{volatile_text}{vol_delim}");

    Ok((static_lit, volatile_lit))
}

fn split_js_volatile_system(source: &str, sys_val: Node<'_>) -> Result<(String, String), String> {
    let node = unwrap_ts_wrappers(sys_val);
    if node.has_error() {
        return Err("syntax error in `system` expression; skipping".to_string());
    }
    let raw = node
        .utf8_text(source.as_bytes())
        .map_err(|_| "non-UTF-8 system literal".to_string())?
        .trim();

    match node.kind() {
        "template_string" => {
            if !(raw.starts_with('`') && raw.ends_with('`') && raw.len() >= 2) {
                return Err("malformed template literal; skipping".to_string());
            }
            let body = &raw[1..raw.len() - 1];
            let use_real_newlines = body.contains('\n');
            let join_sep = if use_real_newlines { "\n" } else { "\\n" };
            let lines = split_logical_lines(body, use_real_newlines, true);
            let (static_text, volatile_text) =
                split_static_and_boundary_volatile(&lines, join_sep)?;

            if static_text.contains("${") {
                return Err(
                    "static section of template literal contains additional `${...}` interpolation; skipping for manual review"
                        .to_string(),
                );
            }

            let static_lit = format!("`{static_text}`");
            let volatile_lit = format!("`{volatile_text}`");
            Ok((static_lit, volatile_lit))
        }
        "string" => {
            let quote = if raw.starts_with('"') && raw.ends_with('"') && raw.len() >= 2 {
                "\""
            } else if raw.starts_with('\'') && raw.ends_with('\'') && raw.len() >= 2 {
                "'"
            } else {
                return Err("unrecognized JS/TS string quote; skipping".to_string());
            };
            let body = &raw[1..raw.len() - 1];
            let lines = split_logical_lines(body, false, false);
            let (static_text, volatile_text) = split_static_and_boundary_volatile(&lines, "\\n")?;
            Ok((
                format!("{quote}{static_text}{quote}"),
                format!("{quote}{volatile_text}{quote}"),
            ))
        }
        _ => Err(
            "`system` is not a single JS/TS string or template literal; skipping for manual review"
                .to_string(),
        ),
    }
}

fn plan_prompt_volatile_in_system_prompt_fix<'a>(
    source: &'a str,
    language: Language,
    finding: &Finding,
    calls: &[CallNode<'a>],
    handled: &mut HashSet<(&'static str, usize, usize)>,
) -> Result<TextEdit, String> {
    // Match an Anthropic `messages.create` / `messages.stream` call whose inline
    // `system` argument spans `finding.line`.
    let mut matched: Option<(CallNode<'a>, Node<'a>, Node<'a>)> = None;
    for call in calls {
        if !(call.callee.ends_with("messages.create") || call.callee.ends_with("messages.stream")) {
            continue;
        }
        if handled.contains(&(
            RULE_PROMPT_VOLATILE_IN_SYSTEM_PROMPT,
            call.node.start_byte(),
            call.node.end_byte(),
        )) {
            continue;
        }
        let Some((_, entry_node, Some(sys_val))) =
            find_call_named_arg(source, call.node, language, "system")
        else {
            continue;
        };
        let entry_start_line = entry_node.start_position().row as u32 + 1;
        let val_end_line = sys_val.end_position().row as u32 + 1;
        if finding.line >= entry_start_line && finding.line <= val_end_line {
            matched = Some((*call, entry_node, sys_val));
            break;
        }
    }

    let Some((call, entry_node, sys_val)) = matched else {
        return Err(
            "volatile prompt finding is not inside an unambiguous Anthropic messages.create `system` argument; skipping for manual review"
                .to_string(),
        );
    };

    let (static_lit, volatile_lit) = match language {
        Language::Python => split_python_volatile_system(source, sys_val)?,
        Language::Typescript | Language::Javascript => split_js_volatile_system(source, sys_val)?,
        Language::Markdown => return Err("unsupported language".to_string()),
    };

    let base_indent = line_indent_at(source, entry_node.start_byte());
    let nl = line_ending_at(source, sys_val.start_byte());
    let replacement = match language {
        Language::Python => {
            let item_indent = format!("{base_indent}    ");
            format!(
                "[{nl}{item_indent}{{\"type\": \"text\", \"text\": {static_lit}, \"cache_control\": {{\"type\": \"ephemeral\"}}}},{nl}{item_indent}{{\"type\": \"text\", \"text\": {volatile_lit}}},{nl}{base_indent}]"
            )
        }
        Language::Typescript | Language::Javascript => {
            let item_indent = format!("{base_indent}  ");
            format!(
                "[{nl}{item_indent}{{ type: \"text\", text: {static_lit}, cache_control: {{ type: \"ephemeral\" }} }},{nl}{item_indent}{{ type: \"text\", text: {volatile_lit} }},{nl}{base_indent}]"
            )
        }
        Language::Markdown => return Err("unsupported language".to_string()),
    };

    handled.insert((
        RULE_PROMPT_VOLATILE_IN_SYSTEM_PROMPT,
        call.node.start_byte(),
        call.node.end_byte(),
    ));
    Ok(TextEdit {
        start: sys_val.start_byte(),
        end: sys_val.end_byte(),
        replacement,
        rule_id: RULE_PROMPT_VOLATILE_IN_SYSTEM_PROMPT.to_string(),
        description:
            "split system prompt into cached static block and trailing uncached volatile block"
                .to_string(),
    })
}

// ---------------------------------------------------------------------------
// Opt-in Autofixer: output-no-max-tokens (only when `--default-max-tokens <N>`)
// ---------------------------------------------------------------------------

const MAX_TOKENS_ARG_NAMES: &[&str] = &[
    "max_tokens",
    "max_completion_tokens",
    "max_output_tokens",
    "maxTokens",
    "maxOutputTokens",
];

fn max_tokens_param_for_callee(callee: &str) -> Option<&'static str> {
    if callee.ends_with("messages.create") || callee.ends_with("messages.stream") {
        Some("max_tokens")
    } else if callee.ends_with("responses.create") || callee.ends_with("responses.stream") {
        Some("max_output_tokens")
    } else if callee.ends_with("chat.completions.create") {
        Some("max_completion_tokens")
    } else if callee.ends_with("completions.create") {
        Some("max_tokens")
    } else {
        None
    }
}

fn plan_output_no_max_tokens_fix<'a>(
    source: &'a str,
    language: Language,
    finding: &Finding,
    calls: &[CallNode<'a>],
    handled: &mut HashSet<(&'static str, usize, usize)>,
    existing_edits: &[TextEdit],
    limit: u32,
) -> Result<TextEdit, String> {
    let call = calls
        .iter()
        .find(|c| {
            c.start_line == finding.line
                && is_llm_create_callee(c.callee)
                && !handled.contains(&(
                    RULE_OUTPUT_NO_MAX_TOKENS,
                    c.node.start_byte(),
                    c.node.end_byte(),
                ))
        })
        .or_else(|| {
            calls.iter().find(|c| {
                c.start_line <= finding.line
                    && finding.line <= c.callee_end_line
                    && is_llm_create_callee(c.callee)
                    && !handled.contains(&(
                        RULE_OUTPUT_NO_MAX_TOKENS,
                        c.node.start_byte(),
                        c.node.end_byte(),
                    ))
            })
        })
        .ok_or_else(|| "could not locate LLM call node for output-no-max-tokens".to_string())?;

    let Some(param_name) = max_tokens_param_for_callee(call.callee) else {
        return Err(format!(
            "callee `{}` uses provider-specific config nesting for output limits; skipping for manual review",
            call.callee
        ));
    };

    for existing_key in MAX_TOKENS_ARG_NAMES {
        if find_call_named_arg(source, call.node, language, existing_key).is_some() {
            return Err(format!("{existing_key} already present on call"));
        }
    }

    let (container, is_map) = resolve_call_insert_container(call.node, language)?;
    let entry_text = match (language, is_map) {
        (Language::Python, false) => format!("{param_name}={limit}"),
        (Language::Python, true) => format!("\"{param_name}\": {limit}"),
        (Language::Typescript | Language::Javascript, _) => format!("{param_name}: {limit}"),
        (Language::Markdown, _) => return Err("unsupported language".to_string()),
    };
    let desc = format!("add {param_name}={limit} output token limit");

    // Pick a clean non-overlapping anchor: prefer right after `model` (if free),
    // else container end (if free), else before the first sibling.
    let mut chosen: Option<TextEdit> = None;

    if let Some((_, model_entry, _)) = find_call_named_arg(source, call.node, language, "model") {
        let siblings = non_comment_named_children(container);
        if let Some(model_idx) = siblings.iter().position(|s| {
            s.start_byte() == model_entry.start_byte() && s.end_byte() == model_entry.end_byte()
        }) {
            if model_idx + 1 < siblings.len() {
                if let Ok(candidate) = insert_entry_after_sibling(
                    source,
                    model_entry,
                    siblings[model_idx + 1],
                    &entry_text,
                    RULE_OUTPUT_NO_MAX_TOKENS,
                    desc.clone(),
                ) {
                    if !edits_already_insert_at(existing_edits, candidate.start) {
                        chosen = Some(candidate);
                    }
                }
            }
        }
    }

    if chosen.is_none() {
        if let Ok(candidate) = insert_entry_at_container_end(
            source,
            container,
            language,
            &entry_text,
            RULE_OUTPUT_NO_MAX_TOKENS,
            desc.clone(),
        ) {
            if !edits_already_cover_span(existing_edits, candidate.start, candidate.end) {
                chosen = Some(candidate);
            }
        }
    }

    if chosen.is_none() {
        let siblings = non_comment_named_children(container);
        if let Some(first) = siblings.first().copied() {
            let candidate = insert_entry_before_sibling(
                source,
                first,
                &entry_text,
                RULE_OUTPUT_NO_MAX_TOKENS,
                desc,
            );
            if !edits_already_insert_at(existing_edits, candidate.start) {
                chosen = Some(candidate);
            }
        }
    }

    let edit = chosen.ok_or_else(|| {
        "all insertion positions on call already modified by other edits; skipping".to_string()
    })?;

    handled.insert((
        RULE_OUTPUT_NO_MAX_TOKENS,
        call.node.start_byte(),
        call.node.end_byte(),
    ));
    Ok(edit)
}

// ---------------------------------------------------------------------------
// Shared helper for non-overlapping container insertions (Autofixers #13, #15)
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn choose_non_overlapping_container_insert(
    source: &str,
    container: Node<'_>,
    language: Language,
    preferred_anchor: Option<Node<'_>>,
    entry_text: &str,
    existing_edits: &[TextEdit],
    rule_id: &str,
    desc: String,
) -> Result<TextEdit, String> {
    let siblings = non_comment_named_children(container);

    if let Some(anchor) = preferred_anchor {
        if let Some(idx) = siblings.iter().position(|s| {
            s.start_byte() == anchor.start_byte() && s.end_byte() == anchor.end_byte()
        }) {
            if idx + 1 < siblings.len() {
                if let Ok(candidate) = insert_entry_after_sibling(
                    source,
                    anchor,
                    siblings[idx + 1],
                    entry_text,
                    rule_id,
                    desc.clone(),
                ) {
                    if !edits_already_insert_at(existing_edits, candidate.start) {
                        return Ok(candidate);
                    }
                }
            }
        }
    }

    if let Ok(candidate) = insert_entry_at_container_end(
        source,
        container,
        language,
        entry_text,
        rule_id,
        desc.clone(),
    ) {
        if !edits_already_cover_span(existing_edits, candidate.start, candidate.end) {
            return Ok(candidate);
        }
    }

    for pair in siblings.windows(2) {
        if let Ok(candidate) =
            insert_entry_after_sibling(source, pair[0], pair[1], entry_text, rule_id, desc.clone())
        {
            if !edits_already_insert_at(existing_edits, candidate.start) {
                return Ok(candidate);
            }
        }
    }

    if let Some(first) = siblings.first().copied() {
        let candidate = insert_entry_before_sibling(source, first, entry_text, rule_id, desc);
        if !edits_already_insert_at(existing_edits, candidate.start) {
            return Ok(candidate);
        }
    }

    Err("all insertion positions on call already modified by other edits; skipping".to_string())
}

fn is_bool_true_literal(node: Node<'_>, source: &str, language: Language) -> bool {
    let inner = unwrap_ts_wrappers(node);
    let raw = inner.utf8_text(source.as_bytes()).unwrap_or("").trim();
    match language {
        Language::Python => inner.kind() == "true" || raw == "True",
        Language::Typescript | Language::Javascript => inner.kind() == "true" || raw == "true",
        Language::Markdown => false,
    }
}

fn is_bool_false_literal(node: Node<'_>, source: &str, language: Language) -> bool {
    let inner = unwrap_ts_wrappers(node);
    let raw = inner.utf8_text(source.as_bytes()).unwrap_or("").trim();
    match language {
        Language::Python => inner.kind() == "false" || raw == "False",
        Language::Typescript | Language::Javascript => inner.kind() == "false" || raw == "false",
        Language::Markdown => false,
    }
}

fn parse_unsigned_int_literal(node: Node<'_>, source: &str, language: Language) -> Option<u64> {
    let inner = unwrap_ts_wrappers(node);
    let expected_kind = match language {
        Language::Python => "integer",
        Language::Typescript | Language::Javascript => "number",
        Language::Markdown => return None,
    };
    if inner.kind() != expected_kind {
        return None;
    }
    let raw = inner.utf8_text(source.as_bytes()).ok()?.trim();
    if raw.is_empty()
        || raw.starts_with('_')
        || raw.ends_with('_')
        || !raw.bytes().all(|b| b.is_ascii_digit() || b == b'_')
        || !raw.bytes().any(|b| b.is_ascii_digit())
    {
        return None;
    }
    let digits: String = raw.chars().filter(|&c| c != '_').collect();
    digits.parse::<u64>().ok()
}

fn detect_python_dict_quote(dict_node: Node<'_>, source: &str) -> char {
    let bytes = source.as_bytes();
    for prop in non_comment_named_children(dict_node) {
        if prop.kind() == "pair" {
            if let Some(key) = prop.child_by_field_name("key") {
                if let Ok(raw) = key.utf8_text(bytes) {
                    let trimmed = raw.trim();
                    if trimmed.starts_with('\'') {
                        return '\'';
                    }
                    if trimmed.starts_with('"') {
                        return '"';
                    }
                }
            }
        }
    }
    '"'
}

// ---------------------------------------------------------------------------
// Autofixer 13: openai-stream-missing-include-usage
// ---------------------------------------------------------------------------

fn plan_openai_stream_include_usage_fix<'a>(
    source: &'a str,
    language: Language,
    finding: &Finding,
    calls: &[CallNode<'a>],
    handled: &mut HashSet<(&'static str, usize, usize)>,
    existing_edits: &[TextEdit],
) -> Result<TextEdit, String> {
    let call = calls
        .iter()
        .find(|c| {
            c.start_line == finding.line
                && c.callee.ends_with("chat.completions.create")
                && !handled.contains(&(
                    RULE_OPENAI_STREAM_MISSING_INCLUDE_USAGE,
                    c.node.start_byte(),
                    c.node.end_byte(),
                ))
        })
        .or_else(|| {
            calls.iter().find(|c| {
                c.start_line <= finding.line
                    && finding.line <= c.callee_end_line
                    && c.callee.ends_with("chat.completions.create")
                    && !handled.contains(&(
                        RULE_OPENAI_STREAM_MISSING_INCLUDE_USAGE,
                        c.node.start_byte(),
                        c.node.end_byte(),
                    ))
            })
        })
        .ok_or_else(|| {
            "could not locate OpenAI chat.completions.create call node in AST".to_string()
        })?;

    // Guard: only patch calls with literal `stream=True` / `stream: true`.
    let Some((_, stream_entry, Some(stream_val))) =
        find_call_named_arg(source, call.node, language, "stream")
    else {
        return Err("call does not have literal stream=true; skipping".to_string());
    };
    if !is_bool_true_literal(stream_val, source, language) {
        return Err("`stream` is not literal true; skipping".to_string());
    }

    let edit = if let Some((_, _, opts_val_opt)) =
        find_call_named_arg(source, call.node, language, "stream_options")
    {
        let Some(opts_val) = opts_val_opt else {
            return Err("shorthand `stream_options` is dynamic; skipping".to_string());
        };
        let inner = unwrap_ts_wrappers(opts_val);
        if is_nullish_literal(inner, source, language) {
            let replacement = match language {
                Language::Python => r#"{"include_usage": True}"#.to_string(),
                Language::Typescript | Language::Javascript => {
                    "{ include_usage: true }".to_string()
                }
                Language::Markdown => return Err("unsupported language".to_string()),
            };
            TextEdit {
                start: inner.start_byte(),
                end: inner.end_byte(),
                replacement,
                rule_id: RULE_OPENAI_STREAM_MISSING_INCLUDE_USAGE.to_string(),
                description: "replace nullish stream_options with include_usage enabled"
                    .to_string(),
            }
        } else {
            let is_map = match language {
                Language::Python => inner.kind() == "dictionary",
                Language::Typescript | Language::Javascript => inner.kind() == "object",
                Language::Markdown => false,
            };

            if is_map {
                let has_spread = non_comment_named_children(inner)
                    .iter()
                    .any(|c| matches!(c.kind(), "dictionary_splat" | "spread_element"));

                match find_map_pair(inner, source, "include_usage") {
                    Some((_, Some(inc_val))) => {
                        let inc_inner = unwrap_ts_wrappers(inc_val);
                        if is_bool_false_literal(inc_inner, source, language)
                            || is_nullish_literal(inc_inner, source, language)
                        {
                            let replacement = if language == Language::Python {
                                "True".to_string()
                            } else {
                                "true".to_string()
                            };
                            TextEdit {
                                start: inc_inner.start_byte(),
                                end: inc_inner.end_byte(),
                                replacement,
                                rule_id: RULE_OPENAI_STREAM_MISSING_INCLUDE_USAGE.to_string(),
                                description: "enable stream_options.include_usage".to_string(),
                            }
                        } else {
                            return Err(
                                "`stream_options.include_usage` is already true or dynamic; skipping"
                                    .to_string(),
                            );
                        }
                    }
                    Some((_, None)) => {
                        return Err("shorthand `include_usage` is dynamic; skipping".to_string());
                    }
                    None => {
                        if has_spread {
                            return Err("inline `stream_options` contains spread/splat; skipping"
                                .to_string());
                        }
                        let entry = match language {
                            Language::Python => {
                                let q = detect_python_dict_quote(inner, source);
                                format!("{q}include_usage{q}: True")
                            }
                            Language::Typescript | Language::Javascript => {
                                "include_usage: true".to_string()
                            }
                            Language::Markdown => return Err("unsupported language".to_string()),
                        };
                        insert_entry_at_container_end(
                            source,
                            inner,
                            language,
                            &entry,
                            RULE_OPENAI_STREAM_MISSING_INCLUDE_USAGE,
                            "add include_usage to stream_options".to_string(),
                        )?
                    }
                }
            } else if language == Language::Python
                && inner.kind() == "call"
                && inner
                    .child_by_field_name("function")
                    .and_then(|f| f.utf8_text(source.as_bytes()).ok())
                    .map(str::trim)
                    == Some("dict")
            {
                match find_call_named_arg(source, inner, Language::Python, "include_usage") {
                    Some((_, _, Some(inc_val))) => {
                        let inc_inner = unwrap_ts_wrappers(inc_val);
                        if is_bool_false_literal(inc_inner, source, Language::Python)
                            || is_nullish_literal(inc_inner, source, Language::Python)
                        {
                            TextEdit {
                                start: inc_inner.start_byte(),
                                end: inc_inner.end_byte(),
                                replacement: "True".to_string(),
                                rule_id: RULE_OPENAI_STREAM_MISSING_INCLUDE_USAGE.to_string(),
                                description: "enable stream_options.include_usage".to_string(),
                            }
                        } else {
                            return Err(
                                "dict() `include_usage` is already true or dynamic; skipping"
                                    .to_string(),
                            );
                        }
                    }
                    Some((_, _, None)) => {
                        return Err("dynamic include_usage in dict(); skipping".to_string());
                    }
                    None => {
                        let Some(dict_args) = inner.child_by_field_name("arguments") else {
                            return Err("dict() missing arguments node".to_string());
                        };
                        if non_comment_named_children(dict_args)
                            .iter()
                            .any(|c| matches!(c.kind(), "dictionary_splat" | "list_splat"))
                        {
                            return Err(
                                "stream_options=dict(...) contains splat; skipping".to_string()
                            );
                        }
                        insert_entry_at_container_end(
                            source,
                            dict_args,
                            Language::Python,
                            "include_usage=True",
                            RULE_OPENAI_STREAM_MISSING_INCLUDE_USAGE,
                            "add include_usage=True to stream_options".to_string(),
                        )?
                    }
                }
            } else {
                return Err(
                    "non-literal `stream_options` argument; skipping for safety".to_string()
                );
            }
        }
    } else {
        let (container, is_map) = resolve_call_insert_container(call.node, language)?;
        let (entry_text, desc) = match (language, is_map) {
            (Language::Python, false) => (
                r#"stream_options={"include_usage": True}"#,
                r#"add stream_options={"include_usage": True}"#,
            ),
            (Language::Python, true) => (
                r#""stream_options": {"include_usage": True}"#,
                r#"add "stream_options": {"include_usage": True}"#,
            ),
            (Language::Typescript | Language::Javascript, _) => (
                r#"stream_options: { include_usage: true }"#,
                "add stream_options: { include_usage: true }",
            ),
            (Language::Markdown, _) => return Err("unsupported language".to_string()),
        };
        choose_non_overlapping_container_insert(
            source,
            container,
            language,
            Some(stream_entry),
            entry_text,
            existing_edits,
            RULE_OPENAI_STREAM_MISSING_INCLUDE_USAGE,
            desc.to_string(),
        )?
    };

    handled.insert((
        RULE_OPENAI_STREAM_MISSING_INCLUDE_USAGE,
        call.node.start_byte(),
        call.node.end_byte(),
    ));
    Ok(edit)
}

// ---------------------------------------------------------------------------
// Autofixer 14: model-thinking-budget-excessive
// ---------------------------------------------------------------------------

fn is_thinking_budget_callee(callee: &str) -> bool {
    callee.ends_with("messages.create")
        || callee.ends_with("messages.stream")
        || callee == "generate_content"
        || callee.ends_with(".generate_content")
        || callee == "generateContent"
        || callee.ends_with(".generateContent")
        || callee == "generate_content_stream"
        || callee.ends_with(".generate_content_stream")
        || callee == "generateContentStream"
        || callee.ends_with(".generateContentStream")
        || callee.ends_with("chats.create")
        || callee == "start_chat"
        || callee.ends_with(".start_chat")
        || callee == "startChat"
        || callee.ends_with(".startChat")
        || callee == "GenerativeModel"
        || callee.ends_with(".GenerativeModel")
        || callee == "getGenerativeModel"
        || callee.ends_with(".getGenerativeModel")
        || callee == "GenerateContentConfig"
        || callee.ends_with(".GenerateContentConfig")
        || callee == "ThinkingConfig"
        || callee.ends_with(".ThinkingConfig")
}

fn collect_anthropic_excessive_budget<'a>(
    call: Node<'a>,
    source: &'a str,
    language: Language,
    out: &mut Vec<(Node<'a>, &'static str, u64)>,
) {
    let Some((_, _, Some(thinking_val))) = find_call_named_arg(source, call, language, "thinking")
    else {
        return;
    };
    let inner = unwrap_ts_wrappers(thinking_val);

    let (type_val, budget_val) = match language {
        Language::Python => match inner.kind() {
            "dictionary" => (
                find_map_pair(inner, source, "type").and_then(|(_, v)| v),
                find_map_pair(inner, source, "budget_tokens").and_then(|(_, v)| v),
            ),
            "call" => (
                find_call_named_arg(source, inner, language, "type").and_then(|(_, _, v)| v),
                find_call_named_arg(source, inner, language, "budget_tokens")
                    .and_then(|(_, _, v)| v),
            ),
            _ => return,
        },
        Language::Typescript | Language::Javascript => {
            if inner.kind() != "object" {
                return;
            }
            (
                find_map_pair(inner, source, "type").and_then(|(_, v)| v),
                find_map_pair(inner, source, "budget_tokens").and_then(|(_, v)| v),
            )
        }
        Language::Markdown => return,
    };

    let Some(tv) = type_val else {
        return;
    };
    let Some(type_str) = plain_simple_string_value(tv, source, language) else {
        return;
    };
    if !type_str.eq_ignore_ascii_case("enabled") {
        return;
    }

    let Some(bv) = budget_val else {
        return;
    };
    let bv = unwrap_ts_wrappers(bv);
    if let Some(val) = parse_unsigned_int_literal(bv, source, language) {
        if val >= EXCESSIVE_THINKING_BUDGET_THRESHOLD {
            out.push((bv, "budget_tokens", val));
        }
    }
}

fn collect_gemini_thinking_config_budget<'a>(
    val_node: Node<'a>,
    source: &'a str,
    language: Language,
    out: &mut Vec<(Node<'a>, &'static str, u64)>,
) {
    let inner = unwrap_ts_wrappers(val_node);
    let candidate = match language {
        Language::Python => match inner.kind() {
            "dictionary" => find_map_pair(inner, source, "thinking_budget")
                .and_then(|(_, v)| v.map(|n| ("thinking_budget", n)))
                .or_else(|| {
                    find_map_pair(inner, source, "thinkingBudget")
                        .and_then(|(_, v)| v.map(|n| ("thinkingBudget", n)))
                }),
            "call" => find_call_named_arg(source, inner, language, "thinking_budget")
                .and_then(|(_, _, v)| v.map(|n| ("thinking_budget", n)))
                .or_else(|| {
                    find_call_named_arg(source, inner, language, "thinkingBudget")
                        .and_then(|(_, _, v)| v.map(|n| ("thinkingBudget", n)))
                }),
            _ => None,
        },
        Language::Typescript | Language::Javascript => {
            if inner.kind() != "object" {
                return;
            }
            find_map_pair(inner, source, "thinkingBudget")
                .and_then(|(_, v)| v.map(|n| ("thinkingBudget", n)))
                .or_else(|| {
                    find_map_pair(inner, source, "thinking_budget")
                        .and_then(|(_, v)| v.map(|n| ("thinking_budget", n)))
                })
        }
        Language::Markdown => None,
    };

    if let Some((param, budget_node)) = candidate {
        let budget_node = unwrap_ts_wrappers(budget_node);
        if let Some(val) = parse_unsigned_int_literal(budget_node, source, language) {
            if val >= EXCESSIVE_THINKING_BUDGET_THRESHOLD {
                out.push((budget_node, param, val));
            }
        }
    }
}

fn collect_gemini_excessive_budgets<'a>(
    args: Node<'a>,
    source: &'a str,
    language: Language,
    out: &mut Vec<(Node<'a>, &'static str, u64)>,
) {
    let bytes = source.as_bytes();
    let mut stack = vec![args];

    while let Some(node) = stack.pop() {
        match node.kind() {
            "keyword_argument" if language == Language::Python => {
                if let Some(name) = node
                    .child_by_field_name("name")
                    .and_then(|n| n.utf8_text(bytes).ok())
                    .map(str::trim)
                {
                    if matches!(name, "thinking_config" | "thinkingConfig") {
                        if let Some(val) = node.child_by_field_name("value") {
                            collect_gemini_thinking_config_budget(val, source, language, out);
                        }
                        continue;
                    }
                }
            }
            "pair" => {
                if let Some(key) = pair_key_name(node, source) {
                    if matches!(key, "thinking_config" | "thinkingConfig") {
                        if let Some(val) = node.child_by_field_name("value") {
                            collect_gemini_thinking_config_budget(val, source, language, out);
                        }
                        continue;
                    }
                }
            }
            _ => {}
        }

        let children = non_comment_named_children(node);
        for child in children.into_iter().rev() {
            stack.push(child);
        }
    }
}

fn plan_model_thinking_budget_excessive_fix<'a>(
    source: &'a str,
    language: Language,
    finding: &Finding,
    calls: &[CallNode<'a>],
    handled: &mut HashSet<(&'static str, usize, usize)>,
) -> Result<Vec<TextEdit>, String> {
    let call = calls
        .iter()
        .find(|c| {
            c.start_line == finding.line
                && is_thinking_budget_callee(c.callee)
                && !handled.contains(&(
                    RULE_MODEL_THINKING_BUDGET_EXCESSIVE,
                    c.node.start_byte(),
                    c.node.end_byte(),
                ))
        })
        .or_else(|| {
            calls.iter().find(|c| {
                c.start_line <= finding.line
                    && finding.line <= c.callee_end_line
                    && is_thinking_budget_callee(c.callee)
                    && !handled.contains(&(
                        RULE_MODEL_THINKING_BUDGET_EXCESSIVE,
                        c.node.start_byte(),
                        c.node.end_byte(),
                    ))
            })
        })
        .ok_or_else(|| {
            "could not locate LLM call node for model-thinking-budget-excessive".to_string()
        })?;

    let mut targets = Vec::new();
    if call.callee.ends_with("messages.create") || call.callee.ends_with("messages.stream") {
        collect_anthropic_excessive_budget(call.node, source, language, &mut targets);
    } else if call.callee == "ThinkingConfig" || call.callee.ends_with(".ThinkingConfig") {
        collect_gemini_thinking_config_budget(call.node, source, language, &mut targets);
    } else if let Some(args) = call.node.child_by_field_name("arguments") {
        collect_gemini_excessive_budgets(args, source, language, &mut targets);
    }

    if targets.is_empty() {
        return Err(
            "no excessive inline integer thinking budget literal (>= 16000) found; skipping"
                .to_string(),
        );
    }

    handled.insert((
        RULE_MODEL_THINKING_BUDGET_EXCESSIVE,
        call.node.start_byte(),
        call.node.end_byte(),
    ));

    Ok(targets
        .into_iter()
        .map(|(val_node, param, old_val)| TextEdit {
            start: val_node.start_byte(),
            end: val_node.end_byte(),
            replacement: CLAMPED_THINKING_BUDGET_LITERAL.to_string(),
            rule_id: RULE_MODEL_THINKING_BUDGET_EXCESSIVE.to_string(),
            description: format!(
                "clamp {param} from {old_val} to {CLAMPED_THINKING_BUDGET_LITERAL}"
            ),
        })
        .collect())
}

// ---------------------------------------------------------------------------
// Autofixer 15: cache-openai-prompt-cache-retention-eligible
// ---------------------------------------------------------------------------

fn is_openai_retention_callee(callee: &str) -> bool {
    callee.ends_with("chat.completions.create")
        || callee.ends_with("responses.create")
        || callee.ends_with("chat.completions.stream")
        || callee.ends_with("responses.stream")
}

fn plan_openai_prompt_cache_retention_fix<'a>(
    source: &'a str,
    language: Language,
    finding: &Finding,
    calls: &[CallNode<'a>],
    handled: &mut HashSet<(&'static str, usize, usize)>,
    existing_edits: &[TextEdit],
) -> Result<TextEdit, String> {
    let call = calls
        .iter()
        .find(|c| {
            c.start_line == finding.line
                && is_openai_retention_callee(c.callee)
                && !handled.contains(&(
                    RULE_OPENAI_PROMPT_CACHE_RETENTION_ELIGIBLE,
                    c.node.start_byte(),
                    c.node.end_byte(),
                ))
        })
        .or_else(|| {
            calls.iter().find(|c| {
                c.start_line <= finding.line
                    && finding.line <= c.callee_end_line
                    && is_openai_retention_callee(c.callee)
                    && !handled.contains(&(
                        RULE_OPENAI_PROMPT_CACHE_RETENTION_ELIGIBLE,
                        c.node.start_byte(),
                        c.node.end_byte(),
                    ))
            })
        })
        .ok_or_else(|| {
            "could not locate OpenAI call node for prompt_cache_retention".to_string()
        })?;

    // If `prompt_cache_retention` is already present: replace nullish literal
    // with `"24h"`, otherwise skip.
    if let Some((_, _, val_opt)) =
        find_call_named_arg(source, call.node, language, "prompt_cache_retention")
    {
        let Some(val) = val_opt else {
            return Err("shorthand `prompt_cache_retention` already present".to_string());
        };
        let inner = unwrap_ts_wrappers(val);
        if is_nullish_literal(inner, source, language) {
            handled.insert((
                RULE_OPENAI_PROMPT_CACHE_RETENTION_ELIGIBLE,
                call.node.start_byte(),
                call.node.end_byte(),
            ));
            return Ok(TextEdit {
                start: inner.start_byte(),
                end: inner.end_byte(),
                replacement: "\"24h\"".to_string(),
                rule_id: RULE_OPENAI_PROMPT_CACHE_RETENTION_ELIGIBLE.to_string(),
                description: "set prompt_cache_retention to \"24h\"".to_string(),
            });
        }
        return Err("prompt_cache_retention already present".to_string());
    }

    // Also skip if `extra_body` already sets `prompt_cache_retention`.
    if let Some((_, _, Some(extra))) =
        find_call_named_arg(source, call.node, language, "extra_body")
    {
        let inner = unwrap_ts_wrappers(extra);
        let is_map = match language {
            Language::Python => inner.kind() == "dictionary",
            Language::Typescript | Language::Javascript => inner.kind() == "object",
            Language::Markdown => false,
        };
        if is_map && find_map_pair(inner, source, "prompt_cache_retention").is_some() {
            return Err("prompt_cache_retention already configured in extra_body".to_string());
        }
    }

    let (container, is_map) = resolve_call_insert_container(call.node, language)?;
    let (entry_text, desc) = match (language, is_map) {
        (Language::Python, false) => (
            r#"prompt_cache_retention="24h""#,
            r#"add prompt_cache_retention="24h""#,
        ),
        (Language::Python, true) => (
            r#""prompt_cache_retention": "24h""#,
            r#"add "prompt_cache_retention": "24h""#,
        ),
        (Language::Typescript | Language::Javascript, _) => (
            r#"prompt_cache_retention: "24h""#,
            r#"add prompt_cache_retention: "24h""#,
        ),
        (Language::Markdown, _) => return Err("unsupported language".to_string()),
    };

    let preferred_anchor =
        find_call_named_arg(source, call.node, language, "model").map(|(_, entry, _)| entry);

    let edit = choose_non_overlapping_container_insert(
        source,
        container,
        language,
        preferred_anchor,
        entry_text,
        existing_edits,
        RULE_OPENAI_PROMPT_CACHE_RETENTION_ELIGIBLE,
        desc.to_string(),
    )?;

    handled.insert((
        RULE_OPENAI_PROMPT_CACHE_RETENTION_ELIGIBLE,
        call.node.start_byte(),
        call.node.end_byte(),
    ));
    Ok(edit)
}

// ---------------------------------------------------------------------------
// Autofixer 16: openai-reasoning-deprecated-max-tokens
// ---------------------------------------------------------------------------

fn plan_openai_reasoning_deprecated_max_tokens_fix<'a>(
    source: &'a str,
    language: Language,
    finding: &Finding,
    calls: &[CallNode<'a>],
    handled: &mut HashSet<(&'static str, usize, usize)>,
) -> Result<TextEdit, String> {
    let call = calls
        .iter()
        .find(|c| {
            c.start_line == finding.line
                && c.callee.ends_with("chat.completions.create")
                && !handled.contains(&(
                    RULE_OPENAI_REASONING_DEPRECATED_MAX_TOKENS,
                    c.node.start_byte(),
                    c.node.end_byte(),
                ))
        })
        .or_else(|| {
            calls.iter().find(|c| {
                c.start_line <= finding.line
                    && finding.line <= c.callee_end_line
                    && c.callee.ends_with("chat.completions.create")
                    && !handled.contains(&(
                        RULE_OPENAI_REASONING_DEPRECATED_MAX_TOKENS,
                        c.node.start_byte(),
                        c.node.end_byte(),
                    ))
            })
        })
        .ok_or_else(|| {
            "could not locate OpenAI chat.completions.create call node in AST".to_string()
        })?;

    // Guard: do not rename if `max_completion_tokens` is already present.
    if let Some((_, _, val_opt)) =
        find_call_named_arg(source, call.node, language, "max_completion_tokens")
    {
        if val_opt.is_none_or(|v| !is_nullish_literal(v, source, language)) {
            return Err("max_completion_tokens already present on call".to_string());
        }
    }

    let Some((_, entry_node, val_opt)) =
        find_call_named_arg(source, call.node, language, "max_tokens")
    else {
        return Err("could not locate inline `max_tokens` argument on call".to_string());
    };

    if let Some(val) = val_opt {
        if is_nullish_literal(val, source, language) {
            return Err("`max_tokens` is nullish; skipping".to_string());
        }
    }

    let edit = match entry_node.kind() {
        "keyword_argument" => {
            let name_node = entry_node
                .child_by_field_name("name")
                .ok_or_else(|| "keyword_argument missing name node".to_string())?;
            TextEdit {
                start: name_node.start_byte(),
                end: name_node.end_byte(),
                replacement: "max_completion_tokens".to_string(),
                rule_id: RULE_OPENAI_REASONING_DEPRECATED_MAX_TOKENS.to_string(),
                description: "rename max_tokens to max_completion_tokens".to_string(),
            }
        }
        "pair" => {
            let key_node = entry_node
                .child_by_field_name("key")
                .ok_or_else(|| "pair missing key node".to_string())?;
            let replacement = if key_node.kind() == "string" {
                replace_string_preserving_quotes(source, key_node, "max_completion_tokens")?
            } else {
                "max_completion_tokens".to_string()
            };
            TextEdit {
                start: key_node.start_byte(),
                end: key_node.end_byte(),
                replacement,
                rule_id: RULE_OPENAI_REASONING_DEPRECATED_MAX_TOKENS.to_string(),
                description: "rename max_tokens to max_completion_tokens".to_string(),
            }
        }
        "shorthand_property_identifier" => TextEdit {
            start: entry_node.start_byte(),
            end: entry_node.end_byte(),
            replacement: "max_completion_tokens: max_tokens".to_string(),
            rule_id: RULE_OPENAI_REASONING_DEPRECATED_MAX_TOKENS.to_string(),
            description: "rename shorthand max_tokens to max_completion_tokens: max_tokens"
                .to_string(),
        },
        _ => {
            return Err(format!(
                "unsupported AST node `{}` for max_tokens rename",
                entry_node.kind()
            ));
        }
    };

    handled.insert((
        RULE_OPENAI_REASONING_DEPRECATED_MAX_TOKENS,
        call.node.start_byte(),
        call.node.end_byte(),
    ));
    Ok(edit)
}

// ---------------------------------------------------------------------------
// Autofixer 17: vercel-ai-unbounded-tool-steps
// ---------------------------------------------------------------------------

fn is_vercel_ai_text_callee(callee: &str) -> bool {
    callee == "generateText"
        || callee.ends_with(".generateText")
        || callee == "streamText"
        || callee.ends_with(".streamText")
}

fn vercel_call_options_object<'a>(call: Node<'a>) -> Result<Node<'a>, String> {
    let args = call
        .child_by_field_name("arguments")
        .ok_or_else(|| "Vercel AI call missing arguments node".to_string())?;
    let first_arg = non_comment_named_children(args)
        .into_iter()
        .next()
        .ok_or_else(|| "Vercel AI call has no arguments".to_string())?;
    let opts = unwrap_ts_wrappers(first_arg);
    if opts.kind() != "object" {
        return Err("first argument is not an inline options object literal; skipping".to_string());
    }
    if non_comment_named_children(opts)
        .iter()
        .any(|p| p.kind() == "spread_element")
    {
        return Err("options object contains spread element; skipping for safety".to_string());
    }
    Ok(opts)
}

fn plan_vercel_ai_unbounded_tool_steps_fix<'a>(
    source: &'a str,
    language: Language,
    finding: &Finding,
    calls: &[CallNode<'a>],
    handled: &mut HashSet<(&'static str, usize, usize)>,
    existing_edits: &[TextEdit],
) -> Result<TextEdit, String> {
    if !matches!(language, Language::Typescript | Language::Javascript) {
        return Err("vercel-ai-unbounded-tool-steps only applies to TS/JS".to_string());
    }

    let call = calls
        .iter()
        .find(|c| {
            c.start_line == finding.line
                && is_vercel_ai_text_callee(c.callee)
                && !handled.contains(&(
                    RULE_VERCEL_AI_UNBOUNDED_TOOL_STEPS,
                    c.node.start_byte(),
                    c.node.end_byte(),
                ))
        })
        .or_else(|| {
            calls.iter().find(|c| {
                c.start_line <= finding.line
                    && finding.line <= c.callee_end_line
                    && is_vercel_ai_text_callee(c.callee)
                    && !handled.contains(&(
                        RULE_VERCEL_AI_UNBOUNDED_TOOL_STEPS,
                        c.node.start_byte(),
                        c.node.end_byte(),
                    ))
            })
        })
        .ok_or_else(|| {
            "could not locate Vercel AI generateText/streamText call node in AST".to_string()
        })?;

    let opts = vercel_call_options_object(call.node)?;

    let edit = match find_map_pair(opts, source, "maxSteps") {
        Some((_, Some(val))) => {
            let inner = unwrap_ts_wrappers(val);
            if let Some(steps) = parse_unsigned_int_literal(inner, source, language) {
                if steps > MAX_SAFE_VERCEL_TOOL_STEPS {
                    TextEdit {
                        start: inner.start_byte(),
                        end: inner.end_byte(),
                        replacement: CLAMPED_VERCEL_TOOL_STEPS_LITERAL.to_string(),
                        rule_id: RULE_VERCEL_AI_UNBOUNDED_TOOL_STEPS.to_string(),
                        description: format!(
                            "clamp maxSteps from {steps} to {CLAMPED_VERCEL_TOOL_STEPS_LITERAL}"
                        ),
                    }
                } else {
                    return Err("maxSteps is already <= 25".to_string());
                }
            } else if is_nullish_literal(inner, source, language) {
                TextEdit {
                    start: inner.start_byte(),
                    end: inner.end_byte(),
                    replacement: CLAMPED_VERCEL_TOOL_STEPS_LITERAL.to_string(),
                    rule_id: RULE_VERCEL_AI_UNBOUNDED_TOOL_STEPS.to_string(),
                    description: format!(
                        "replace nullish maxSteps with {CLAMPED_VERCEL_TOOL_STEPS_LITERAL}"
                    ),
                }
            } else {
                return Err("non-literal maxSteps expression; skipping for safety".to_string());
            }
        }
        Some((_, None)) => {
            return Err("shorthand maxSteps is dynamic; skipping for safety".to_string());
        }
        None => {
            if let Some((_, stop_val_opt)) = find_map_pair(opts, source, "stopWhen") {
                if stop_val_opt.is_none_or(|v| !is_nullish_literal(v, source, language)) {
                    return Err("stopWhen is already configured on call".to_string());
                }
            }
            let preferred_anchor = find_map_pair(opts, source, "tools").map(|(entry, _)| entry);
            choose_non_overlapping_container_insert(
                source,
                opts,
                language,
                preferred_anchor,
                &format!("maxSteps: {CLAMPED_VERCEL_TOOL_STEPS_LITERAL}"),
                existing_edits,
                RULE_VERCEL_AI_UNBOUNDED_TOOL_STEPS,
                format!("add maxSteps: {CLAMPED_VERCEL_TOOL_STEPS_LITERAL}"),
            )?
        }
    };

    handled.insert((
        RULE_VERCEL_AI_UNBOUNDED_TOOL_STEPS,
        call.node.start_byte(),
        call.node.end_byte(),
    ));
    Ok(edit)
}

// ---------------------------------------------------------------------------
// Autofixer 18: vercel-ai-anthropic-cache-missing
// ---------------------------------------------------------------------------

fn plan_vercel_ai_anthropic_cache_missing_fix<'a>(
    source: &'a str,
    language: Language,
    finding: &Finding,
    calls: &[CallNode<'a>],
    handled: &mut HashSet<(&'static str, usize, usize)>,
    existing_edits: &[TextEdit],
) -> Result<TextEdit, String> {
    if !matches!(language, Language::Typescript | Language::Javascript) {
        return Err("vercel-ai-anthropic-cache-missing only applies to TS/JS".to_string());
    }

    let call = calls
        .iter()
        .find(|c| {
            c.start_line == finding.line
                && is_vercel_ai_text_callee(c.callee)
                && !handled.contains(&(
                    RULE_VERCEL_AI_ANTHROPIC_CACHE_MISSING,
                    c.node.start_byte(),
                    c.node.end_byte(),
                ))
        })
        .or_else(|| {
            calls.iter().find(|c| {
                c.start_line <= finding.line
                    && finding.line <= c.callee_end_line
                    && is_vercel_ai_text_callee(c.callee)
                    && !handled.contains(&(
                        RULE_VERCEL_AI_ANTHROPIC_CACHE_MISSING,
                        c.node.start_byte(),
                        c.node.end_byte(),
                    ))
            })
        })
        .ok_or_else(|| {
            "could not locate Vercel AI generateText/streamText call node in AST".to_string()
        })?;

    let opts = vercel_call_options_object(call.node)?;

    let edit = match find_map_pair(opts, source, "providerOptions") {
        None => {
            let preferred_anchor = find_map_pair(opts, source, "model").map(|(entry, _)| entry);
            choose_non_overlapping_container_insert(
                source,
                opts,
                language,
                preferred_anchor,
                r#"providerOptions: { anthropic: { cacheControl: { type: "ephemeral" } } }"#,
                existing_edits,
                RULE_VERCEL_AI_ANTHROPIC_CACHE_MISSING,
                "add providerOptions.anthropic.cacheControl ephemeral breakpoint".to_string(),
            )?
        }
        Some((_, None)) => {
            return Err("shorthand providerOptions is dynamic; skipping".to_string());
        }
        Some((_, Some(po_val))) => {
            let po_inner = unwrap_ts_wrappers(po_val);
            if is_nullish_literal(po_inner, source, language) {
                TextEdit {
                    start: po_inner.start_byte(),
                    end: po_inner.end_byte(),
                    replacement: r#"{ anthropic: { cacheControl: { type: "ephemeral" } } }"#
                        .to_string(),
                    rule_id: RULE_VERCEL_AI_ANTHROPIC_CACHE_MISSING.to_string(),
                    description:
                        "replace nullish providerOptions with anthropic.cacheControl ephemeral"
                            .to_string(),
                }
            } else if po_inner.kind() == "object"
                && !non_comment_named_children(po_inner)
                    .iter()
                    .any(|p| p.kind() == "spread_element")
            {
                match find_map_pair(po_inner, source, "anthropic") {
                    None => insert_entry_at_container_end(
                        source,
                        po_inner,
                        language,
                        r#"anthropic: { cacheControl: { type: "ephemeral" } }"#,
                        RULE_VERCEL_AI_ANTHROPIC_CACHE_MISSING,
                        "add anthropic.cacheControl to providerOptions".to_string(),
                    )?,
                    Some((_, None)) => {
                        return Err(
                            "shorthand providerOptions.anthropic is dynamic; skipping".to_string()
                        );
                    }
                    Some((_, Some(anth_val))) => {
                        let anth_inner = unwrap_ts_wrappers(anth_val);
                        if is_nullish_literal(anth_inner, source, language) {
                            TextEdit {
                                start: anth_inner.start_byte(),
                                end: anth_inner.end_byte(),
                                replacement: r#"{ cacheControl: { type: "ephemeral" } }"#
                                    .to_string(),
                                rule_id: RULE_VERCEL_AI_ANTHROPIC_CACHE_MISSING.to_string(),
                                description:
                                    "replace nullish providerOptions.anthropic with cacheControl"
                                        .to_string(),
                            }
                        } else if anth_inner.kind() == "object"
                            && !non_comment_named_children(anth_inner)
                                .iter()
                                .any(|p| p.kind() == "spread_element")
                        {
                            if find_map_pair(anth_inner, source, "cacheControl").is_some()
                                || find_map_pair(anth_inner, source, "cache_control").is_some()
                            {
                                return Err(
                                    "providerOptions.anthropic.cacheControl already present"
                                        .to_string(),
                                );
                            }
                            insert_entry_at_container_end(
                                source,
                                anth_inner,
                                language,
                                r#"cacheControl: { type: "ephemeral" }"#,
                                RULE_VERCEL_AI_ANTHROPIC_CACHE_MISSING,
                                "add cacheControl to providerOptions.anthropic".to_string(),
                            )?
                        } else {
                            return Err(
                                "providerOptions.anthropic is non-literal or spread; skipping"
                                    .to_string(),
                            );
                        }
                    }
                }
            } else {
                return Err("providerOptions is non-literal or spread; skipping".to_string());
            }
        }
    };

    handled.insert((
        RULE_VERCEL_AI_ANTHROPIC_CACHE_MISSING,
        call.node.start_byte(),
        call.node.end_byte(),
    ));
    Ok(edit)
}

// ---------------------------------------------------------------------------
// Autofixer 19: langgraph-recursion-limit-unbounded
// ---------------------------------------------------------------------------

fn is_langgraph_exec_callee(callee: &str) -> bool {
    callee.ends_with(".invoke")
        || callee.ends_with(".ainvoke")
        || callee.ends_with(".stream")
        || callee.ends_with(".astream")
}

fn is_agent_executor_callee(callee: &str) -> bool {
    callee == "AgentExecutor"
        || callee.ends_with(".AgentExecutor")
        || callee.ends_with("AgentExecutor.from_agent_and_tools")
        || callee.ends_with("AgentExecutor.fromAgentAndTools")
}

fn collect_call_and_new_nodes<'a>(tree: &'a Tree, source: &'a str) -> Vec<CallNode<'a>> {
    let src = source.as_bytes();
    let mut out = Vec::new();
    let mut stack = vec![tree.root_node()];

    while let Some(node) = stack.pop() {
        let callee_node = match node.kind() {
            "call" | "call_expression" => node.child_by_field_name("function"),
            "new_expression" => node.child_by_field_name("constructor"),
            _ => None,
        };
        if let Some(func) = callee_node {
            let callee = func.utf8_text(src).unwrap_or("");
            out.push(CallNode {
                node,
                callee,
                start_line: node.start_position().row as u32 + 1,
                callee_end_line: func.end_position().row as u32 + 1,
            });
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

fn collect_excessive_recursion_limits<'a>(
    call: Node<'a>,
    source: &'a str,
    language: Language,
    out: &mut Vec<(Node<'a>, &'static str, u64)>,
) {
    let Some(args) = call.child_by_field_name("arguments") else {
        return;
    };
    let top_children = non_comment_named_children(args);
    let has_top_spread = match language {
        Language::Python => top_children
            .iter()
            .any(|c| matches!(c.kind(), "list_splat" | "dictionary_splat")),
        Language::Typescript | Language::Javascript => top_children.iter().any(|c| {
            c.kind() == "spread_element"
                || (c.kind() == "object"
                    && non_comment_named_children(*c)
                        .iter()
                        .any(|p| p.kind() == "spread_element"))
        }),
        Language::Markdown => false,
    };
    if has_top_spread {
        return;
    }

    let bytes = source.as_bytes();
    let mut stack = vec![args];
    while let Some(node) = stack.pop() {
        if matches!(node.kind(), "call" | "call_expression") {
            if let Some(func) = node.child_by_field_name("function") {
                if let Ok(callee) = func.utf8_text(bytes) {
                    if is_langgraph_exec_callee(callee.trim()) {
                        continue;
                    }
                }
            }
        }
        if matches!(node.kind(), "dictionary" | "object")
            && non_comment_named_children(node)
                .iter()
                .any(|c| matches!(c.kind(), "dictionary_splat" | "spread_element"))
        {
            continue;
        }

        match node.kind() {
            "keyword_argument" if language == Language::Python => {
                if let Some(name) = node
                    .child_by_field_name("name")
                    .and_then(|n| n.utf8_text(bytes).ok())
                    .map(str::trim)
                {
                    if let Some(key) = match name {
                        "recursion_limit" => Some("recursion_limit"),
                        "recursionLimit" => Some("recursionLimit"),
                        _ => None,
                    } {
                        if let Some(val) = node.child_by_field_name("value") {
                            let inner = unwrap_ts_wrappers(val);
                            if let Some(limit) = parse_unsigned_int_literal(inner, source, language)
                            {
                                if limit > MAX_SAFE_LANGGRAPH_RECURSION_LIMIT {
                                    out.push((inner, key, limit));
                                }
                            }
                        }
                        continue;
                    }
                }
            }
            "pair" => {
                if let Some(key) = pair_key_name(node, source) {
                    if let Some(matched_key) = match key {
                        "recursion_limit" => Some("recursion_limit"),
                        "recursionLimit" => Some("recursionLimit"),
                        _ => None,
                    } {
                        if let Some(val) = node.child_by_field_name("value") {
                            let inner = unwrap_ts_wrappers(val);
                            if let Some(limit) = parse_unsigned_int_literal(inner, source, language)
                            {
                                if limit > MAX_SAFE_LANGGRAPH_RECURSION_LIMIT {
                                    out.push((inner, matched_key, limit));
                                }
                            }
                        }
                        continue;
                    }
                }
            }
            _ => {}
        }

        let children = non_comment_named_children(node);
        for child in children.into_iter().rev() {
            stack.push(child);
        }
    }
}

fn plan_langgraph_recursion_limit_unbounded_fix<'a>(
    tree: &'a Tree,
    source: &'a str,
    language: Language,
    finding: &Finding,
    handled: &mut HashSet<(&'static str, usize, usize)>,
    existing_edits: &[TextEdit],
) -> Result<Vec<TextEdit>, String> {
    let calls = collect_call_and_new_nodes(tree, source);
    let call = calls
        .iter()
        .find(|c| {
            c.start_line == finding.line
                && ((c.node.kind() != "new_expression" && is_langgraph_exec_callee(c.callee))
                    || is_agent_executor_callee(c.callee))
                && !handled.contains(&(
                    RULE_LANGGRAPH_RECURSION_LIMIT_UNBOUNDED,
                    c.node.start_byte(),
                    c.node.end_byte(),
                ))
        })
        .or_else(|| {
            calls.iter().find(|c| {
                c.start_line <= finding.line
                    && finding.line <= c.callee_end_line
                    && ((c.node.kind() != "new_expression" && is_langgraph_exec_callee(c.callee))
                        || is_agent_executor_callee(c.callee))
                    && !handled.contains(&(
                        RULE_LANGGRAPH_RECURSION_LIMIT_UNBOUNDED,
                        c.node.start_byte(),
                        c.node.end_byte(),
                    ))
            })
        })
        .ok_or_else(|| {
            "could not locate LangGraph or AgentExecutor call node in AST".to_string()
        })?;

    if call.node.kind() != "new_expression" && is_langgraph_exec_callee(call.callee) {
        let mut targets = Vec::new();
        collect_excessive_recursion_limits(call.node, source, language, &mut targets);
        if targets.is_empty() {
            return Err("no excessive literal recursion_limit (> 50) found; skipping".to_string());
        }
        handled.insert((
            RULE_LANGGRAPH_RECURSION_LIMIT_UNBOUNDED,
            call.node.start_byte(),
            call.node.end_byte(),
        ));
        return Ok(targets
            .into_iter()
            .map(|(val_node, param, old_val)| TextEdit {
                start: val_node.start_byte(),
                end: val_node.end_byte(),
                replacement: CLAMPED_LANGGRAPH_RECURSION_LIMIT_LITERAL.to_string(),
                rule_id: RULE_LANGGRAPH_RECURSION_LIMIT_UNBOUNDED.to_string(),
                description: format!(
                    "clamp {param} from {old_val} to {CLAMPED_LANGGRAPH_RECURSION_LIMIT_LITERAL}"
                ),
            })
            .collect());
    }

    // Branch B: AgentExecutor(...) missing or nullish `max_iterations` / `maxIterations`.
    for existing_key in ["max_iterations", "maxIterations"] {
        if let Some((_, _, val_opt)) =
            find_call_named_arg(source, call.node, language, existing_key)
        {
            if let Some(val) = val_opt {
                let inner = unwrap_ts_wrappers(val);
                if is_nullish_literal(inner, source, language) {
                    handled.insert((
                        RULE_LANGGRAPH_RECURSION_LIMIT_UNBOUNDED,
                        call.node.start_byte(),
                        call.node.end_byte(),
                    ));
                    return Ok(vec![TextEdit {
                        start: inner.start_byte(),
                        end: inner.end_byte(),
                        replacement: DEFAULT_AGENT_EXECUTOR_MAX_ITERATIONS.to_string(),
                        rule_id: RULE_LANGGRAPH_RECURSION_LIMIT_UNBOUNDED.to_string(),
                        description: format!(
                            "replace nullish {existing_key} with {DEFAULT_AGENT_EXECUTOR_MAX_ITERATIONS}"
                        ),
                    }]);
                }
            }
            return Err(format!("{existing_key} already set on AgentExecutor"));
        }
    }

    let (container, is_map) = resolve_call_insert_container(call.node, language)?;
    let (entry_text, desc) = match (language, is_map) {
        (Language::Python, false) => (
            format!("max_iterations={DEFAULT_AGENT_EXECUTOR_MAX_ITERATIONS}"),
            format!("add max_iterations={DEFAULT_AGENT_EXECUTOR_MAX_ITERATIONS}"),
        ),
        (Language::Python, true) => {
            let q = detect_python_dict_quote(container, source);
            (
                format!("{q}max_iterations{q}: {DEFAULT_AGENT_EXECUTOR_MAX_ITERATIONS}"),
                format!("add \"max_iterations\": {DEFAULT_AGENT_EXECUTOR_MAX_ITERATIONS}"),
            )
        }
        (Language::Typescript | Language::Javascript, _) => (
            format!("maxIterations: {DEFAULT_AGENT_EXECUTOR_MAX_ITERATIONS}"),
            format!("add maxIterations: {DEFAULT_AGENT_EXECUTOR_MAX_ITERATIONS}"),
        ),
        (Language::Markdown, _) => return Err("unsupported language".to_string()),
    };

    let edit = choose_non_overlapping_container_insert(
        source,
        container,
        language,
        None,
        &entry_text,
        existing_edits,
        RULE_LANGGRAPH_RECURSION_LIMIT_UNBOUNDED,
        desc,
    )?;

    handled.insert((
        RULE_LANGGRAPH_RECURSION_LIMIT_UNBOUNDED,
        call.node.start_byte(),
        call.node.end_byte(),
    ));
    Ok(vec![edit])
}

// ---------------------------------------------------------------------------
// Autofixer 20: gemini-cached-content-excessive-ttl
// ---------------------------------------------------------------------------

fn is_gemini_cache_create_callee(callee: &str) -> bool {
    callee == "caches.create"
        || callee.ends_with(".caches.create")
        || callee == "CachedContent.create"
        || callee.ends_with(".CachedContent.create")
}

fn parse_python_nonneg_number_for_fix(node: Node<'_>, source: &str) -> Option<f64> {
    let node = unwrap_ts_wrappers(node);
    if !matches!(node.kind(), "integer" | "float") {
        return None;
    }
    let raw = node.utf8_text(source.as_bytes()).ok()?.trim();
    let cleaned: String = raw.chars().filter(|&c| c != '_').collect();
    let val: f64 = cleaned.parse().ok()?;
    if val.is_finite() && val >= 0.0 {
        Some(val)
    } else {
        None
    }
}

/// If `node` is a literal Python `datetime.timedelta(...)` / `timedelta(...)`
/// call whose total duration exceeds 3600s, return its callee text (e.g.
/// `"datetime.timedelta"` or `"timedelta"`).
fn excessive_python_timedelta_callee<'a>(node: Node<'a>, source: &'a str) -> Option<&'a str> {
    if node.kind() != "call" {
        return None;
    }
    let bytes = source.as_bytes();
    let callee = node
        .child_by_field_name("function")?
        .utf8_text(bytes)
        .ok()?
        .trim();
    if callee != "timedelta" && !callee.ends_with(".timedelta") {
        return None;
    }
    let args = node.child_by_field_name("arguments")?;
    let children = non_comment_named_children(args);
    const POSITIONAL_MULTIPLIERS: &[f64] =
        &[86_400.0, 1.0, 0.000_001, 0.001, 60.0, 3_600.0, 604_800.0];

    let mut total_secs = 0.0_f64;
    let mut pos_idx = 0usize;
    for child in children {
        match child.kind() {
            "keyword_argument" => {
                let name = child
                    .child_by_field_name("name")?
                    .utf8_text(bytes)
                    .ok()?
                    .trim();
                let val_node = child.child_by_field_name("value")?;
                let num = parse_python_nonneg_number_for_fix(val_node, source)?;
                let mult = match name {
                    "weeks" => 604_800.0,
                    "days" => 86_400.0,
                    "hours" => 3_600.0,
                    "minutes" => 60.0,
                    "seconds" => 1.0,
                    "milliseconds" => 0.001,
                    "microseconds" => 0.000_001,
                    _ => return None,
                };
                total_secs += num * mult;
            }
            "dictionary_splat" | "list_splat" => return None,
            _ => {
                let mult = *POSITIONAL_MULTIPLIERS.get(pos_idx)?;
                let num = parse_python_nonneg_number_for_fix(child, source)?;
                total_secs += num * mult;
                pos_idx += 1;
            }
        }
    }

    if total_secs > MAX_SAFE_GEMINI_CACHE_TTL_SECS {
        Some(callee)
    } else {
        None
    }
}

enum GeminiConfigTarget<'a> {
    Map(Node<'a>),
    PyCall { call: Node<'a>, args: Node<'a> },
}

fn resolve_gemini_config_target<'a>(
    source: &'a str,
    call: Node<'a>,
    language: Language,
) -> Result<Option<GeminiConfigTarget<'a>>, String> {
    let Some((_, _, cfg_val_opt)) = find_call_named_arg(source, call, language, "config") else {
        return Ok(None);
    };
    let Some(cfg_val) = cfg_val_opt else {
        return Err("shorthand `config` is dynamic; skipping".to_string());
    };
    if is_nullish_literal(cfg_val, source, language) {
        return Ok(None);
    }
    let inner = unwrap_ts_wrappers(cfg_val);
    match language {
        Language::Python => match inner.kind() {
            "dictionary" => {
                if non_comment_named_children(inner)
                    .iter()
                    .any(|c| c.kind() == "dictionary_splat")
                {
                    return Err("config dictionary contains splat; skipping".to_string());
                }
                Ok(Some(GeminiConfigTarget::Map(inner)))
            }
            "call" => {
                let callee = inner
                    .child_by_field_name("function")
                    .and_then(|f| f.utf8_text(source.as_bytes()).ok())
                    .map(str::trim)
                    .unwrap_or("");
                let is_known_cfg = callee == "dict"
                    || callee == "CreateCachedContentConfig"
                    || callee.ends_with(".CreateCachedContentConfig");
                if !is_known_cfg {
                    return Err(format!(
                        "unrecognized config constructor `{callee}`; skipping"
                    ));
                }
                let args = inner
                    .child_by_field_name("arguments")
                    .ok_or_else(|| "config call missing arguments".to_string())?;
                if non_comment_named_children(args)
                    .iter()
                    .any(|c| matches!(c.kind(), "dictionary_splat" | "list_splat"))
                {
                    return Err("config call contains splat; skipping".to_string());
                }
                Ok(Some(GeminiConfigTarget::PyCall { call: inner, args }))
            }
            _ => Err("non-literal `config` argument; skipping for safety".to_string()),
        },
        Language::Typescript | Language::Javascript => {
            if inner.kind() != "object" {
                return Err("non-object `config` argument; skipping for safety".to_string());
            }
            if non_comment_named_children(inner)
                .iter()
                .any(|c| c.kind() == "spread_element")
            {
                return Err("config object contains spread element; skipping".to_string());
            }
            Ok(Some(GeminiConfigTarget::Map(inner)))
        }
        Language::Markdown => Err("unsupported language".to_string()),
    }
}

fn find_gemini_arg<'a>(
    source: &'a str,
    call: Node<'a>,
    cfg: Option<&GeminiConfigTarget<'a>>,
    language: Language,
    key: &str,
) -> Option<Option<Node<'a>>> {
    if let Some(target) = cfg {
        let found = match target {
            GeminiConfigTarget::Map(map) => find_map_pair(*map, source, key).map(|(_, v)| v),
            GeminiConfigTarget::PyCall { call: cfg_call, .. } => {
                find_call_named_arg(source, *cfg_call, language, key).map(|(_, _, v)| v)
            }
        };
        if found.is_some() {
            return found;
        }
    }
    find_call_named_arg(source, call, language, key).map(|(_, _, v)| v)
}

fn plan_gemini_cached_content_excessive_ttl_fix<'a>(
    source: &'a str,
    language: Language,
    finding: &Finding,
    calls: &[CallNode<'a>],
    handled: &mut HashSet<(&'static str, usize, usize)>,
    existing_edits: &[TextEdit],
) -> Result<TextEdit, String> {
    let call = calls
        .iter()
        .find(|c| {
            c.start_line == finding.line
                && is_gemini_cache_create_callee(c.callee)
                && !handled.contains(&(
                    RULE_GEMINI_CACHED_CONTENT_EXCESSIVE_TTL,
                    c.node.start_byte(),
                    c.node.end_byte(),
                ))
        })
        .or_else(|| {
            calls.iter().find(|c| {
                c.start_line <= finding.line
                    && finding.line <= c.callee_end_line
                    && is_gemini_cache_create_callee(c.callee)
                    && !handled.contains(&(
                        RULE_GEMINI_CACHED_CONTENT_EXCESSIVE_TTL,
                        c.node.start_byte(),
                        c.node.end_byte(),
                    ))
            })
        })
        .ok_or_else(|| {
            "could not locate Gemini caches.create / CachedContent.create call node in AST"
                .to_string()
        })?;

    let cfg_target = resolve_gemini_config_target(source, call.node, language)?;

    let edit = if let Some(ttl_val_opt) =
        find_gemini_arg(source, call.node, cfg_target.as_ref(), language, "ttl")
    {
        let Some(ttl_val) = ttl_val_opt else {
            return Err("shorthand `ttl` is dynamic; skipping".to_string());
        };
        let inner = unwrap_ts_wrappers(ttl_val);
        if is_nullish_literal(inner, source, language) {
            TextEdit {
                start: inner.start_byte(),
                end: inner.end_byte(),
                replacement: format!("\"{CLAMPED_GEMINI_CACHE_TTL_STR}\""),
                rule_id: RULE_GEMINI_CACHED_CONTENT_EXCESSIVE_TTL.to_string(),
                description: format!("replace nullish ttl with \"{CLAMPED_GEMINI_CACHE_TTL_STR}\""),
            }
        } else if let Some(s) = plain_simple_string_value(inner, source, language) {
            let Some(secs) = tt_inspect_rules_tier1::rules::gemini_cached_content_excessive_ttl::parse_duration_string_seconds(s) else {
                return Err("unrecognized literal ttl string format; skipping".to_string());
            };
            if secs <= MAX_SAFE_GEMINI_CACHE_TTL_SECS {
                return Err("ttl is already <= 3600s".to_string());
            }
            let replacement =
                replace_string_preserving_quotes(source, inner, CLAMPED_GEMINI_CACHE_TTL_STR)?;
            TextEdit {
                start: inner.start_byte(),
                end: inner.end_byte(),
                replacement,
                rule_id: RULE_GEMINI_CACHED_CONTENT_EXCESSIVE_TTL.to_string(),
                description: format!(
                    "clamp ttl from \"{s}\" to \"{CLAMPED_GEMINI_CACHE_TTL_STR}\""
                ),
            }
        } else if language == Language::Python {
            if let Some(td_callee) = excessive_python_timedelta_callee(inner, source) {
                TextEdit {
                    start: inner.start_byte(),
                    end: inner.end_byte(),
                    replacement: format!("{td_callee}(hours=1)"),
                    rule_id: RULE_GEMINI_CACHED_CONTENT_EXCESSIVE_TTL.to_string(),
                    description: format!("clamp ttl timedelta to {td_callee}(hours=1)"),
                }
            } else if let Some(secs) = parse_unsigned_int_literal(inner, source, language) {
                if (secs as f64) <= MAX_SAFE_GEMINI_CACHE_TTL_SECS {
                    return Err("ttl is already <= 3600".to_string());
                }
                TextEdit {
                    start: inner.start_byte(),
                    end: inner.end_byte(),
                    replacement: "3600".to_string(),
                    rule_id: RULE_GEMINI_CACHED_CONTENT_EXCESSIVE_TTL.to_string(),
                    description: format!("clamp ttl from {secs} to 3600"),
                }
            } else {
                return Err("non-literal ttl expression; skipping for safety".to_string());
            }
        } else if let Some(secs) = parse_unsigned_int_literal(inner, source, language) {
            if (secs as f64) <= MAX_SAFE_GEMINI_CACHE_TTL_SECS {
                return Err("ttl is already <= 3600".to_string());
            }
            TextEdit {
                start: inner.start_byte(),
                end: inner.end_byte(),
                replacement: "3600".to_string(),
                rule_id: RULE_GEMINI_CACHED_CONTENT_EXCESSIVE_TTL.to_string(),
                description: format!("clamp ttl from {secs} to 3600"),
            }
        } else {
            return Err("non-literal ttl expression; skipping for safety".to_string());
        }
    } else {
        // Guard: skip if `expire_time` / `expireTime` is already set.
        for exp_key in ["expire_time", "expireTime"] {
            if let Some(val_opt) =
                find_gemini_arg(source, call.node, cfg_target.as_ref(), language, exp_key)
            {
                if val_opt.is_none_or(|v| !is_nullish_literal(v, source, language)) {
                    return Err(format!("{exp_key} is already set on cache call"));
                }
            }
        }

        let (container, is_map) = match cfg_target {
            Some(GeminiConfigTarget::Map(map)) => (map, true),
            Some(GeminiConfigTarget::PyCall { args, .. }) => (args, false),
            None => resolve_call_insert_container(call.node, language)?,
        };

        let (entry_text, desc) = match (language, is_map) {
            (Language::Python, false) => (
                format!("ttl=\"{CLAMPED_GEMINI_CACHE_TTL_STR}\""),
                format!("add ttl=\"{CLAMPED_GEMINI_CACHE_TTL_STR}\""),
            ),
            (Language::Python, true) => {
                let q = detect_python_dict_quote(container, source);
                (
                    format!("{q}ttl{q}: {q}{CLAMPED_GEMINI_CACHE_TTL_STR}{q}"),
                    format!("add \"ttl\": \"{CLAMPED_GEMINI_CACHE_TTL_STR}\""),
                )
            }
            (Language::Typescript | Language::Javascript, _) => (
                format!("ttl: \"{CLAMPED_GEMINI_CACHE_TTL_STR}\""),
                format!("add ttl: \"{CLAMPED_GEMINI_CACHE_TTL_STR}\""),
            ),
            (Language::Markdown, _) => return Err("unsupported language".to_string()),
        };

        choose_non_overlapping_container_insert(
            source,
            container,
            language,
            None,
            &entry_text,
            existing_edits,
            RULE_GEMINI_CACHED_CONTENT_EXCESSIVE_TTL,
            desc,
        )?
    };

    handled.insert((
        RULE_GEMINI_CACHED_CONTENT_EXCESSIVE_TTL,
        call.node.start_byte(),
        call.node.end_byte(),
    ));
    Ok(edit)
}

// ---------------------------------------------------------------------------
// Autofixer 21: openai-responses-unbounded-tool-calls
// ---------------------------------------------------------------------------

fn plan_openai_responses_unbounded_tool_calls_fix<'a>(
    source: &'a str,
    language: Language,
    finding: &Finding,
    calls: &[CallNode<'a>],
    handled: &mut HashSet<(&'static str, usize, usize)>,
    existing_edits: &[TextEdit],
) -> Result<TextEdit, String> {
    let call = calls
        .iter()
        .find(|c| {
            c.start_line == finding.line
                && c.callee.ends_with("responses.create")
                && !handled.contains(&(
                    RULE_OPENAI_RESPONSES_UNBOUNDED_TOOL_CALLS,
                    c.node.start_byte(),
                    c.node.end_byte(),
                ))
        })
        .or_else(|| {
            calls.iter().find(|c| {
                c.start_line <= finding.line
                    && finding.line <= c.callee_end_line
                    && c.callee.ends_with("responses.create")
                    && !handled.contains(&(
                        RULE_OPENAI_RESPONSES_UNBOUNDED_TOOL_CALLS,
                        c.node.start_byte(),
                        c.node.end_byte(),
                    ))
            })
        })
        .ok_or_else(|| {
            "could not locate OpenAI responses.create call node for max_tool_calls".to_string()
        })?;

    let edit = match find_call_named_arg(source, call.node, language, "max_tool_calls") {
        Some((_, _, Some(val))) => {
            let inner = unwrap_ts_wrappers(val);
            if let Some(limit) = parse_unsigned_int_literal(inner, source, language) {
                if limit > MAX_SAFE_OPENAI_TOOL_CALLS {
                    TextEdit {
                        start: inner.start_byte(),
                        end: inner.end_byte(),
                        replacement: CLAMPED_OPENAI_TOOL_CALLS_LITERAL.to_string(),
                        rule_id: RULE_OPENAI_RESPONSES_UNBOUNDED_TOOL_CALLS.to_string(),
                        description: format!(
                            "clamp max_tool_calls from {limit} to {CLAMPED_OPENAI_TOOL_CALLS_LITERAL}"
                        ),
                    }
                } else {
                    return Err("max_tool_calls is already <= 25".to_string());
                }
            } else if is_nullish_literal(inner, source, language) {
                TextEdit {
                    start: inner.start_byte(),
                    end: inner.end_byte(),
                    replacement: CLAMPED_OPENAI_TOOL_CALLS_LITERAL.to_string(),
                    rule_id: RULE_OPENAI_RESPONSES_UNBOUNDED_TOOL_CALLS.to_string(),
                    description: format!(
                        "replace nullish max_tool_calls with {CLAMPED_OPENAI_TOOL_CALLS_LITERAL}"
                    ),
                }
            } else {
                return Err(
                    "non-literal max_tool_calls expression; skipping for safety".to_string()
                );
            }
        }
        Some((_, _, None)) => {
            return Err("shorthand max_tool_calls is dynamic; skipping for safety".to_string());
        }
        None => {
            let (container, is_map) = resolve_call_insert_container(call.node, language)?;
            let (entry_text, desc) = match (language, is_map) {
                (Language::Python, false) => (
                    format!("max_tool_calls={CLAMPED_OPENAI_TOOL_CALLS_LITERAL}"),
                    format!("add max_tool_calls={CLAMPED_OPENAI_TOOL_CALLS_LITERAL}"),
                ),
                (Language::Python, true) => {
                    let q = detect_python_dict_quote(container, source);
                    (
                        format!("{q}max_tool_calls{q}: {CLAMPED_OPENAI_TOOL_CALLS_LITERAL}"),
                        format!("add \"max_tool_calls\": {CLAMPED_OPENAI_TOOL_CALLS_LITERAL}"),
                    )
                }
                (Language::Typescript | Language::Javascript, _) => (
                    format!("max_tool_calls: {CLAMPED_OPENAI_TOOL_CALLS_LITERAL}"),
                    format!("add max_tool_calls: {CLAMPED_OPENAI_TOOL_CALLS_LITERAL}"),
                ),
                (Language::Markdown, _) => return Err("unsupported language".to_string()),
            };
            let preferred_anchor = find_call_named_arg(source, call.node, language, "tools")
                .map(|(_, entry, _)| entry);
            choose_non_overlapping_container_insert(
                source,
                container,
                language,
                preferred_anchor,
                &entry_text,
                existing_edits,
                RULE_OPENAI_RESPONSES_UNBOUNDED_TOOL_CALLS,
                desc,
            )?
        }
    };

    handled.insert((
        RULE_OPENAI_RESPONSES_UNBOUNDED_TOOL_CALLS,
        call.node.start_byte(),
        call.node.end_byte(),
    ));
    Ok(edit)
}

// ---------------------------------------------------------------------------
// Autofixer 22: openai-web-search-high-context-size
// ---------------------------------------------------------------------------

fn is_web_search_tool_type_str(t: &str) -> bool {
    t == "web_search" || t.starts_with("web_search_preview")
}

fn find_high_search_context_val_in_map<'a>(
    map: Node<'a>,
    source: &'a str,
    language: Language,
) -> Option<Node<'a>> {
    let (_, Some(val)) = find_map_pair(map, source, "search_context_size")? else {
        return None;
    };
    let inner = unwrap_ts_wrappers(val);
    let text = plain_simple_string_value(inner, source, language)?;
    text.eq_ignore_ascii_case("high").then_some(inner)
}

fn find_high_search_context_val_in_py_dict_call<'a>(
    call: Node<'a>,
    source: &'a str,
    require_web_search_type: bool,
) -> Option<Node<'a>> {
    let bytes = source.as_bytes();
    let func = call.child_by_field_name("function")?;
    if func.utf8_text(bytes).ok().map(str::trim) != Some("dict") {
        return None;
    }
    let args = call.child_by_field_name("arguments")?;
    let mut is_web_search = !require_web_search_type;
    let mut high_val = None;

    for child in non_comment_named_children(args) {
        if child.kind() != "keyword_argument" {
            continue;
        }
        let Some(name) = child
            .child_by_field_name("name")
            .and_then(|n| n.utf8_text(bytes).ok())
            .map(str::trim)
        else {
            continue;
        };
        let Some(val) = child.child_by_field_name("value") else {
            continue;
        };
        if name == "type" && require_web_search_type {
            if plain_simple_string_value(val, source, Language::Python)
                .is_some_and(is_web_search_tool_type_str)
            {
                is_web_search = true;
            }
        } else if name == "search_context_size"
            && plain_simple_string_value(val, source, Language::Python)
                .is_some_and(|s| s.eq_ignore_ascii_case("high"))
        {
            high_val = Some(val);
        }
    }

    if is_web_search {
        high_val
    } else {
        None
    }
}

fn plan_openai_web_search_high_context_size_fix<'a>(
    tree: &'a Tree,
    source: &'a str,
    language: Language,
    finding: &Finding,
    handled: &mut HashSet<(&'static str, usize, usize)>,
) -> Result<TextEdit, String> {
    let bytes = source.as_bytes();
    let mut candidates: Vec<Node<'a>> = Vec::new();
    let mut stack = vec![tree.root_node()];

    while let Some(node) = stack.pop() {
        let is_map = match language {
            Language::Python => node.kind() == "dictionary",
            Language::Typescript | Language::Javascript => node.kind() == "object",
            Language::Markdown => false,
        };

        if is_map {
            if let Some((_, Some(type_val))) = find_map_pair(node, source, "type") {
                if plain_simple_string_value(type_val, source, language)
                    .is_some_and(is_web_search_tool_type_str)
                {
                    if let Some(val_node) =
                        find_high_search_context_val_in_map(node, source, language)
                    {
                        candidates.push(val_node);
                    }
                }
            }
        }

        if language == Language::Python && node.kind() == "call" {
            if let Some(val_node) = find_high_search_context_val_in_py_dict_call(node, source, true)
            {
                candidates.push(val_node);
            }
        }

        let web_search_opts_val = match node.kind() {
            "keyword_argument" if language == Language::Python => node
                .child_by_field_name("name")
                .and_then(|n| n.utf8_text(bytes).ok())
                .filter(|n| n.trim() == "web_search_options")
                .and_then(|_| node.child_by_field_name("value")),
            "pair" => pair_key_name(node, source)
                .filter(|&k| k == "web_search_options")
                .and_then(|_| node.child_by_field_name("value")),
            _ => None,
        };

        if let Some(opts_val) = web_search_opts_val {
            let inner = unwrap_ts_wrappers(opts_val);
            let inner_is_map = match language {
                Language::Python => inner.kind() == "dictionary",
                Language::Typescript | Language::Javascript => inner.kind() == "object",
                Language::Markdown => false,
            };
            if inner_is_map {
                if let Some(val_node) = find_high_search_context_val_in_map(inner, source, language)
                {
                    candidates.push(val_node);
                }
            } else if language == Language::Python && inner.kind() == "call" {
                if let Some(val_node) =
                    find_high_search_context_val_in_py_dict_call(inner, source, false)
                {
                    candidates.push(val_node);
                }
            }
        }

        let children = non_comment_named_children(node);
        for child in children.into_iter().rev() {
            stack.push(child);
        }
    }

    candidates.sort_by_key(|n| (n.start_byte(), n.end_byte()));
    let target = candidates
        .into_iter()
        .find(|n| {
            n.start_position().row as u32 + 1 == finding.line
                && !handled.contains(&(
                    RULE_OPENAI_WEB_SEARCH_HIGH_CONTEXT_SIZE,
                    n.start_byte(),
                    n.end_byte(),
                ))
        })
        .ok_or_else(|| {
            "could not locate literal `search_context_size: \"high\"` node in AST".to_string()
        })?;

    let replacement = replace_string_preserving_quotes(source, target, "medium")?;
    handled.insert((
        RULE_OPENAI_WEB_SEARCH_HIGH_CONTEXT_SIZE,
        target.start_byte(),
        target.end_byte(),
    ));

    Ok(TextEdit {
        start: target.start_byte(),
        end: target.end_byte(),
        replacement,
        rule_id: RULE_OPENAI_WEB_SEARCH_HIGH_CONTEXT_SIZE.to_string(),
        description: "lower web search search_context_size from \"high\" to \"medium\"".to_string(),
    })
}

// ---------------------------------------------------------------------------
// Autofixer 23: anthropic-effort-max-or-high
// ---------------------------------------------------------------------------

fn plan_anthropic_effort_max_or_high_fix<'a>(
    source: &'a str,
    language: Language,
    finding: &Finding,
    calls: &[CallNode<'a>],
    handled: &mut HashSet<(&'static str, usize, usize)>,
) -> Result<TextEdit, String> {
    let call = calls
        .iter()
        .find(|c| {
            c.start_line == finding.line
                && (c.callee.ends_with("messages.create") || c.callee.ends_with("messages.stream"))
                && !handled.contains(&(
                    RULE_ANTHROPIC_EFFORT_MAX_OR_HIGH,
                    c.node.start_byte(),
                    c.node.end_byte(),
                ))
        })
        .or_else(|| {
            calls.iter().find(|c| {
                c.start_line <= finding.line
                    && finding.line <= c.callee_end_line
                    && (c.callee.ends_with("messages.create")
                        || c.callee.ends_with("messages.stream"))
                    && !handled.contains(&(
                        RULE_ANTHROPIC_EFFORT_MAX_OR_HIGH,
                        c.node.start_byte(),
                        c.node.end_byte(),
                    ))
            })
        })
        .ok_or_else(|| "could not locate Anthropic messages call node in AST".to_string())?;

    let Some((_, _, Some(cfg_val))) =
        find_call_named_arg(source, call.node, language, "output_config")
    else {
        return Err("could not locate inline `output_config` argument".to_string());
    };

    let inner = unwrap_ts_wrappers(cfg_val);
    let bytes = source.as_bytes();
    let eff_val = match language {
        Language::Python => {
            if inner.kind() == "dictionary" {
                if non_comment_named_children(inner)
                    .iter()
                    .any(|c| c.kind() == "dictionary_splat")
                {
                    return Err("`output_config` dict contains splat; skipping".to_string());
                }
                find_map_pair(inner, source, "effort")
                    .and_then(|(_, v)| v)
                    .ok_or_else(|| "could not locate `effort` in output_config".to_string())?
            } else if inner.kind() == "call"
                && inner
                    .child_by_field_name("function")
                    .and_then(|f| f.utf8_text(bytes).ok())
                    .map(str::trim)
                    == Some("dict")
            {
                find_call_named_arg(source, inner, Language::Python, "effort")
                    .and_then(|(_, _, v)| v)
                    .ok_or_else(|| "could not locate `effort` in dict()".to_string())?
            } else {
                return Err("non-literal `output_config`; skipping for safety".to_string());
            }
        }
        Language::Typescript | Language::Javascript => {
            if inner.kind() != "object" {
                return Err("non-literal `output_config`; skipping for safety".to_string());
            }
            if non_comment_named_children(inner)
                .iter()
                .any(|c| c.kind() == "spread_element")
            {
                return Err("`output_config` object contains spread; skipping".to_string());
            }
            find_map_pair(inner, source, "effort")
                .and_then(|(_, v)| v)
                .ok_or_else(|| "could not locate `effort` in output_config".to_string())?
        }
        Language::Markdown => return Err("unsupported language".to_string()),
    };

    let eff_inner = unwrap_ts_wrappers(eff_val);
    let Some(old_val) = plain_simple_string_value(eff_inner, source, language) else {
        return Err("non-literal `output_config.effort`; skipping for safety".to_string());
    };
    if !old_val.eq_ignore_ascii_case("high") && !old_val.eq_ignore_ascii_case("max") {
        return Err(format!(
            "`output_config.effort` is \"{old_val}\", not \"high\" or \"max\""
        ));
    }

    let replacement = replace_string_preserving_quotes(source, eff_inner, "medium")?;
    handled.insert((
        RULE_ANTHROPIC_EFFORT_MAX_OR_HIGH,
        call.node.start_byte(),
        call.node.end_byte(),
    ));

    Ok(TextEdit {
        start: eff_inner.start_byte(),
        end: eff_inner.end_byte(),
        replacement,
        rule_id: RULE_ANTHROPIC_EFFORT_MAX_OR_HIGH.to_string(),
        description: format!("lower output_config.effort from \"{old_val}\" to \"medium\""),
    })
}

// ---------------------------------------------------------------------------
// Autofixer 24: cache-openai-volatile-prompt-cache-key
// ---------------------------------------------------------------------------

fn is_simple_receiver_chain(node: Node<'_>, language: Language) -> bool {
    let inner = unwrap_ts_wrappers(node);
    match inner.kind() {
        "identifier" | "this" | "super" => true,
        "attribute" if language == Language::Python => inner
            .child_by_field_name("object")
            .is_some_and(|o| is_simple_receiver_chain(o, language)),
        "member_expression" if language != Language::Python => inner
            .child_by_field_name("object")
            .is_some_and(|o| is_simple_receiver_chain(o, language)),
        _ => false,
    }
}

fn is_static_literal_arg(node: Node<'_>, source: &str, language: Language) -> bool {
    let inner = unwrap_ts_wrappers(node);
    match inner.kind() {
        "integer" | "float" | "number" | "true" | "false" | "none" | "null" | "undefined" => true,
        "string" | "template_string" => {
            plain_simple_string_value(inner, source, language).is_some()
        }
        "unary_operator" | "unary_expression" => non_comment_named_children(inner)
            .first()
            .is_some_and(|c| is_static_literal_arg(*c, source, language)),
        "keyword_argument" if language == Language::Python => inner
            .child_by_field_name("value")
            .is_some_and(|v| is_static_literal_arg(v, source, language)),
        _ => false,
    }
}

/// Returns `true` ONLY when `node` is a purely volatile expression matching the
/// rule's exact volatile identifier/member list (with zero non-volatile dynamic
/// identifiers such as `tenant_id`, `org_id`, `user_id`, or `workspaceId`).
fn is_purely_volatile_cache_key_expr(node: Node<'_>, source: &str, language: Language) -> bool {
    use tt_inspect_rules_tier1::rules::cache_openai_volatile_prompt_cache_key::{
        is_volatile_identifier, match_volatile_member,
    };

    let inner = unwrap_ts_wrappers(node);
    if inner.has_error() {
        return false;
    }
    let bytes = source.as_bytes();

    match inner.kind() {
        "identifier" => inner
            .utf8_text(bytes)
            .ok()
            .is_some_and(|id| is_volatile_identifier(id.trim())),
        "attribute" if language == Language::Python => {
            let Some(obj) = inner.child_by_field_name("object") else {
                return false;
            };
            let Some(attr) = inner.child_by_field_name("attribute") else {
                return false;
            };
            let obj_text = obj.utf8_text(bytes).unwrap_or("").trim();
            let attr_text = attr.utf8_text(bytes).unwrap_or("").trim();
            if match_volatile_member(obj_text, attr_text).is_some() {
                return is_simple_receiver_chain(obj, language)
                    || is_purely_volatile_cache_key_expr(obj, source, language);
            }
            is_purely_volatile_cache_key_expr(obj, source, language)
        }
        "member_expression" if language != Language::Python => {
            let Some(obj) = inner.child_by_field_name("object") else {
                return false;
            };
            let Some(prop) = inner.child_by_field_name("property") else {
                return false;
            };
            let obj_text = obj.utf8_text(bytes).unwrap_or("").trim();
            let prop_text = prop.utf8_text(bytes).unwrap_or("").trim();
            if match_volatile_member(obj_text, prop_text).is_some() {
                return is_simple_receiver_chain(obj, language)
                    || is_purely_volatile_cache_key_expr(obj, source, language);
            }
            is_purely_volatile_cache_key_expr(obj, source, language)
        }
        "new_expression" if language != Language::Python => {
            let Some(ctor) = inner.child_by_field_name("constructor") else {
                return false;
            };
            if ctor.utf8_text(bytes).ok().map(str::trim) != Some("Date") {
                return false;
            }
            inner
                .child_by_field_name("arguments")
                .is_none_or(|a| non_comment_named_children(a).is_empty())
        }
        "call" | "call_expression" => {
            let Some(func) = inner.child_by_field_name("function") else {
                return false;
            };
            let Some(args) = inner.child_by_field_name("arguments") else {
                return false;
            };
            let arg_children = non_comment_named_children(args);
            let func_text = func.utf8_text(bytes).unwrap_or("").trim();

            // Pure coercion wrappers like `str(time.time())`, `int(time.time())`, `String(Date.now())`.
            if matches!(
                func_text,
                "str" | "int" | "float" | "hex" | "round" | "String" | "Number"
            ) {
                return arg_children.len() == 1
                    && is_purely_volatile_cache_key_expr(arg_children[0], source, language);
            }

            is_purely_volatile_cache_key_expr(func, source, language)
                && arg_children
                    .iter()
                    .all(|&a| is_static_literal_arg(a, source, language))
        }
        "subscript" if language == Language::Python => {
            let Some(val) = inner.child_by_field_name("value") else {
                return false;
            };
            if !is_purely_volatile_cache_key_expr(val, source, language) {
                return false;
            }
            let Some(sub) = inner.child_by_field_name("subscript") else {
                return false;
            };
            if sub.kind() == "slice" {
                non_comment_named_children(sub)
                    .iter()
                    .all(|&c| is_static_literal_arg(c, source, language))
            } else {
                is_static_literal_arg(sub, source, language)
            }
        }
        _ => false,
    }
}

fn flatten_plus_concat<'a>(
    node: Node<'a>,
    source: &'a str,
    language: Language,
    out: &mut Vec<Node<'a>>,
) -> bool {
    let inner = unwrap_ts_wrappers(node);
    let is_bin = match language {
        Language::Python => inner.kind() == "binary_operator",
        Language::Typescript | Language::Javascript => inner.kind() == "binary_expression",
        Language::Markdown => false,
    };
    if is_bin {
        let is_plus = inner
            .child_by_field_name("operator")
            .and_then(|op| op.utf8_text(source.as_bytes()).ok())
            .map(str::trim)
            == Some("+");
        if !is_plus {
            return false;
        }
        let Some(left) = inner.child_by_field_name("left") else {
            return false;
        };
        let Some(right) = inner.child_by_field_name("right") else {
            return false;
        };
        return flatten_plus_concat(left, source, language, out)
            && flatten_plus_concat(right, source, language, out);
    }
    out.push(inner);
    true
}

fn ends_with_version_suffix(kebab: &str) -> bool {
    kebab
        .rsplit_once("-v")
        .is_some_and(|(_, tail)| !tail.is_empty() && tail.bytes().all(|b| b.is_ascii_digit()))
}

fn build_stable_key_from_prefix(leading_prefix: &str, path: &Path, ordinal: &mut usize) -> String {
    let mut base = sanitize_kebab(leading_prefix);
    if base.len() > 48 {
        base.truncate(48);
        base = base.trim_end_matches('-').to_string();
    }
    if base.is_empty() {
        let key = derive_prompt_cache_key(path, *ordinal);
        *ordinal += 1;
        key
    } else if ends_with_version_suffix(&base) {
        base
    } else {
        format!("{base}-v1")
    }
}

fn extract_volatile_cache_key_prefix_and_quote(
    val: Node<'_>,
    source: &str,
    language: Language,
) -> Result<(String, char), String> {
    let inner = unwrap_ts_wrappers(val);
    if inner.has_error() {
        return Err("syntax error in prompt_cache_key expression; skipping".to_string());
    }
    let bytes = source.as_bytes();

    // Case 1: Python f-string.
    if language == Language::Python && inner.kind() == "string" {
        let raw = inner
            .utf8_text(bytes)
            .map_err(|_| "non-UTF-8 prompt_cache_key string".to_string())?;
        let parsed = parse_python_string_literal(raw)?;
        if !parsed.is_f {
            return Err("not an interpolated f-string; skipping".to_string());
        }
        let quote_char = if parsed.delim.starts_with('\'') {
            '\''
        } else {
            '"'
        };

        let mut string_start_end = None;
        let mut interps: Vec<Node<'_>> = Vec::new();
        for child in non_comment_named_children(inner) {
            match child.kind() {
                "string_start" => string_start_end = Some(child.end_byte()),
                "interpolation" => interps.push(child),
                _ => {}
            }
        }
        if interps.is_empty() {
            return Err("f-string has no interpolations; skipping".to_string());
        }

        for interp in &interps {
            let expr = interp
                .child_by_field_name("expression")
                .or_else(|| {
                    non_comment_named_children(*interp)
                        .into_iter()
                        .find(|c| !matches!(c.kind(), "format_specifier" | "type_conversion"))
                })
                .ok_or_else(|| "could not parse f-string interpolation expression".to_string())?;
            if !is_purely_volatile_cache_key_expr(expr, source, language) {
                return Err(
                    "prompt_cache_key interpolates non-volatile dynamic identifier (e.g. tenant/org scope); skipping for safety"
                        .to_string(),
                );
            }
        }

        let start_pos = string_start_end.unwrap_or(inner.start_byte());
        let first_interp_start = interps[0].start_byte();
        let leading = if first_interp_start >= start_pos {
            source[start_pos..first_interp_start].to_string()
        } else {
            String::new()
        };
        return Ok((leading, quote_char));
    }

    // Case 2: JS/TS template literal.
    if matches!(language, Language::Typescript | Language::Javascript)
        && inner.kind() == "template_string"
    {
        if inner
            .parent()
            .is_some_and(|p| p.kind() == "call_expression")
        {
            return Err("tagged template literal; skipping for safety".to_string());
        }
        let subs: Vec<Node<'_>> = non_comment_named_children(inner)
            .into_iter()
            .filter(|c| c.kind() == "template_substitution")
            .collect();
        if subs.is_empty() {
            return Err("template literal has no substitutions; skipping".to_string());
        }
        for sub in &subs {
            let sub_children = non_comment_named_children(*sub);
            if sub_children.len() != 1
                || !is_purely_volatile_cache_key_expr(sub_children[0], source, language)
            {
                return Err(
                    "prompt_cache_key interpolates non-volatile dynamic identifier (e.g. tenant/org scope); skipping for safety"
                        .to_string(),
                );
            }
        }
        let body_start = inner.start_byte() + 1;
        let first_sub_start = subs[0].start_byte();
        let leading = if first_sub_start >= body_start {
            source[body_start..first_sub_start].to_string()
        } else {
            String::new()
        };
        return Ok((leading, '"'));
    }

    // Case 3: Binary `+` concatenation.
    let is_bin = match language {
        Language::Python => inner.kind() == "binary_operator",
        Language::Typescript | Language::Javascript => inner.kind() == "binary_expression",
        Language::Markdown => false,
    };
    if is_bin {
        let mut parts = Vec::new();
        if !flatten_plus_concat(inner, source, language, &mut parts) || parts.is_empty() {
            return Err("non-additive binary expression in prompt_cache_key; skipping".to_string());
        }
        let mut leading = String::new();
        let mut seen_dynamic = false;
        let mut quote_char = '"';
        let mut captured_quote = false;

        for part in parts {
            if let Some(static_str) = plain_simple_string_value(part, source, language) {
                if !captured_quote {
                    if let Ok(raw) = part.utf8_text(bytes) {
                        if raw.trim().starts_with('\'') {
                            quote_char = '\'';
                        }
                    }
                    captured_quote = true;
                }
                if !seen_dynamic {
                    leading.push_str(static_str);
                }
            } else if is_purely_volatile_cache_key_expr(part, source, language) {
                seen_dynamic = true;
            } else {
                return Err(
                    "prompt_cache_key concatenates non-volatile dynamic identifier (e.g. tenant/org scope); skipping for safety"
                        .to_string(),
                );
            }
        }

        if !seen_dynamic {
            return Err("concatenation has no volatile dynamic sub-expression".to_string());
        }
        return Ok((leading, quote_char));
    }

    // Case 4: Standalone purely-volatile expression (e.g. `str(uuid.uuid4())`, `crypto.randomUUID()`).
    if is_purely_volatile_cache_key_expr(inner, source, language) {
        return Ok((String::new(), '"'));
    }

    Err(
        "prompt_cache_key uses non-volatile or complex dynamic expression; skipping for manual review"
            .to_string(),
    )
}

fn plan_openai_volatile_prompt_cache_key_fix<'a>(
    tree: &'a Tree,
    source: &'a str,
    language: Language,
    path: &Path,
    finding: &Finding,
    handled: &mut HashSet<(&'static str, usize, usize)>,
    ordinal: &mut usize,
) -> Result<TextEdit, String> {
    let bytes = source.as_bytes();
    let mut matches: Vec<(u32, Node<'a>)> = Vec::new();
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
            let entry_line = node.start_position().row as u32 + 1;
            matches.push((entry_line, val));
            continue;
        }

        let children = non_comment_named_children(node);
        for child in children.into_iter().rev() {
            stack.push(child);
        }
    }

    matches.sort_by_key(|(_, n)| (n.start_byte(), n.end_byte()));
    let (_, val_node) = matches
        .into_iter()
        .find(|(line, val)| {
            *line == finding.line
                && !handled.contains(&(
                    RULE_OPENAI_VOLATILE_PROMPT_CACHE_KEY,
                    val.start_byte(),
                    val.end_byte(),
                ))
        })
        .ok_or_else(|| {
            "could not locate volatile `prompt_cache_key` value node in AST".to_string()
        })?;

    let (leading_prefix, quote_char) =
        extract_volatile_cache_key_prefix_and_quote(val_node, source, language)?;
    let stable_key = build_stable_key_from_prefix(&leading_prefix, path, ordinal);
    let replacement = format!("{quote_char}{stable_key}{quote_char}");

    handled.insert((
        RULE_OPENAI_VOLATILE_PROMPT_CACHE_KEY,
        val_node.start_byte(),
        val_node.end_byte(),
    ));

    Ok(TextEdit {
        start: val_node.start_byte(),
        end: val_node.end_byte(),
        replacement,
        rule_id: RULE_OPENAI_VOLATILE_PROMPT_CACHE_KEY.to_string(),
        description: format!("replace volatile prompt_cache_key with stable \"{stable_key}\""),
    })
}

// ---------------------------------------------------------------------------
// Autofixer 25: prompt-dynamic-prefix-breaks-cache
// ---------------------------------------------------------------------------

fn dynamic_prefix_volatile_token_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)(datetime|utcnow|now\b|today|timestamp|uuid|random|date\.|time\.|date\.now|toisostring)",
        )
        .expect("dynamic prefix volatile token regex is valid")
    })
}

fn rewrite_python_dynamic_prefix_fstring(source: &str, node: Node<'_>) -> Result<String, String> {
    if node.has_error() || node.kind() != "string" {
        return Err("node is not a valid Python string literal".to_string());
    }
    let bytes = source.as_bytes();
    let raw = node
        .utf8_text(bytes)
        .map_err(|_| "non-UTF-8 string literal".to_string())?;
    let parsed = parse_python_string_literal(raw)?;
    if !parsed.is_f {
        return Err("string is not an f-string".to_string());
    }

    let mut string_start: Option<Node<'_>> = None;
    let mut string_end: Option<Node<'_>> = None;
    let mut content_children: Vec<Node<'_>> = Vec::new();
    for child in non_comment_named_children(node) {
        match child.kind() {
            "string_start" => string_start = Some(child),
            "string_end" => string_end = Some(child),
            _ => content_children.push(child),
        }
    }

    let (Some(start_node), Some(end_node)) = (string_start, string_end) else {
        return Err("Python f-string missing start/end delimiter nodes".to_string());
    };

    // Find first non-whitespace content child; it MUST be a volatile interpolation.
    let first_sig = content_children.into_iter().find(|c| {
        if c.kind() == "string_content" {
            !c.utf8_text(bytes).unwrap_or("").trim().is_empty()
        } else {
            true
        }
    });
    let Some(first_interp) = first_sig.filter(|c| c.kind() == "interpolation") else {
        return Err("first content child of f-string is not a volatile interpolation".to_string());
    };

    let interp_text = first_interp
        .utf8_text(bytes)
        .map_err(|_| "non-UTF-8 interpolation".to_string())?;
    if !dynamic_prefix_volatile_token_regex().is_match(interp_text) {
        return Err("leading interpolation is not a recognized volatile token".to_string());
    }

    let tail_raw = &source[first_interp.end_byte()..end_node.start_byte()];
    let trimmed_start = tail_raw.trim_start();
    let after_esc_nl = if !parsed.is_raw {
        trimmed_start.strip_prefix("\\n").unwrap_or(trimmed_start)
    } else {
        trimmed_start
    };
    let static_body = after_esc_nl.trim_start().trim_end_matches([' ', '\t']);

    if static_body.is_empty() {
        return Err("no static text follows leading volatile interpolation; skipping".to_string());
    }
    if static_body.starts_with('{') {
        return Err(
            "multiple consecutive leading interpolations; skipping for manual review".to_string(),
        );
    }
    if ends_with_odd_backslashes(static_body) {
        return Err("static body ends with dangling backslash; skipping".to_string());
    }
    if parsed.delim.len() == 3 {
        let q = parsed.delim.chars().next().unwrap();
        if static_body.starts_with(q) || interp_text.ends_with(q) {
            return Err("triple-quoted reorder hits boundary quote; skipping".to_string());
        }
    }

    let start_text = start_node.utf8_text(bytes).unwrap_or("f\"");
    let end_text = end_node.utf8_text(bytes).unwrap_or("\"");
    Ok(format!("{start_text}{static_body} {interp_text}{end_text}"))
}

fn rewrite_js_dynamic_prefix_template(source: &str, node: Node<'_>) -> Result<String, String> {
    if node.has_error() || node.kind() != "template_string" {
        return Err("node is not a valid JS/TS template string".to_string());
    }
    if node.parent().is_some_and(|p| p.kind() == "call_expression") {
        return Err("tagged template literal; skipping for safety".to_string());
    }
    let bytes = source.as_bytes();
    let raw = node
        .utf8_text(bytes)
        .map_err(|_| "non-UTF-8 template literal".to_string())?;
    if !(raw.starts_with('`') && raw.ends_with('`') && raw.len() >= 2) {
        return Err("malformed template string".to_string());
    }

    let first_sig = non_comment_named_children(node).into_iter().find(|c| {
        if c.kind() == "string_fragment" {
            !c.utf8_text(bytes).unwrap_or("").trim().is_empty()
        } else {
            true
        }
    });
    let Some(first_sub) = first_sig.filter(|c| c.kind() == "template_substitution") else {
        return Err("first child of template literal is not a volatile substitution".to_string());
    };

    let sub_text = first_sub
        .utf8_text(bytes)
        .map_err(|_| "non-UTF-8 template substitution".to_string())?;
    if !dynamic_prefix_volatile_token_regex().is_match(sub_text) {
        return Err("leading template substitution is not a recognized volatile token".to_string());
    }

    let tail_raw = &source[first_sub.end_byte()..node.end_byte() - 1];
    let trimmed_start = tail_raw.trim_start();
    let after_esc_nl = trimmed_start.strip_prefix("\\n").unwrap_or(trimmed_start);
    let static_body = after_esc_nl.trim_start().trim_end_matches([' ', '\t']);

    if static_body.is_empty() {
        return Err("no static text follows leading volatile substitution; skipping".to_string());
    }
    if static_body.starts_with("${") {
        return Err(
            "multiple consecutive leading substitutions; skipping for manual review".to_string(),
        );
    }
    if ends_with_odd_backslashes(static_body) {
        return Err("static body ends with dangling backslash; skipping".to_string());
    }

    Ok(format!("`{static_body} {sub_text}`"))
}

fn plan_prompt_dynamic_prefix_breaks_cache_fix<'a>(
    tree: &'a Tree,
    source: &'a str,
    language: Language,
    finding: &Finding,
    handled: &mut HashSet<(&'static str, usize, usize)>,
    existing_edits: &[TextEdit],
) -> Result<Option<TextEdit>, String> {
    let can_move = finding.fix_hint.as_deref() == Some(HINT_MOVE_TO_END);
    let target_kind = match language {
        Language::Python => "string",
        Language::Typescript | Language::Javascript => "template_string",
        Language::Markdown => return Err("unsupported language".to_string()),
    };

    let mut candidates: Vec<Node<'a>> = Vec::new();
    let mut stack = vec![tree.root_node()];
    while let Some(node) = stack.pop() {
        if node.kind() == target_kind
            && node.start_position().row as u32 + 1 == finding.line
            && !handled.contains(&(
                RULE_PROMPT_DYNAMIC_PREFIX_BREAKS_CACHE,
                node.start_byte(),
                node.end_byte(),
            ))
        {
            candidates.push(node);
        }
        let children = non_comment_named_children(node);
        for child in children.into_iter().rev() {
            stack.push(child);
        }
    }

    candidates.sort_by_key(|n| (n.start_byte(), n.end_byte()));

    let mut last_err: Option<String> = None;
    for node in candidates {
        // CRITICAL SPAN-CONFLICT GUARD: if a higher-priority rule (such as
        // `prompt-volatile-in-system-prompt`'s 2-block Anthropic split) already
        // rewrites this span, defer cleanly without emitting a conflicting edit.
        if edits_already_cover_span(existing_edits, node.start_byte(), node.end_byte()) {
            handled.insert((
                RULE_PROMPT_DYNAMIC_PREFIX_BREAKS_CACHE,
                node.start_byte(),
                node.end_byte(),
            ));
            return Ok(None);
        }
        if !can_move {
            return Err(
                "moving the value within the system prompt does not restore caching here; \
                 skipping for manual review"
                    .to_string(),
            );
        }

        let rewritten = match language {
            Language::Python => rewrite_python_dynamic_prefix_fstring(source, node),
            Language::Typescript | Language::Javascript => {
                rewrite_js_dynamic_prefix_template(source, node)
            }
            Language::Markdown => Err("unsupported language".to_string()),
        };

        match rewritten {
            Ok(replacement) => {
                handled.insert((
                    RULE_PROMPT_DYNAMIC_PREFIX_BREAKS_CACHE,
                    node.start_byte(),
                    node.end_byte(),
                ));
                return Ok(Some(TextEdit {
                    start: node.start_byte(),
                    end: node.end_byte(),
                    replacement,
                    rule_id: RULE_PROMPT_DYNAMIC_PREFIX_BREAKS_CACHE.to_string(),
                    description: "move leading volatile interpolation to end of prompt".to_string(),
                }));
            }
            Err(e) => last_err = Some(e),
        }
    }

    Err(last_err.unwrap_or_else(|| {
        "could not locate unambiguous dynamic-prefix f-string or template literal on flagged line"
            .to_string()
    }))
}

// ---------------------------------------------------------------------------
// SARIF 2.1.0 deterministic fix conversion (`--fix-dry-run --format sarif`)
// ---------------------------------------------------------------------------

/// Compute 1-based `(line, utf8_char_column)` and 0-based `utf8_char_offset`
/// for a byte offset inside `source`.
fn byte_offset_to_sarif_pos(source: &str, byte_pos: usize) -> (u32, u32, usize) {
    let clamped = byte_pos.min(source.len());
    let prefix = &source[..clamped];
    let mut line = 1u32;
    let mut col = 1u32;
    let mut char_offset = 0usize;
    for ch in prefix.chars() {
        char_offset += 1;
        if ch == '\n' {
            line += 1;
            col = 1;
        } else {
            col += 1;
        }
    }
    (line, col, char_offset)
}

/// Build SARIF 2.1.0 [`SarifResultFix`] entries linking deterministic edits in
/// `report` back to their originating `report.initial_findings` indices.
#[must_use]
pub fn sarif_fixes_from_report(report: &FixReport) -> Vec<SarifResultFix> {
    let mut out = Vec::new();

    for file_fix in &report.file_fixes {
        let file_uri = file_fix.path.to_string_lossy().into_owned();

        // Group edits by target finding index so multi-edit fixes (e.g.
        // breakpoint overflow or TTL promotion) attach as one coherent SARIF fix.
        let mut edits_by_finding: BTreeMap<usize, Vec<&TextEdit>> = BTreeMap::new();

        for edit in &file_fix.applied_edits {
            let edit_line = byte_offset_to_line(&file_fix.original, edit.start);
            let best_idx = report
                .initial_findings
                .iter()
                .enumerate()
                .filter(|(_, f)| f.file == file_uri && f.rule_id == edit.rule_id)
                .min_by_key(|(_, f)| f.line.abs_diff(edit_line))
                .map(|(idx, _)| idx);

            if let Some(idx) = best_idx {
                edits_by_finding.entry(idx).or_default().push(edit);
            }
        }

        for (finding_index, edits) in edits_by_finding {
            let mut descriptions: Vec<&str> = Vec::new();
            let mut replacements = Vec::with_capacity(edits.len());

            for edit in edits {
                if !descriptions.contains(&edit.description.as_str()) {
                    descriptions.push(edit.description.as_str());
                }
                let (start_line, start_column, start_chars) =
                    byte_offset_to_sarif_pos(&file_fix.original, edit.start);
                let (end_line, end_column, end_chars) =
                    byte_offset_to_sarif_pos(&file_fix.original, edit.end);
                replacements.push(SarifReplacement {
                    start_line,
                    start_column,
                    end_line,
                    end_column,
                    char_offset: start_chars,
                    char_length: end_chars.saturating_sub(start_chars),
                    inserted_text: edit.replacement.clone(),
                });
            }

            out.push(SarifResultFix {
                finding_index,
                description: descriptions.join("; "),
                artifact_changes: vec![SarifArtifactChange {
                    artifact_uri: file_uri.clone(),
                    replacements,
                }],
            });
        }
    }

    out
}

// ---------------------------------------------------------------------------
// Unified-style diff preview & summary formatting (zero external deps)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
struct LineSpan<'a> {
    text: &'a str,
    start: usize,
    end: usize,
}

fn split_line_spans(source: &str) -> Vec<LineSpan<'_>> {
    let bytes = source.as_bytes();
    let len = bytes.len();
    let mut lines = Vec::new();
    let mut start = 0;

    while start < len {
        let end = match source[start..].find('\n') {
            Some(rel) => start + rel + 1,
            None => len,
        };
        let mut text_end = end;
        if text_end > start && bytes[text_end - 1] == b'\n' {
            text_end -= 1;
        }
        if text_end > start && bytes[text_end - 1] == b'\r' {
            text_end -= 1;
        }
        lines.push(LineSpan {
            text: &source[start..text_end],
            start,
            end,
        });
        start = end;
    }

    lines
}

fn find_line_index(lines: &[LineSpan<'_>], byte_pos: usize) -> usize {
    if lines.is_empty() {
        return 0;
    }
    match lines.binary_search_by(|l| {
        if byte_pos < l.start {
            std::cmp::Ordering::Greater
        } else if byte_pos >= l.end {
            std::cmp::Ordering::Less
        } else {
            std::cmp::Ordering::Equal
        }
    }) {
        Ok(idx) => idx,
        Err(idx) => idx.min(lines.len()),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DiffOp<'a> {
    Keep(&'a str),
    Delete(&'a str),
    Insert(&'a str),
}

fn diff_lines_lcs<'a>(old: &[&'a str], new: &[&'a str]) -> Vec<DiffOp<'a>> {
    // Guard against pathological hunk sizes; fall back to block delete+insert.
    if old.len().saturating_mul(new.len()) > 250_000 {
        let mut ops = Vec::with_capacity(old.len() + new.len());
        for &l in old {
            ops.push(DiffOp::Delete(l));
        }
        for &l in new {
            ops.push(DiffOp::Insert(l));
        }
        return ops;
    }

    let n = old.len();
    let m = new.len();
    let cols = m + 1;
    let mut dp = vec![0u32; (n + 1) * cols];

    for i in (0..n).rev() {
        for j in (0..m).rev() {
            dp[i * cols + j] = if old[i] == new[j] {
                dp[(i + 1) * cols + (j + 1)] + 1
            } else {
                dp[(i + 1) * cols + j].max(dp[i * cols + (j + 1)])
            };
        }
    }

    let mut ops = Vec::with_capacity(n + m);
    let mut i = 0;
    let mut j = 0;
    while i < n && j < m {
        if old[i] == new[j] {
            ops.push(DiffOp::Keep(old[i]));
            i += 1;
            j += 1;
        } else if dp[(i + 1) * cols + j] >= dp[i * cols + (j + 1)] {
            ops.push(DiffOp::Delete(old[i]));
            i += 1;
        } else {
            ops.push(DiffOp::Insert(new[j]));
            j += 1;
        }
    }
    while i < n {
        ops.push(DiffOp::Delete(old[i]));
        i += 1;
    }
    while j < m {
        ops.push(DiffOp::Insert(new[j]));
        j += 1;
    }
    ops
}

/// Produce a clean unified-style diff preview annotated with file path,
/// 1-based line numbers, and the rule ID(s) applied in each hunk.
#[must_use]
pub fn format_unified_diff(
    file_path: &str,
    original: &str,
    fixed: &str,
    applied_edits: &[TextEdit],
) -> String {
    if original == fixed || applied_edits.is_empty() {
        return String::new();
    }

    let orig_lines = split_line_spans(original);

    // Map each edit to an original line interval `[l_start, l_end)`.
    struct EditRange<'a> {
        l_start: usize,
        l_end: usize,
        edit: &'a TextEdit,
    }

    let mut ranges: Vec<EditRange<'_>> = Vec::with_capacity(applied_edits.len());
    for edit in applied_edits {
        let l_start = find_line_index(&orig_lines, edit.start);
        let l_end = if edit.start == edit.end {
            let at_line_start = orig_lines
                .get(l_start)
                .map_or(edit.start == original.len(), |l| l.start == edit.start);
            if at_line_start && edit.replacement.ends_with('\n') {
                l_start
            } else {
                (l_start + 1).min(orig_lines.len())
            }
        } else {
            let last_line = find_line_index(&orig_lines, edit.end.saturating_sub(1));
            (last_line + 1).min(orig_lines.len())
        };
        ranges.push(EditRange {
            l_start,
            l_end,
            edit,
        });
    }

    // Merge edits whose context windows overlap.
    struct HunkGroup<'a> {
        edit_start: usize,
        edit_end: usize,
        edits: Vec<&'a TextEdit>,
    }

    let mut groups: Vec<HunkGroup<'_>> = Vec::new();
    for r in ranges {
        if let Some(last) = groups.last_mut() {
            if r.l_start <= last.edit_end + 2 * DIFF_CONTEXT_LINES {
                last.edit_end = last.edit_end.max(r.l_end);
                last.edits.push(r.edit);
                continue;
            }
        }
        groups.push(HunkGroup {
            edit_start: r.l_start,
            edit_end: r.l_end,
            edits: vec![r.edit],
        });
    }

    let display_path = file_path.trim_start_matches("./");
    let mut out = String::new();
    out.push_str(&format!("--- a/{display_path}\n"));
    out.push_str(&format!("+++ b/{display_path}\n"));

    let mut running_delta: isize = 0;

    for group in groups {
        let ctx_start = group.edit_start.saturating_sub(DIFF_CONTEXT_LINES);
        let ctx_end = (group.edit_end + DIFF_CONTEXT_LINES).min(orig_lines.len());

        let slice_byte_start = if group.edit_start < orig_lines.len() {
            orig_lines[group.edit_start].start
        } else {
            original.len()
        };
        let slice_byte_end = if group.edit_end > 0 {
            orig_lines[group.edit_end - 1].end
        } else {
            slice_byte_start
        };

        let old_slice = &original[slice_byte_start..slice_byte_end];
        let mut new_slice = old_slice.to_string();
        for edit in group.edits.iter().rev() {
            let rel_start = edit.start - slice_byte_start;
            let rel_end = edit.end - slice_byte_start;
            new_slice.replace_range(rel_start..rel_end, &edit.replacement);
        }

        let old_mid_spans = split_line_spans(old_slice);
        let new_mid_spans = split_line_spans(&new_slice);
        let old_mid: Vec<&str> = old_mid_spans.iter().map(|l| l.text).collect();
        let new_mid: Vec<&str> = new_mid_spans.iter().map(|l| l.text).collect();

        let mid_ops = diff_lines_lcs(&old_mid, &new_mid);

        let before_ctx: Vec<&str> = orig_lines[ctx_start..group.edit_start]
            .iter()
            .map(|l| l.text)
            .collect();
        let after_ctx: Vec<&str> = orig_lines[group.edit_end..ctx_end]
            .iter()
            .map(|l| l.text)
            .collect();

        let old_count = before_ctx.len() + old_mid.len() + after_ctx.len();
        let new_count = before_ctx.len() + new_mid.len() + after_ctx.len();

        let old_start_1 = if old_count == 0 {
            ctx_start
        } else {
            ctx_start + 1
        };
        let new_ctx_start = (ctx_start as isize + running_delta).max(0) as usize;
        let new_start_1 = if new_count == 0 {
            new_ctx_start
        } else {
            new_ctx_start + 1
        };

        let rules: BTreeSet<&str> = group.edits.iter().map(|e| e.rule_id.as_str()).collect();
        let rule_label = rules.into_iter().collect::<Vec<_>>().join(", ");

        out.push_str(&format!(
            "@@ -{old_start_1},{old_count} +{new_start_1},{new_count} @@ [{rule_label}]\n"
        ));
        for line in &before_ctx {
            out.push(' ');
            out.push_str(line);
            out.push('\n');
        }
        for op in &mid_ops {
            match op {
                DiffOp::Keep(l) => {
                    out.push(' ');
                    out.push_str(l);
                    out.push('\n');
                }
                DiffOp::Delete(l) => {
                    out.push('-');
                    out.push_str(l);
                    out.push('\n');
                }
                DiffOp::Insert(l) => {
                    out.push('+');
                    out.push_str(l);
                    out.push('\n');
                }
            }
        }
        for line in &after_ctx {
            out.push(' ');
            out.push_str(line);
            out.push('\n');
        }

        running_delta += new_mid.len() as isize - old_mid.len() as isize;
    }

    out
}

/// Render the full stdout payload for `--fix-dry-run` (all unified diffs
/// concatenated, or a clear message when nothing is auto-fixable).
#[must_use]
pub fn format_dry_run_output(report: &FixReport) -> String {
    if report.file_fixes.is_empty() {
        if report.initial_findings.is_empty() {
            return "No static-analysis issues found.\n".to_string();
        }
        return format!(
            "No deterministic autofixes applicable ({} finding(s) require manual review).\n",
            report.skipped_manual.len()
        );
    }

    let mut out = String::new();
    for fix in &report.file_fixes {
        out.push_str(&fix.diff);
    }
    out
}

/// Render a concise human-readable summary for stderr after `--fix` or
/// `--fix-dry-run`.
#[must_use]
pub fn format_fix_summary(report: &FixReport) -> String {
    let verb = match report.mode {
        FixMode::Apply => "Applied",
        FixMode::DryRun => "Dry run: would apply",
    };

    let mut out = String::new();
    let total_edits = report.total_edits();
    let files_changed = report.files_changed();

    if total_edits > 0 {
        out.push_str(&format!(
            "{verb} {total_edits} deterministic fix(es) across {files_changed} file(s):\n"
        ));
        for fix in &report.file_fixes {
            let rules: BTreeSet<&str> = fix
                .applied_edits
                .iter()
                .map(|e| e.rule_id.as_str())
                .collect();
            let rule_list = rules.into_iter().collect::<Vec<_>>().join(", ");
            out.push_str(&format!(
                "  {} ({} edit(s): {rule_list})\n",
                fix.path.display(),
                fix.applied_edits.len()
            ));
        }
    } else {
        match report.mode {
            FixMode::Apply => out.push_str("Applied 0 deterministic fix(es).\n"),
            FixMode::DryRun => out.push_str("Dry run: 0 deterministic fix(es) to apply.\n"),
        }
    }

    if !report.skipped_manual.is_empty() {
        out.push_str(&format!(
            "Skipped {} finding(s) requiring manual review.\n",
            report.skipped_manual.len()
        ));
    }

    if report.mode == FixMode::DryRun {
        out.push_str(&format!(
            "No files were modified. Estimated remaining findings after --fix: {}.\n",
            report.remaining_findings.len()
        ));
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// These tests cover the experimental rules' autofixers too.
    fn fix_path_with_every_rule(path: &Path, mode: FixMode) -> anyhow::Result<FixReport> {
        let every_rule = RuleFilter::with_options(vec![], vec![], true).unwrap();
        fix_paths_with_filter(
            &[path.to_path_buf()],
            mode,
            FixOptions::default(),
            Some(&every_rule),
        )
    }

    fn run_all_rules(source: &str, lang: Language, path: &str) -> Vec<Finding> {
        let mut out = Vec::new();
        for rule in tt_inspect_rules_tier1::all_rules() {
            if rule.supported_languages().contains(&lang) {
                out.extend(rule.check(source, lang, path));
            }
        }
        out
    }

    fn findings_for_rule(source: &str, lang: Language, path: &str, rule_id: &str) -> Vec<Finding> {
        run_all_rules(source, lang, path)
            .into_iter()
            .filter(|f| f.rule_id == rule_id)
            .collect()
    }

    /// Assert complete round-trip:
    /// 1. `rule_id` fires on original source.
    /// 2. `fix_source` applies >= 1 edit and produces a valid AST with no new syntax errors.
    /// 3. Re-running `all_rules()` emits **0 findings** for `rule_id`.
    /// 4. Running `fix_source` a second time is **idempotent** (0 edits, unchanged source).
    fn assert_round_trip(source: &str, lang: Language, path: &str, rule_id: &str) -> String {
        let initial_all = run_all_rules(source, lang, path);
        let initial_target: Vec<_> = initial_all
            .iter()
            .filter(|f| f.rule_id == rule_id)
            .collect();
        assert!(
            !initial_target.is_empty(),
            "expected rule {rule_id} to fire on initial source ({path})"
        );

        let pass1 = fix_source(source, lang, path, &initial_all);
        assert!(
            !pass1.rolled_back_on_syntax_error,
            "unexpected syntax rollback on {path}: {:?}",
            pass1.skipped_manual
        );
        assert!(
            pass1.applied_edits.iter().any(|e| e.rule_id == rule_id),
            "expected edit for {rule_id} on {path}; skipped: {:?}",
            pass1.skipped_manual
        );
        assert!(
            !pass1.diff.is_empty(),
            "expected non-empty unified diff for {path}"
        );
        assert!(
            pass1.diff.contains(rule_id),
            "expected diff to contain rule_id {rule_id}:\n{}",
            pass1.diff
        );

        let fixed_tree = parse_cached(&pass1.fixed, lang).expect("fixed source must parse");
        assert!(
            !fixed_tree.root_node().has_error(),
            "fixed source for {path} must have zero tree-sitter syntax errors:\n{}",
            pass1.fixed
        );

        let after_target = findings_for_rule(&pass1.fixed, lang, path, rule_id);
        assert!(
            after_target.is_empty(),
            "expected 0 {rule_id} findings after fix on {path}, got {after_target:?}\nFixed source:\n{}",
            pass1.fixed
        );

        // Idempotency check: second fix pass produces 0 further edits.
        let second_findings = run_all_rules(&pass1.fixed, lang, path);
        let pass2 = fix_source(&pass1.fixed, lang, path, &second_findings);
        assert!(
            pass2.applied_edits.is_empty(),
            "expected 0 edits on second fix pass (idempotent), got {:?}\nSource:\n{}",
            pass2.applied_edits,
            pass1.fixed
        );
        assert_eq!(pass2.fixed, pass1.fixed);

        pass1.fixed
    }

    // -----------------------------------------------------------------------
    // Key derivation tests
    // -----------------------------------------------------------------------

    #[test]
    fn prompt_cache_key_derivation_is_deterministic_and_sanitized() {
        assert_eq!(
            derive_prompt_cache_key(Path::new("src/agents/triage.py"), 0),
            "triage-v1"
        );
        assert_eq!(
            derive_prompt_cache_key(Path::new("src/agents/triage.py"), 1),
            "triage-2-v1"
        );
        assert_eq!(
            derive_prompt_cache_key(Path::new("src/agents/triage/index.ts"), 0),
            "triage-v1"
        );
        assert_eq!(
            derive_prompt_cache_key(Path::new("agents/Billing_Bot/main.py"), 0),
            "billing-bot-v1"
        );
        assert_eq!(
            derive_prompt_cache_key(Path::new("src/My__Agent.v2.tsx"), 0),
            "my-agent-v2-v1"
        );
        let long_name = format!("src/{}.py", "superlongcomponentname".repeat(5));
        let key = derive_prompt_cache_key(Path::new(&long_name), 0);
        assert!(key.len() <= 64);
        assert!(key
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'));
    }

    // -----------------------------------------------------------------------
    // 1. cache-openai-prompt-cache-key-missing (Python & TS/JS)
    // -----------------------------------------------------------------------

    #[test]
    fn autofix_openai_prompt_cache_key_python_multiline_and_singleline() {
        let py_multi = r#"from openai import OpenAI

client = OpenAI()

def triage(user_text: str):
    return client.chat.completions.create(
        model="gpt-5.4",
        tools=MY_TOOLS,
        messages=[{"role": "user", "content": user_text}],
    )
"#;
        let fixed_multi = assert_round_trip(
            py_multi,
            Language::Python,
            "src/agents/triage.py",
            RULE_OPENAI_CACHE_KEY,
        );
        assert!(
            fixed_multi.contains("        prompt_cache_key=\"triage-v1\",\n"),
            "unexpected indentation:\n{fixed_multi}"
        );

        let py_single = "from openai import OpenAI\nclient = OpenAI()\nclient.responses.create(model=\"gpt-5.4\", tools=TOOLS, input=\"hi\")\n";
        let fixed_single = assert_round_trip(
            py_single,
            Language::Python,
            "src/agents/helper.py",
            RULE_OPENAI_CACHE_KEY,
        );
        assert!(
            fixed_single.contains(
                "client.responses.create(prompt_cache_key=\"helper-v1\", model=\"gpt-5.4\""
            ),
            "unexpected single-line Python patch:\n{fixed_single}"
        );
    }

    #[test]
    fn autofix_openai_prompt_cache_key_typescript_and_javascript() {
        let ts_multi = r#"import OpenAI from "openai";
const client = new OpenAI();

export async function run(messages: any[], tools: any[]) {
  return client.chat.completions.create({
    model: "gpt-5.4",
    tools,
    messages,
  });
}
"#;
        let fixed_ts = assert_round_trip(
            ts_multi,
            Language::Typescript,
            "src/agents/triage.ts",
            RULE_OPENAI_CACHE_KEY,
        );
        assert!(
            fixed_ts.contains("    prompt_cache_key: \"triage-v1\",\n"),
            "unexpected TS indentation:\n{fixed_ts}"
        );

        let js_single = "const OpenAI = require('openai');\nconst c = new OpenAI();\nc.responses.create({ model: 'gpt-5.4', tools: myTools, input: 'hi' });\n";
        let fixed_js = assert_round_trip(
            js_single,
            Language::Javascript,
            "src/agents/single.js",
            RULE_OPENAI_CACHE_KEY,
        );
        assert!(
            fixed_js.contains("{ prompt_cache_key: \"single-v1\", model: 'gpt-5.4'"),
            "unexpected JS single-line patch:\n{fixed_js}"
        );
    }

    // -----------------------------------------------------------------------
    // 2. cache-non-deterministic-tools (Python & TS/JS + manual skips)
    // -----------------------------------------------------------------------

    #[test]
    fn autofix_non_deterministic_tools_python_variants() {
        let cases = [
            (
                "list(tool_registry.values())",
                r#"sorted(tool_registry.values(), key=lambda t: t.get("name", ""))"#,
            ),
            (
                "tool_registry.values()",
                r#"sorted(tool_registry.values(), key=lambda t: t.get("name", ""))"#,
            ),
            (
                "list(set(enabled_tools))",
                r#"sorted(set(enabled_tools), key=lambda t: t.get("name", ""))"#,
            ),
            (
                "[*set(active_tools)]",
                r#"sorted(set(active_tools), key=lambda t: t.get("name", ""))"#,
            ),
        ];

        for (before, expected) in cases {
            let src = format!(
                "import anthropic\n\
                 client = anthropic.Anthropic()\n\
                 client.messages.create(\n\
                     model=\"claude-sonnet-4-6\",\n\
                     max_tokens=512,\n\
                     tools={before},\n\
                     messages=msgs,\n\
                 )\n"
            );
            let fixed = assert_round_trip(
                &src,
                Language::Python,
                "src/agent.py",
                RULE_NON_DETERMINISTIC_TOOLS,
            );
            assert!(
                fixed.contains(expected),
                "expected `{expected}` for `{before}` in:\n{fixed}"
            );
        }
    }

    #[test]
    fn autofix_non_deterministic_tools_ts_and_js_variants() {
        let cases = [
            (
                "Object.values(toolMap)",
                format!("Object.values(toolMap){JS_SORT_SUFFIX}"),
            ),
            (
                "[...new Set(candidateTools)]",
                format!("[...new Set(candidateTools)]{JS_SORT_SUFFIX}"),
            ),
            (
                "Array.from(new Set(candidateTools))",
                format!("Array.from(new Set(candidateTools)){JS_SORT_SUFFIX}"),
            ),
            (
                "allTools.filter((t) => allowed.has(t.name))",
                format!("allTools.filter((t) => allowed.has(t.name)){JS_SORT_SUFFIX}"),
            ),
        ];

        for (before, expected) in cases {
            let src = format!(
                "import Anthropic from \"@anthropic-ai/sdk\";\n\
                 const client = new Anthropic();\n\
                 await client.messages.create({{\n\
                   model: \"claude-sonnet-4-6\",\n\
                   max_tokens: 512,\n\
                   tools: {before},\n\
                   messages,\n\
                 }});\n"
            );
            let fixed = assert_round_trip(
                &src,
                Language::Typescript,
                "src/agent.ts",
                RULE_NON_DETERMINISTIC_TOOLS,
            );
            assert!(
                fixed.contains(&expected),
                "expected `{expected}` for `{before}` in:\n{fixed}"
            );
        }
    }

    #[test]
    fn autofix_non_deterministic_tools_skips_complex_comprehension_and_spread() {
        let py_comp = r#"from openai import OpenAI
client = OpenAI()
client.responses.create(
    model="gpt-5.4",
    prompt_cache_key="agent-v1",
    store=False,
    max_tool_calls=10,
    tools=[t for t in ALL_TOOLS if t["enabled"]],
    input="hi",
)
"#;
        let f_py = run_all_rules(py_comp, Language::Python, "src/agent.py");
        assert!(f_py
            .iter()
            .any(|f| f.rule_id == RULE_NON_DETERMINISTIC_TOOLS));
        let out_py = fix_source(py_comp, Language::Python, "src/agent.py", &f_py);
        assert!(out_py.applied_edits.is_empty());
        assert_eq!(out_py.fixed, py_comp);
        assert!(out_py
            .skipped_manual
            .iter()
            .any(|s| s.rule_id == RULE_NON_DETERMINISTIC_TOOLS));

        let ts_spread = r#"import Anthropic from "@anthropic-ai/sdk";
const client = new Anthropic();
await client.messages.stream({
  model: "claude-sonnet-4-6",
  max_tokens: 1024,
  tools: [...baseTools, ...(isAdmin ? adminTools : [])],
  messages,
});
"#;
        let f_ts = run_all_rules(ts_spread, Language::Typescript, "src/agent.ts");
        assert!(f_ts
            .iter()
            .any(|f| f.rule_id == RULE_NON_DETERMINISTIC_TOOLS));
        let out_ts = fix_source(ts_spread, Language::Typescript, "src/agent.ts", &f_ts);
        assert!(out_ts.applied_edits.is_empty());
        assert_eq!(out_ts.fixed, ts_spread);
        assert!(out_ts
            .skipped_manual
            .iter()
            .any(|s| s.rule_id == RULE_NON_DETERMINISTIC_TOOLS));
    }

    // -----------------------------------------------------------------------
    // 3. cache-anthropic-breakpoint-overflow (Python & TS/JS, inline & standalone)
    // -----------------------------------------------------------------------

    #[test]
    fn autofix_anthropic_breakpoint_overflow_keeps_first_two_and_last_two() {
        let py_six = r#"import anthropic

client = anthropic.Anthropic()
resp = client.messages.create(
    model="claude-sonnet-4-6",
    max_tokens=1024,
    tools=[
        {"name": "t1", "input_schema": {}, "cache_control": {"type": "ephemeral"}},
        {"name": "t2", "input_schema": {}, "cache_control": {"type": "ephemeral"}},
    ],
    system=[
        {
            "type": "text",
            "text": "sys1",
            "cache_control": {"type": "ephemeral"},
        },
        {"type": "text", "text": "sys2", "cache_control": {"type": "ephemeral"}},
    ],
    messages=[
        {"role": "user", "content": [{"type": "text", "text": "u1", "cache_control": {"type": "ephemeral"}}]},
        {"role": "user", "content": [{"type": "text", "text": "u2", "cache_control": {"type": "ephemeral"}}]},
    ],
)
"#;
        let fixed_py = assert_round_trip(
            py_six,
            Language::Python,
            "src/agent.py",
            RULE_ANTHROPIC_BREAKPOINT_OVERFLOW,
        );
        // Exactly 4 breakpoints remain (t1, t2, u1, u2); sys1 & sys2 removed cleanly.
        assert_eq!(fixed_py.matches("cache_control").count(), 4);
        assert!(fixed_py.contains("\"name\": \"t1\", \"input_schema\": {}, \"cache_control\""));
        assert!(fixed_py.contains("\"name\": \"t2\", \"input_schema\": {}, \"cache_control\""));
        assert!(fixed_py.contains("\"text\": \"u1\", \"cache_control\""));
        assert!(fixed_py.contains("\"text\": \"u2\", \"cache_control\""));
        assert!(fixed_py.contains("{\"type\": \"text\", \"text\": \"sys2\"},"));
        // Standalone removal should not leave a blank line inside sys1 dict.
        assert!(!fixed_py.contains("\"text\": \"sys1\",\n\n"));

        let ts_five = r#"import Anthropic from "@anthropic-ai/sdk";

const client = new Anthropic();
await client.messages.stream({
  model: "claude-sonnet-4-6",
  max_tokens: 1024,
  tools: [{ name: "t1", input_schema: {}, cache_control: { type: "ephemeral" } }],
  system: [
    { type: "text", text: "sys1", cache_control: { type: "ephemeral" } },
    {
      type: "text",
      text: "sys2",
      cache_control: { type: "ephemeral" },
    },
  ],
  messages: [
    { role: "user", content: [{ type: "text", text: "u1", cache_control: { type: "ephemeral" } }] },
    { role: "user", content: [{ type: "text", text: "u2", cache_control: { type: "ephemeral" } }] },
  ],
});
"#;
        let fixed_ts = assert_round_trip(
            ts_five,
            Language::Typescript,
            "src/agent.ts",
            RULE_ANTHROPIC_BREAKPOINT_OVERFLOW,
        );
        assert_eq!(fixed_ts.matches("cache_control").count(), 4);
        assert!(!fixed_ts.contains("text: \"sys2\",\n\n"));
    }

    #[test]
    fn autofix_anthropic_breakpoint_overflow_skips_variable_cache_control() {
        let ts_var = r#"import Anthropic from "@anthropic-ai/sdk";
const client = new Anthropic();
const ephem = { type: "ephemeral" };
await client.messages.create({
  model: "claude-sonnet-4-6",
  max_tokens: 1024,
  system: [
    { type: "text", text: "a", cache_control: ephem },
    { type: "text", text: "b", cache_control: ephem },
    { type: "text", text: "c", cache_control: ephem },
  ],
  messages: [
    { role: "user", content: [{ type: "text", text: "1", cache_control: ephem }] },
    { role: "user", content: [{ type: "text", text: "2", cache_control: ephem }] },
  ],
});
"#;
        let findings = run_all_rules(ts_var, Language::Typescript, "src/agent.ts");
        assert!(findings
            .iter()
            .any(|f| f.rule_id == RULE_ANTHROPIC_BREAKPOINT_OVERFLOW));
        let out = fix_source(ts_var, Language::Typescript, "src/agent.ts", &findings);
        assert!(out.applied_edits.is_empty());
        assert_eq!(out.fixed, ts_var);
        assert!(out
            .skipped_manual
            .iter()
            .any(|s| s.rule_id == RULE_ANTHROPIC_BREAKPOINT_OVERFLOW));
    }

    // -----------------------------------------------------------------------
    // 4. output-n-greater-than-one (Python & TS/JS)
    // -----------------------------------------------------------------------

    #[test]
    fn autofix_output_n_greater_than_one_python_and_ts_js() {
        let py = r#"import openai
client = openai.OpenAI()
resp = client.chat.completions.create(
    model="gpt-4o",
    n=3,
    max_tokens=200,
    messages=[{"role": "user", "content": "Give ideas."}],
)
"#;
        let fixed_py =
            assert_round_trip(py, Language::Python, "src/ideas.py", RULE_OUTPUT_N_GT_ONE);
        assert!(fixed_py.contains("    n=1,\n"));

        let py_gemini = r#"import google.generativeai as genai
model = genai.GenerativeModel("gemini-3.1-pro")
resp = model.generate_content(
    "Brainstorm",
    generation_config={"candidate_count": 4},
)
"#;
        let fixed_gemini = assert_round_trip(
            py_gemini,
            Language::Python,
            "src/gemini.py",
            RULE_OUTPUT_N_GT_ONE,
        );
        assert!(fixed_gemini.contains(r#"generation_config={"candidate_count": 1}"#));

        let ts = r#"import OpenAI from "openai";
const client = new OpenAI();
const resp = await client.chat.completions.create({
  model: "gpt-4o",
  n: 5,
  messages: [{ role: "user", content: "five please" }],
});
"#;
        let fixed_ts = assert_round_trip(
            ts,
            Language::Typescript,
            "src/ideas.ts",
            RULE_OUTPUT_N_GT_ONE,
        );
        assert!(fixed_ts.contains("  n: 1,\n"));

        let js = r#"const OpenAI = require("openai");
const client = new OpenAI();
const resp = await client.chat.completions.create({
  model: "gpt-4o",
  n: 2,
  messages: [{ role: "user", content: "two" }],
});
"#;
        let fixed_js = assert_round_trip(
            js,
            Language::Javascript,
            "src/ideas.js",
            RULE_OUTPUT_N_GT_ONE,
        );
        assert!(fixed_js.contains("  n: 1,\n"));
    }

    // -----------------------------------------------------------------------
    // Combined multi-rule fix on the same call + AST rollback safety
    // -----------------------------------------------------------------------

    #[test]
    fn autofix_applies_multiple_rules_on_same_call_in_single_pass() {
        let py = r#"from openai import OpenAI
client = OpenAI()
resp = client.chat.completions.create(
    model="gpt-5.4",
    n=4,
    tools=list(tool_registry.values()),
    messages=[{"role": "user", "content": "hi"}],
)
"#;
        let initial = run_all_rules(py, Language::Python, "src/multi.py");
        assert!(initial.iter().any(|f| f.rule_id == RULE_OPENAI_CACHE_KEY));
        assert!(initial
            .iter()
            .any(|f| f.rule_id == RULE_NON_DETERMINISTIC_TOOLS));
        assert!(initial.iter().any(|f| f.rule_id == RULE_OUTPUT_N_GT_ONE));

        let pass1 = fix_source(py, Language::Python, "src/multi.py", &initial);
        assert_eq!(pass1.applied_edits.len(), 3);
        assert!(!pass1.rolled_back_on_syntax_error);

        let after = run_all_rules(&pass1.fixed, Language::Python, "src/multi.py");
        for rule_id in [
            RULE_OPENAI_CACHE_KEY,
            RULE_NON_DETERMINISTIC_TOOLS,
            RULE_OUTPUT_N_GT_ONE,
        ] {
            assert!(
                !after.iter().any(|f| f.rule_id == rule_id),
                "expected 0 findings for {rule_id}, got {after:?}\nFixed:\n{}",
                pass1.fixed
            );
        }

        // Second pass must be idempotent.
        let pass2 = fix_source(&pass1.fixed, Language::Python, "src/multi.py", &after);
        assert!(pass2.applied_edits.is_empty());
    }

    #[test]
    fn ast_guard_rolls_back_syntax_breaking_edit() {
        let src = "x = client.chat.completions.create(model='gpt-4o', n=3)\n";
        let broken_edit = TextEdit {
            start: 35,
            end: 48,
            replacement: "(((broken syntax".to_string(),
            rule_id: "synthetic-test".to_string(),
            description: "deliberately invalid syntax".to_string(),
        };
        let err = apply_edits_with_ast_guard(src, Language::Python, vec![broken_edit])
            .expect_err("syntax-breaking edit MUST be rejected by AST guard");
        assert!(matches!(err, AstGuardError::SyntaxErrorsIncreased { .. }));
    }

    #[test]
    fn ast_guard_skips_overlapping_edits_without_corrupting_source() {
        let src = "x = client.chat.completions.create(model='gpt-4o', n=3)\n";
        let n_pos = src.find('3').unwrap();
        let e1 = TextEdit {
            start: n_pos,
            end: n_pos + 1,
            replacement: "1".to_string(),
            rule_id: "r1".to_string(),
            description: "first".to_string(),
        };
        let e2 = TextEdit {
            start: n_pos,
            end: n_pos + 1,
            replacement: "2".to_string(),
            rule_id: "r2".to_string(),
            description: "conflicting".to_string(),
        };
        let res = apply_edits_with_ast_guard(src, Language::Python, vec![e1, e2]).unwrap();
        assert_eq!(res.applied.len(), 1);
        assert_eq!(res.skipped_conflicts.len(), 1);
        assert!(res.fixed.contains("n=1)"));
    }

    // -----------------------------------------------------------------------
    // Disk mode (--fix) vs Dry-run mode (--fix-dry-run)
    // -----------------------------------------------------------------------

    #[test]
    fn fix_path_dry_run_leaves_disk_untouched_and_apply_updates_disk() {
        let dir = tempfile::tempdir().unwrap();
        let src_dir = dir.path().join("src");
        std::fs::create_dir_all(&src_dir).unwrap();
        let file = src_dir.join("triage.py");
        let original = r#"from openai import OpenAI
client = OpenAI()
resp = client.chat.completions.create(
    model="gpt-5.4",
    max_tokens=512,
    n=3,
    tools=list(registry.values()),
    messages=[{"role": "user", "content": "hi"}],
)
"#;
        std::fs::write(&file, original).unwrap();

        // Dry run must NOT modify the file on disk and must produce a readable diff.
        let dry = fix_path_with_every_rule(&src_dir, FixMode::DryRun).unwrap();
        assert_eq!(dry.files_changed(), 1);
        assert_eq!(dry.total_edits(), 4);
        assert!(!dry.file_fixes[0].written);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), original);

        let diff_out = format_dry_run_output(&dry);
        assert!(diff_out.contains("--- a/"));
        assert!(diff_out.contains("+++ b/"));
        assert!(diff_out.contains("prompt_cache_key=\"triage-v1\""));
        assert!(diff_out.contains("max_completion_tokens=512"));
        assert!(diff_out.contains("-    n=3"));
        assert!(diff_out.contains("+    n=1"));
        assert!(diff_out.contains(RULE_OPENAI_CACHE_KEY));
        assert!(diff_out.contains(RULE_OPENAI_REASONING_DEPRECATED_MAX_TOKENS));
        assert!(diff_out.contains(RULE_NON_DETERMINISTIC_TOOLS));
        assert!(diff_out.contains(RULE_OUTPUT_N_GT_ONE));
        assert!(
            !dry.remaining_findings
                .iter()
                .any(|f| SUPPORTED_AUTOFIX_RULES.contains(&f.rule_id.as_str())),
            "expected 0 autofixable findings remaining after dry-run: {:?}",
            dry.remaining_findings
        );

        // Apply mode updates file on disk and re-scan finds 0 autofixable findings.
        let applied = fix_path_with_every_rule(&src_dir, FixMode::Apply).unwrap();
        assert_eq!(applied.files_changed(), 1);
        assert_eq!(applied.total_edits(), 4);
        assert!(applied.file_fixes[0].written);
        assert!(
            !applied
                .remaining_findings
                .iter()
                .any(|f| SUPPORTED_AUTOFIX_RULES.contains(&f.rule_id.as_str())),
            "expected 0 autofixable findings remaining after apply: {:?}",
            applied.remaining_findings
        );

        let on_disk = std::fs::read_to_string(&file).unwrap();
        assert_ne!(on_disk, original);
        assert!(on_disk.contains("prompt_cache_key=\"triage-v1\""));
        assert!(on_disk.contains("max_completion_tokens=512,"));
        assert!(on_disk.contains("n=1,"));
        assert!(on_disk.contains("sorted(registry.values()"));

        // Second Apply pass must be a no-op (idempotent).
        let second = fix_path_with_every_rule(&src_dir, FixMode::Apply).unwrap();
        assert_eq!(second.files_changed(), 0);
        assert_eq!(second.total_edits(), 0);
        assert!(!second
            .remaining_findings
            .iter()
            .any(|f| SUPPORTED_AUTOFIX_RULES.contains(&f.rule_id.as_str())));
    }

    // -----------------------------------------------------------------------
    // 5. cache-anthropic-ttl-order-invalid (Python & TS/JS + manual skip)
    // -----------------------------------------------------------------------

    #[test]
    fn supported_autofix_rules_has_25_entries_and_matches_core() {
        assert_eq!(SUPPORTED_AUTOFIX_RULES.len(), 25);
        assert_eq!(
            SUPPORTED_AUTOFIX_RULES,
            tt_inspect_core::output::AUTOFIXABLE_RULE_IDS
        );
    }

    #[test]
    fn autofix_anthropic_ttl_order_python_explicit_omitted_and_quotes() {
        let py_double = r#"import anthropic
client = anthropic.Anthropic()
resp = client.messages.create(
    model="claude-sonnet-4-6",
    max_tokens=1024,
    tools=[{"name": "search", "input_schema": {}, "cache_control": {"type": "ephemeral", "ttl": "5m"}}],
    system=[{"type": "text", "text": "Policy", "cache_control": {"type": "ephemeral"}}],
    messages=[{"role": "user", "content": [{"type": "text", "text": "doc", "cache_control": {"type": "ephemeral", "ttl": "1h"}}]}],
)
"#;
        let fixed = assert_round_trip(
            py_double,
            Language::Python,
            "src/agent.py",
            RULE_ANTHROPIC_TTL_ORDER,
        );
        assert!(fixed.contains(r#""cache_control": {"type": "ephemeral", "ttl": "1h"}"#));
        assert_eq!(fixed.matches(r#""ttl": "1h""#).count(), 3);

        // Single-quoted Python dicts preserve single quotes on both explicit and omitted ttl.
        let py_single = r#"import anthropic
client = anthropic.Anthropic()
resp = client.beta.messages.create(
    model='claude-sonnet-4-6',
    max_tokens=1024,
    tools=[{'name': 't1', 'input_schema': {}, 'cache_control': {'type': 'ephemeral', 'ttl': '5m'}}],
    system=[{'type': 'text', 'text': 'Policy', 'cache_control': {'type': 'ephemeral'}}],
    messages=[{'role': 'user', 'content': [{'type': 'text', 'text': 'doc', 'cache_control': {'type': 'ephemeral', 'ttl': '1h'}}]}],
)
"#;
        let fixed_single = assert_round_trip(
            py_single,
            Language::Python,
            "src/agent.py",
            RULE_ANTHROPIC_TTL_ORDER,
        );
        assert_eq!(fixed_single.matches("'ttl': '1h'").count(), 3);
    }

    #[test]
    fn autofix_anthropic_ttl_order_ts_js_and_manual_skip() {
        // Unquoted keys + single quotes in TypeScript stream.
        let ts = r#"import Anthropic from "@anthropic-ai/sdk";
const client = new Anthropic();
client.messages.stream({
  model: "claude-sonnet-4-6",
  max_tokens: 1024,
  tools: [{ name: "t1", input_schema: {}, cache_control: { type: 'ephemeral' } }],
  system: [
    { type: "text", text: "S1", cache_control: { type: 'ephemeral', ttl: '5m' } },
    { type: "text", text: "S2", cache_control: { type: "ephemeral", ttl: "1h" } },
  ],
  messages: [{ role: "user", content: "hi" }],
});
"#;
        let fixed_ts = assert_round_trip(
            ts,
            Language::Typescript,
            "src/agent.ts",
            RULE_ANTHROPIC_TTL_ORDER,
        );
        assert!(fixed_ts.contains("cache_control: { type: 'ephemeral', ttl: '1h' }"));
        assert!(fixed_ts.contains("ttl: '1h'"));

        // Quoted JSON-style keys in JavaScript.
        let js = r#"const Anthropic = require("@anthropic-ai/sdk");
const client = new Anthropic();
client.messages.create({
  model: "claude-sonnet-4-6",
  max_tokens: 1024,
  system: [
    { "type": "text", "text": "S1", "cache_control": { "type": "ephemeral" } },
    { "type": "text", "text": "S2", "cache_control": { "type": "ephemeral", "ttl": "1h" } },
  ],
  messages: [{ role: "user", content: "hi" }],
});
"#;
        let fixed_js = assert_round_trip(
            js,
            Language::Javascript,
            "src/agent.js",
            RULE_ANTHROPIC_TTL_ORDER,
        );
        assert!(fixed_js.contains(r#""cache_control": { "type": "ephemeral", "ttl": "1h" }"#));

        // Manual skip when an earlier cache_control is a variable reference.
        let ts_var = r#"import Anthropic from "@anthropic-ai/sdk";
const client = new Anthropic();
const cc = { type: "ephemeral" };
client.messages.create({
  model: "claude-sonnet-4-6",
  max_tokens: 512,
  tools: [{ name: "t1", input_schema: {}, cache_control: cc }],
  system: [
    { type: "text", text: "S1", cache_control: { type: "ephemeral", ttl: "5m" } },
    { type: "text", text: "S2", cache_control: { type: "ephemeral", ttl: "1h" } },
  ],
  messages: [{ role: "user", content: "hi" }],
});
"#;
        let findings = run_all_rules(ts_var, Language::Typescript, "src/agent.ts");
        assert!(findings
            .iter()
            .any(|f| f.rule_id == RULE_ANTHROPIC_TTL_ORDER));
        let out = fix_source(ts_var, Language::Typescript, "src/agent.ts", &findings);
        assert!(!out
            .applied_edits
            .iter()
            .any(|e| e.rule_id == RULE_ANTHROPIC_TTL_ORDER));
        assert!(out
            .skipped_manual
            .iter()
            .any(|s| s.rule_id == RULE_ANTHROPIC_TTL_ORDER));
    }

    // -----------------------------------------------------------------------
    // 6. cache-anthropic-tools-not-cached (Python & TS/JS + manual skip)
    // -----------------------------------------------------------------------

    #[test]
    fn autofix_anthropic_tools_not_cached_python_ts_js_and_skip_dynamic() {
        let py = r#"import anthropic
client = anthropic.Anthropic()
resp = client.messages.create(
    model="claude-sonnet-4-6",
    max_tokens=1024,
    tools=[
        {"name": "search", "description": "Search", "input_schema": {"type": "object"}},
        {
            "name": "calc",
            "description": "Math",
            "input_schema": {"type": "object"},
        },
    ],
    messages=[{"role": "user", "content": "hi"}],
)
"#;
        let fixed_py = assert_round_trip(
            py,
            Language::Python,
            "src/tools.py",
            RULE_ANTHROPIC_TOOLS_NOT_CACHED,
        );
        assert!(fixed_py.contains(r#"            "cache_control": {"type": "ephemeral"},"#));
        assert_eq!(fixed_py.matches("cache_control").count(), 1);

        let ts = r#"import Anthropic from "@anthropic-ai/sdk";
const client = new Anthropic();
const resp = await client.messages.create({
  model: "claude-sonnet-4-6",
  max_tokens: 1024,
  tools: [
    { name: "a", input_schema: { type: "object" } },
    { name: "b", input_schema: { type: "object" } },
  ],
  messages: [{ role: "user", content: "hi" }],
});
"#;
        let fixed_ts = assert_round_trip(
            ts,
            Language::Typescript,
            "src/tools.ts",
            RULE_ANTHROPIC_TOOLS_NOT_CACHED,
        );
        assert!(
            fixed_ts.contains(
                r#"{ name: "b", input_schema: { type: "object" }, cache_control: { type: "ephemeral" } }"#
            ),
            "unexpected TS tools patch:\n{fixed_ts}"
        );

        let js = r#"const Anthropic = require("@anthropic-ai/sdk");
const client = new Anthropic();
client.messages.create({
  model: "claude-sonnet-4-6",
  max_tokens: 1024,
  tools: [{ name: "lookup", input_schema: { type: "object" } }],
  messages: [{ role: "user", content: "hi" }],
});
"#;
        let fixed_js = assert_round_trip(
            js,
            Language::Javascript,
            "src/tools.js",
            RULE_ANTHROPIC_TOOLS_NOT_CACHED,
        );
        assert!(fixed_js.contains(r#"cache_control: { type: "ephemeral" }"#));

        // Dynamic tools variable -> skipped_manual!
        let py_var = r#"import anthropic
client = anthropic.Anthropic()
resp = client.messages.create(
    model="claude-sonnet-4-6",
    max_tokens=1024,
    tools=MY_TOOLS,
    messages=[{"role": "user", "content": "hi"}],
)
"#;
        let f_var = run_all_rules(py_var, Language::Python, "src/tools.py");
        assert!(f_var
            .iter()
            .any(|f| f.rule_id == RULE_ANTHROPIC_TOOLS_NOT_CACHED));
        let out_var = fix_source(py_var, Language::Python, "src/tools.py", &f_var);
        assert!(out_var.applied_edits.is_empty());
        assert_eq!(out_var.fixed, py_var);
        assert!(out_var
            .skipped_manual
            .iter()
            .any(|s| s.rule_id == RULE_ANTHROPIC_TOOLS_NOT_CACHED));

        // Array whose last element is a variable -> skipped_manual!
        let ts_var_elem = r#"import Anthropic from "@anthropic-ai/sdk";
const client = new Anthropic();
client.messages.create({
  model: "claude-sonnet-4-6",
  max_tokens: 1024,
  tools: [searchTool],
  messages: [{ role: "user", content: "hi" }],
});
"#;
        let f_ts_var = run_all_rules(ts_var_elem, Language::Typescript, "src/tools.ts");
        assert!(f_ts_var
            .iter()
            .any(|f| f.rule_id == RULE_ANTHROPIC_TOOLS_NOT_CACHED));
        let out_ts_var = fix_source(ts_var_elem, Language::Typescript, "src/tools.ts", &f_ts_var);
        assert!(out_ts_var.applied_edits.is_empty());
        assert!(out_ts_var
            .skipped_manual
            .iter()
            .any(|s| s.rule_id == RULE_ANTHROPIC_TOOLS_NOT_CACHED));
    }

    // -----------------------------------------------------------------------
    // 7. cache-anthropic-prompt-cache-missing (Python & TS/JS + manual skip)
    // -----------------------------------------------------------------------

    #[test]
    fn autofix_anthropic_prompt_cache_missing_python_ts_js_and_skip_interpolated() {
        let long_sys = "You are a principal distributed systems architect. ".repeat(200);
        assert!(long_sys.len() >= 4096);

        let py = format!(
            r#"import anthropic
client = anthropic.Anthropic()
resp = client.messages.create(
    model="claude-sonnet-4-6",
    max_tokens=1024,
    system="{long_sys}",
    messages=[{{"role": "user", "content": "Review."}}],
)
"#
        );
        let fixed_py = assert_round_trip(
            &py,
            Language::Python,
            "src/review.py",
            RULE_ANTHROPIC_PROMPT_CACHE_MISSING,
        );
        assert!(fixed_py.contains(r#"system=[{"type": "text", "text": "You are a principal"#));
        assert!(fixed_py.contains(r#""cache_control": {"type": "ephemeral"}}]"#));

        // Triple-quoted Python literal wraps cleanly too.
        let py_triple = format!(
            "import anthropic\nclient = anthropic.Anthropic()\nclient.messages.create(\n    model=\"claude-sonnet-4-6\",\n    max_tokens=512,\n    system=\"\"\"{long_sys}\"\"\",\n    messages=[{{\"role\": \"user\", \"content\": \"hi\"}}],\n)\n"
        );
        let fixed_triple = assert_round_trip(
            &py_triple,
            Language::Python,
            "src/review.py",
            RULE_ANTHROPIC_PROMPT_CACHE_MISSING,
        );
        assert!(fixed_triple.contains(r#""cache_control": {"type": "ephemeral"}}]"#));

        let ts = format!(
            r#"import Anthropic from "@anthropic-ai/sdk";
const client = new Anthropic();
await client.messages.create({{
  model: "claude-sonnet-4-6",
  max_tokens: 1024,
  system: "{long_sys}",
  messages: [{{ role: "user", content: "Review." }}],
}});
"#
        );
        let fixed_ts = assert_round_trip(
            &ts,
            Language::Typescript,
            "src/review.ts",
            RULE_ANTHROPIC_PROMPT_CACHE_MISSING,
        );
        assert!(fixed_ts.contains(r#"system: [{ type: "text", text: "You are a principal"#));
        assert!(fixed_ts.contains(r#"cache_control: { type: "ephemeral" } }]"#));

        // Python f-string with interpolation -> skipped_manual!
        let py_fstr = format!(
            r#"import anthropic
client = anthropic.Anthropic()
resp = client.messages.create(
    model="claude-sonnet-4-6",
    max_tokens=1024,
    system=f"{long_sys} tenant={{tenant_id}}",
    messages=[{{"role": "user", "content": "Review."}}],
)
"#
        );
        assert!(findings_for_rule(
            &py_fstr,
            Language::Python,
            "src/review.py",
            RULE_ANTHROPIC_PROMPT_CACHE_MISSING
        )
        .is_empty());
        let f_fstr = [Finding {
            rule_id: RULE_ANTHROPIC_PROMPT_CACHE_MISSING.to_string(),
            severity: tt_inspect_core::Severity::Medium,
            file: "src/review.py".to_string(),
            line: 3,
            message: "synthetic".to_string(),
            confidence: 0.9,
            fix_hint: None,
        }];
        let out_fstr = fix_source(&py_fstr, Language::Python, "src/review.py", &f_fstr);
        assert!(out_fstr.applied_edits.is_empty());
        assert_eq!(out_fstr.fixed, py_fstr);
        assert!(out_fstr
            .skipped_manual
            .iter()
            .any(|s| s.rule_id == RULE_ANTHROPIC_PROMPT_CACHE_MISSING));

        // JS/TS interpolated template literal -> skipped_manual!
        let js_interp = format!(
            r#"const Anthropic = require("@anthropic-ai/sdk");
const client = new Anthropic();
client.messages.create({{
  model: "claude-sonnet-4-6",
  max_tokens: 1024,
  system: `{long_sys} tenant=${{tenantId}}`,
  messages: [{{ role: "user", content: "Review." }}],
}});
"#
        );
        let synthetic_finding = Finding {
            rule_id: RULE_ANTHROPIC_PROMPT_CACHE_MISSING.to_string(),
            severity: tt_inspect_core::Severity::High,
            file: "src/review.js".to_string(),
            line: 3,
            message: "synthetic".to_string(),
            confidence: 0.9,
            fix_hint: None,
        };
        let out_js = fix_source(
            &js_interp,
            Language::Javascript,
            "src/review.js",
            &[synthetic_finding],
        );
        assert!(out_js.applied_edits.is_empty());
        assert!(out_js
            .skipped_manual
            .iter()
            .any(|s| s.rule_id == RULE_ANTHROPIC_PROMPT_CACHE_MISSING));
    }

    // -----------------------------------------------------------------------
    // 8. openai-responses-store-default-true (Python & TS/JS + manual skip)
    // -----------------------------------------------------------------------

    #[test]
    fn autofix_openai_responses_store_default_true_python_ts_js_and_skip_dynamic() {
        let py_omitted = r#"from openai import OpenAI
client = OpenAI()
resp = client.responses.create(
    model="gpt-5.4",
    input="Summarize this invoice.",
)
"#;
        let fixed_py_omitted = assert_round_trip(
            py_omitted,
            Language::Python,
            "src/billing.py",
            RULE_OPENAI_RESPONSES_STORE_DEFAULT,
        );
        assert!(fixed_py_omitted.contains("    store=False,\n"));

        let py_true = r#"from openai import OpenAI
client = OpenAI()
resp = client.responses.create(
    model="gpt-5.4",
    store=True,
    input="Summarize this invoice.",
)
"#;
        let fixed_py_true = assert_round_trip(
            py_true,
            Language::Python,
            "src/billing.py",
            RULE_OPENAI_RESPONSES_STORE_DEFAULT,
        );
        assert!(fixed_py_true.contains("    store=False,\n"));

        let ts_omitted_no_comma = r#"import OpenAI from "openai";
const client = new OpenAI();
await client.responses.create({
  model: "gpt-5.4",
  input: "Classify ticket"
});
"#;
        let fixed_ts_omitted = assert_round_trip(
            ts_omitted_no_comma,
            Language::Typescript,
            "src/triage.ts",
            RULE_OPENAI_RESPONSES_STORE_DEFAULT,
        );
        assert!(fixed_ts_omitted.contains("  input: \"Classify ticket\",\n  store: false\n"));

        let js_true = r#"const OpenAI = require("openai");
const client = new OpenAI();
client.responses.create({ model: "gpt-5.4", store: true, input: "hi" });
"#;
        let fixed_js_true = assert_round_trip(
            js_true,
            Language::Javascript,
            "src/triage.js",
            RULE_OPENAI_RESPONSES_STORE_DEFAULT,
        );
        assert!(fixed_js_true.contains("store: false"));

        // Non-object variable payload -> skipped_manual when finding provided.
        let ts_dynamic = r#"import OpenAI from "openai";
const client = new OpenAI();
client.responses.create(payload);
"#;
        let synthetic = Finding {
            rule_id: RULE_OPENAI_RESPONSES_STORE_DEFAULT.to_string(),
            severity: tt_inspect_core::Severity::Medium,
            file: "src/triage.ts".to_string(),
            line: 3,
            message: "synthetic".to_string(),
            confidence: 0.9,
            fix_hint: None,
        };
        let out_dyn = fix_source(
            ts_dynamic,
            Language::Typescript,
            "src/triage.ts",
            &[synthetic],
        );
        assert!(out_dyn.applied_edits.is_empty());
        assert!(out_dyn
            .skipped_manual
            .iter()
            .any(|s| s.rule_id == RULE_OPENAI_RESPONSES_STORE_DEFAULT));
    }

    // -----------------------------------------------------------------------
    // 9. model-reasoning-effort-default-high (Chat + Responses, Py & TS/JS)
    // -----------------------------------------------------------------------

    #[test]
    fn autofix_model_reasoning_effort_chat_and_responses_python_ts_js() {
        // Python Chat Completions explicit single-quoted 'high' -> 'medium'.
        let py_chat_high = r#"import openai
client = openai.OpenAI()
resp = client.chat.completions.create(
    model='o4-mini',
    reasoning_effort='high',
    messages=[{"role": "user", "content": "Hard problem."}],
)
"#;
        let fixed_py_high = assert_round_trip(
            py_chat_high,
            Language::Python,
            "src/solve.py",
            RULE_MODEL_REASONING_EFFORT_HIGH,
        );
        assert!(fixed_py_high.contains("reasoning_effort='medium',"));

        // Python Chat Completions omitted on o3 -> inserts reasoning_effort="medium".
        let py_chat_omitted = r#"import openai
client = openai.OpenAI()
resp = client.chat.completions.create(
    model="o3",
    messages=[{"role": "user", "content": "Solve."}],
)
"#;
        let fixed_py_omitted = assert_round_trip(
            py_chat_omitted,
            Language::Python,
            "src/solve.py",
            RULE_MODEL_REASONING_EFFORT_HIGH,
        );
        assert!(fixed_py_omitted.contains("    reasoning_effort=\"medium\",\n"));

        // Python Responses API explicit reasoning={"effort": "high"} on gpt-5.4.
        let py_resp_high = r#"from openai import OpenAI
client = OpenAI()
resp = client.responses.create(
    model="gpt-5.4",
    reasoning={"effort": "high"},
    store=False,
    input="Audit this diff.",
)
"#;
        let fixed_py_resp_high = assert_round_trip(
            py_resp_high,
            Language::Python,
            "src/solve.py",
            RULE_MODEL_REASONING_EFFORT_HIGH,
        );
        assert!(fixed_py_resp_high.contains(r#"reasoning={"effort": "medium"}"#));

        // Python Responses API omitted on o3 -> inserts reasoning={"effort": "medium"} AND store=False!
        let py_resp_omitted = r#"from openai import OpenAI
client = OpenAI()
resp = client.responses.create(
    model="o3",
    tools=MY_TOOLS,
    input="Solve.",
)
"#;
        let fixed_py_resp_omitted = assert_round_trip(
            py_resp_omitted,
            Language::Python,
            "src/solve.py",
            RULE_MODEL_REASONING_EFFORT_HIGH,
        );
        assert!(fixed_py_resp_omitted.contains(r#"prompt_cache_key="solve-v1""#));
        assert!(fixed_py_resp_omitted.contains(r#"reasoning={"effort": "medium"}"#));
        assert!(fixed_py_resp_omitted.contains("store=False"));

        // TypeScript Responses API explicit reasoning: { effort: 'high' } on gpt-5.4 -> preserves single quotes.
        let ts_resp_high = r#"import OpenAI from "openai";
const client = new OpenAI();
await client.responses.create({
  model: "gpt-5.4",
  reasoning: { effort: 'high' },
  store: false,
  input: "Audit PR.",
});
"#;
        let fixed_ts_resp_high = assert_round_trip(
            ts_resp_high,
            Language::Typescript,
            "src/solve.ts",
            RULE_MODEL_REASONING_EFFORT_HIGH,
        );
        assert!(fixed_ts_resp_high.contains("reasoning: { effort: 'medium' }"));

        // JavaScript Responses API omitted on o4-mini -> inserts reasoning: { effort: "medium" }.
        let js_resp_omitted = r#"const OpenAI = require("openai");
const client = new OpenAI();
await client.responses.create({
  model: "o4-mini",
  input: "Reason about this.",
});
"#;
        let fixed_js_resp_omitted = assert_round_trip(
            js_resp_omitted,
            Language::Javascript,
            "src/solve.js",
            RULE_MODEL_REASONING_EFFORT_HIGH,
        );
        assert!(fixed_js_resp_omitted.contains(r#"  reasoning: { effort: "medium" },"#));
        assert!(fixed_js_resp_omitted.contains("  store: false,"));

        // TypeScript Chat Completions omitted on o3-mini -> inserts reasoning_effort: "medium".
        let ts_chat_omitted = r#"import OpenAI from "openai";
const client = new OpenAI();
await client.chat.completions.create({
  model: "o3-mini",
  messages: [{ role: "user", content: "reason" }],
});
"#;
        let fixed_ts_chat = assert_round_trip(
            ts_chat_omitted,
            Language::Typescript,
            "src/solve.ts",
            RULE_MODEL_REASONING_EFFORT_HIGH,
        );
        assert!(fixed_ts_chat.contains(r#"  reasoning_effort: "medium","#));

        // Dynamic reasoning object variable -> skipped_manual!
        let py_dyn = r#"from openai import OpenAI
client = OpenAI()
client.responses.create(model="o3", reasoning=cfg, store=False, input="hi")
"#;
        let synthetic = Finding {
            rule_id: RULE_MODEL_REASONING_EFFORT_HIGH.to_string(),
            severity: tt_inspect_core::Severity::Medium,
            file: "src/solve.py".to_string(),
            line: 3,
            message: "synthetic".to_string(),
            confidence: 0.9,
            fix_hint: None,
        };
        let out_dyn = fix_source(py_dyn, Language::Python, "src/solve.py", &[synthetic]);
        assert!(out_dyn.applied_edits.is_empty());
        assert!(out_dyn
            .skipped_manual
            .iter()
            .any(|s| s.rule_id == RULE_MODEL_REASONING_EFFORT_HIGH));
    }

    // -----------------------------------------------------------------------
    // 10. model-deprecated (OpenAI, Anthropic, Google; Py & TS/JS + quote style)
    // -----------------------------------------------------------------------

    #[test]
    fn deprecated_model_replacements_all_exist_in_pricing_catalog() {
        assert_eq!(
            deprecated_model_replacement("gpt-4-turbo-preview"),
            Some("gpt-5.6-sol")
        );
        assert_eq!(
            deprecated_model_replacement("claude-3-haiku-20240307"),
            Some("claude-haiku-4-5")
        );
        assert_eq!(
            deprecated_model_replacement("text-davinci-003"),
            None,
            "moving off the Completions endpoint is more than a rename"
        );

        let unpriced: std::collections::BTreeSet<_> = tt_inspect_rules_tier1::model_retirements()
            .filter(|r| r.name_change_only)
            .map(|r| r.replacement)
            .filter(|m| crate::pricing::lookup(m).is_err())
            .collect();
        // Not in pricing.toml yet. Remove it here once it is.
        assert_eq!(
            unpriced.into_iter().collect::<Vec<_>>(),
            ["claude-sonnet-5-6"]
        );
    }

    #[test]
    fn autofix_model_deprecated_leaves_calls_the_replacement_would_reject() {
        let call = |model: &str, extra: &str| {
            format!(
                "from openai import OpenAI\nclient = OpenAI()\nclient.chat.completions.create(model=\"{model}\", {extra}, messages=m)\n"
            )
        };
        for extra in ["temperature=0.2", "max_tokens=100"] {
            let src = call("gpt-4-turbo", extra);
            let findings =
                findings_for_rule(&src, Language::Python, "src/chat.py", RULE_MODEL_DEPRECATED);
            assert_eq!(findings.len(), 1);
            let out = fix_source(&src, Language::Python, "src/chat.py", &findings);
            assert_eq!(out.fixed, src);
            assert!(out.skipped_manual[0].reason.contains("may reject"));
        }
        for (model, extra) in [
            ("gpt-4o", "tools=t"),
            ("o3", "tools=t"),
            ("gpt-4o", "**options"),
            ("gpt-5.1", "reasoning_effort=\"none\""),
        ] {
            let src = call(model, extra);
            let findings =
                findings_for_rule(&src, Language::Python, "src/chat.py", RULE_MODEL_DEPRECATED);
            assert_eq!(findings.len(), 1, "{model} {extra}");
            let out = fix_source(&src, Language::Python, "src/chat.py", &findings);
            assert_eq!(out.fixed, src, "{model} {extra}");
        }
        // The Responses API takes tools at any effort, so there the rename is enough.
        let fixed = assert_round_trip(
            "from openai import OpenAI\nclient = OpenAI()\nclient.responses.create(model=\"gpt-4o\", input=q, tools=t)\n",
            Language::Python,
            "src/chat.py",
            RULE_MODEL_DEPRECATED,
        );
        assert!(fixed.contains("gpt-6-luna"), "{fixed}");
        // o3-mini already rejects `max_tokens`, so the rename loses nothing.
        let fixed = assert_round_trip(
            &call("o3-mini", "max_tokens=100"),
            Language::Python,
            "src/chat.py",
            RULE_MODEL_DEPRECATED,
        );
        assert!(fixed.contains("max_completion_tokens=100"), "{fixed}");
    }

    #[test]
    fn autofix_model_deprecated_python_ts_js_preserves_quotes_and_skips_dynamic() {
        // Python double-quoted OpenAI + single-quoted Anthropic + Gemini GenerativeModel.
        let py_oai = r#"from openai import OpenAI
client = OpenAI()
resp = client.chat.completions.create(
    model="gpt-4-turbo-preview",
    max_completion_tokens=256,
    messages=[{"role": "user", "content": "hi"}],
)
"#;
        let fixed_py_oai = assert_round_trip(
            py_oai,
            Language::Python,
            "src/chat.py",
            RULE_MODEL_DEPRECATED,
        );
        assert!(fixed_py_oai.contains(r#"model="gpt-5.6-sol","#));

        let py_anth = r#"import anthropic
client = anthropic.Anthropic()
resp = client.messages.create(
    model='claude-3-opus-20240229',
    max_tokens=512,
    messages=[{'role': 'user', 'content': 'hi'}],
)
"#;
        let fixed_py_anth = assert_round_trip(
            py_anth,
            Language::Python,
            "src/claude.py",
            RULE_MODEL_DEPRECATED,
        );
        assert!(fixed_py_anth.contains("model='claude-opus-4-8',"));

        let py_gem = r#"import google.generativeai as genai
model = genai.GenerativeModel('gemini-1.5-flash')
"#;
        let fixed_py_gem = assert_round_trip(
            py_gem,
            Language::Python,
            "src/gemini.py",
            RULE_MODEL_DEPRECATED,
        );
        assert!(fixed_py_gem.contains("GenerativeModel('gemini-3.6-flash')"));

        // TypeScript single-quoted Anthropic + backtick Google.
        let ts_anth = r#"import Anthropic from "@anthropic-ai/sdk";
const client = new Anthropic();
await client.messages.create({
  model: 'claude-3-5-sonnet-20240620',
  max_tokens: 512,
  messages: [{ role: 'user', content: 'hi' }],
});
"#;
        let fixed_ts_anth = assert_round_trip(
            ts_anth,
            Language::Typescript,
            "src/claude.ts",
            RULE_MODEL_DEPRECATED,
        );
        assert!(fixed_ts_anth.contains("model: 'claude-sonnet-5-5',"));

        let js_oai = r#"const OpenAI = require("openai");
const client = new OpenAI();
client.chat.completions.create({
  model: `gpt-3.5-turbo-0613`,
  max_completion_tokens: 128,
  messages: [{ role: "user", content: "hi" }],
});
"#;
        // JS backtick literal with synthetic finding preserves backticks cleanly.
        let synthetic_bt = Finding {
            rule_id: RULE_MODEL_DEPRECATED.to_string(),
            severity: tt_inspect_core::Severity::Medium,
            file: "src/chat.js".to_string(),
            line: 3,
            message: "synthetic".to_string(),
            confidence: 0.95,
            fix_hint: None,
        };
        let out_bt = fix_source(js_oai, Language::Javascript, "src/chat.js", &[synthetic_bt]);
        assert_eq!(out_bt.applied_edits.len(), 1);
        assert!(out_bt.fixed.contains("model: `gpt-5.6-terra`,"));

        // Dynamic model variable -> skipped_manual!
        let py_dyn = r#"from openai import OpenAI
client = OpenAI()
client.chat.completions.create(model=MODEL_ID, messages=[])
"#;
        let synthetic_dyn = Finding {
            rule_id: RULE_MODEL_DEPRECATED.to_string(),
            severity: tt_inspect_core::Severity::Medium,
            file: "src/dyn.py".to_string(),
            line: 3,
            message: "synthetic".to_string(),
            confidence: 0.95,
            fix_hint: None,
        };
        let out_dyn = fix_source(py_dyn, Language::Python, "src/dyn.py", &[synthetic_dyn]);
        assert!(out_dyn.applied_edits.is_empty());
        assert!(out_dyn
            .skipped_manual
            .iter()
            .any(|s| s.rule_id == RULE_MODEL_DEPRECATED));
    }

    // -----------------------------------------------------------------------
    // 11. lib-anthropic-sdk-no-cache-control (Python & TS/JS + manual skip)
    // -----------------------------------------------------------------------

    #[test]
    fn autofix_lib_anthropic_sdk_no_cache_control_python_ts_js_and_skip_dynamic() {
        // Python with short inline static `system` string literal.
        let py_sys = r#"import anthropic
client = anthropic.Anthropic()
resp = client.messages.create(
    model="claude-sonnet-4-6",
    max_tokens=1024,
    system="You are a helpful coding assistant.",
    messages=[{"role": "user", "content": "hi"}],
)
"#;
        let fixed_py_sys = assert_round_trip(
            py_sys,
            Language::Python,
            "src/assistant.py",
            RULE_LIB_ANTHROPIC_SDK_NO_CACHE_CONTROL,
        );
        assert!(fixed_py_sys.contains(
            r#"system=[{"type": "text", "text": "You are a helpful coding assistant.", "cache_control": {"type": "ephemeral"}}]"#
        ));

        // TypeScript with inline static `system` string literal.
        let ts_sys = r#"import Anthropic from "@anthropic-ai/sdk";
const client = new Anthropic();
await client.messages.create({
  model: "claude-sonnet-4-6",
  max_tokens: 1024,
  system: "You are a concise SQL reviewer.",
  messages: [{ role: "user", content: "SELECT 1" }],
});
"#;
        let fixed_ts_sys = assert_round_trip(
            ts_sys,
            Language::Typescript,
            "src/sql.ts",
            RULE_LIB_ANTHROPIC_SDK_NO_CACHE_CONTROL,
        );
        assert!(fixed_ts_sys.contains(
            r#"system: [{ type: "text", text: "You are a concise SQL reviewer.", cache_control: { type: "ephemeral" } }]"#
        ));

        // JavaScript with inline `tools` array literal (no `system`), tested in isolation.
        let js_tools = r#"const Anthropic = require("@anthropic-ai/sdk");
const client = new Anthropic();
client.messages.create({
  model: "claude-sonnet-4-6",
  max_tokens: 512,
  tools: [{ name: "ping", input_schema: { type: "object" } }],
  messages: [{ role: "user", content: "hi" }],
});
"#;
        let lib_only = findings_for_rule(
            js_tools,
            Language::Javascript,
            "src/tools.js",
            RULE_LIB_ANTHROPIC_SDK_NO_CACHE_CONTROL,
        );
        assert_eq!(lib_only.len(), 1);
        let out_js_tools = fix_source(js_tools, Language::Javascript, "src/tools.js", &lib_only);
        assert_eq!(out_js_tools.applied_edits.len(), 1);
        assert_eq!(
            out_js_tools.applied_edits[0].rule_id,
            RULE_LIB_ANTHROPIC_SDK_NO_CACHE_CONTROL
        );
        assert!(out_js_tools
            .fixed
            .contains(r#"cache_control: { type: "ephemeral" }"#));
        assert!(findings_for_rule(
            &out_js_tools.fixed,
            Language::Javascript,
            "src/tools.js",
            RULE_LIB_ANTHROPIC_SDK_NO_CACHE_CONTROL
        )
        .is_empty());

        // Dynamic system variable and no inline tools -> skipped_manual!
        let py_dyn = r#"import anthropic
client = anthropic.Anthropic()
resp = client.messages.create(
    model="claude-sonnet-4-6",
    max_tokens=1024,
    system=build_system_prompt(),
    messages=[{"role": "user", "content": "hi"}],
)
"#;
        let f_dyn = run_all_rules(py_dyn, Language::Python, "src/dyn.py");
        assert!(f_dyn
            .iter()
            .any(|f| f.rule_id == RULE_LIB_ANTHROPIC_SDK_NO_CACHE_CONTROL));
        let out_dyn = fix_source(py_dyn, Language::Python, "src/dyn.py", &f_dyn);
        assert!(out_dyn.applied_edits.is_empty());
        assert_eq!(out_dyn.fixed, py_dyn);
        assert!(out_dyn
            .skipped_manual
            .iter()
            .any(|s| s.rule_id == RULE_LIB_ANTHROPIC_SDK_NO_CACHE_CONTROL));
    }

    // -----------------------------------------------------------------------
    // 12. prompt-volatile-in-system-prompt (Py & TS/JS leading/trailing + skip)
    // -----------------------------------------------------------------------

    #[test]
    fn autofix_prompt_volatile_in_system_prompt_python_ts_js_and_skips_complex() {
        // Python single-line f-string with trailing volatile line separated by `\n`.
        let py_trailing = r#"import anthropic
from datetime import datetime

client = anthropic.Anthropic()
resp = client.messages.create(
    model="claude-sonnet-4-6",
    max_tokens=1024,
    system=f"You are a helpful coding assistant.\nCurrent time: {datetime.now()}",
    messages=[{"role": "user", "content": "hi"}],
)
"#;
        let fixed_py_trailing = assert_round_trip(
            py_trailing,
            Language::Python,
            "src/chat.py",
            RULE_PROMPT_VOLATILE_IN_SYSTEM_PROMPT,
        );
        assert!(fixed_py_trailing.contains(
            r#"{"type": "text", "text": "You are a helpful coding assistant.", "cache_control": {"type": "ephemeral"}}"#
        ));
        assert!(fixed_py_trailing
            .contains(r#"{"type": "text", "text": f"Current time: {datetime.now()}"}"#));
        // Also clears lib-anthropic-sdk-no-cache-control in the same pass!
        assert!(findings_for_rule(
            &fixed_py_trailing,
            Language::Python,
            "src/chat.py",
            RULE_LIB_ANTHROPIC_SDK_NO_CACHE_CONTROL
        )
        .is_empty());

        // Python triple-quoted multiline f-string with leading volatile date.today() line.
        let py_leading = r#"import anthropic
from datetime import date

client = anthropic.Anthropic()
resp = client.messages.create(
    model="claude-sonnet-4-6",
    max_tokens=1024,
    system=f"""Today: {date.today()}
You are a strict compliance auditor.
Always cite policy sections.""",
    messages=[{"role": "user", "content": "audit"}],
)
"#;
        let fixed_py_leading = assert_round_trip(
            py_leading,
            Language::Python,
            "src/audit.py",
            RULE_PROMPT_VOLATILE_IN_SYSTEM_PROMPT,
        );
        assert!(fixed_py_leading.contains(
            "\"type\": \"text\", \"text\": \"\"\"You are a strict compliance auditor.\nAlways cite policy sections.\"\"\", \"cache_control\": {\"type\": \"ephemeral\"}"
        ));
        assert!(fixed_py_leading.contains(r#"{"type": "text", "text": f"Today: {date.today()}"}"#));

        // TypeScript template literal with trailing volatile crypto.randomUUID() separated by `\n`.
        let ts_trailing = r#"import Anthropic from "@anthropic-ai/sdk";

const client = new Anthropic();
await client.messages.create({
  model: "claude-sonnet-4-6",
  max_tokens: 1024,
  system: `You are a principal Rust engineer.\nRequest ID: ${crypto.randomUUID()}`,
  messages: [{ role: "user", content: "review" }],
});
"#;
        let fixed_ts_trailing = assert_round_trip(
            ts_trailing,
            Language::Typescript,
            "src/review.ts",
            RULE_PROMPT_VOLATILE_IN_SYSTEM_PROMPT,
        );
        assert!(fixed_ts_trailing.contains(
            r#"{ type: "text", text: `You are a principal Rust engineer.`, cache_control: { type: "ephemeral" } }"#
        ));
        assert!(fixed_ts_trailing
            .contains(r#"{ type: "text", text: `Request ID: ${crypto.randomUUID()}` }"#));

        // JavaScript multiline template literal with leading `new Date().toISOString()`.
        let js_leading = r#"const Anthropic = require("@anthropic-ai/sdk");

const client = new Anthropic();
client.messages.create({
  model: "claude-sonnet-4-6",
  max_tokens: 512,
  system: `Timestamp: ${new Date().toISOString()}
You summarize engineering RFCs.
Respond in bullet points.`,
  messages: [{ role: "user", content: "summarize" }],
});
"#;
        let fixed_js_leading = assert_round_trip(
            js_leading,
            Language::Javascript,
            "src/rfc.js",
            RULE_PROMPT_VOLATILE_IN_SYSTEM_PROMPT,
        );
        assert!(fixed_js_leading.contains(
            "{ type: \"text\", text: `You summarize engineering RFCs.\nRespond in bullet points.`, cache_control: { type: \"ephemeral\" } }"
        ));
        assert!(fixed_js_leading
            .contains(r#"{ type: "text", text: `Timestamp: ${new Date().toISOString()}` }"#));

        // Mid-paragraph volatile interpolation -> skipped_manual!
        let py_mid = r#"import anthropic
from datetime import datetime

client = anthropic.Anthropic()
resp = client.messages.create(
    model="claude-sonnet-4-6",
    max_tokens=1024,
    system=f"You are helpful. Today is {datetime.now()} and you must be brief.",
    messages=[{"role": "user", "content": "hi"}],
)
"#;
        let f_mid = run_all_rules(py_mid, Language::Python, "src/mid.py");
        assert!(f_mid
            .iter()
            .any(|f| f.rule_id == RULE_PROMPT_VOLATILE_IN_SYSTEM_PROMPT));
        let out_mid = fix_source(py_mid, Language::Python, "src/mid.py", &f_mid);
        assert!(!out_mid
            .applied_edits
            .iter()
            .any(|e| e.rule_id == RULE_PROMPT_VOLATILE_IN_SYSTEM_PROMPT));
        assert!(out_mid
            .skipped_manual
            .iter()
            .any(|s| s.rule_id == RULE_PROMPT_VOLATILE_IN_SYSTEM_PROMPT));

        // Volatile line in the middle of a 3-line template -> skipped_manual!
        let ts_middle_line = r#"import Anthropic from "@anthropic-ai/sdk";

const client = new Anthropic();
await client.messages.create({
  model: "claude-sonnet-4-6",
  max_tokens: 1024,
  system: `Line 1 static\nNow: ${Date.now()}\nLine 3 static`,
  messages: [{ role: "user", content: "hi" }],
});
"#;
        let f_ml = run_all_rules(ts_middle_line, Language::Typescript, "src/mid.ts");
        assert!(f_ml
            .iter()
            .any(|f| f.rule_id == RULE_PROMPT_VOLATILE_IN_SYSTEM_PROMPT));
        let out_ml = fix_source(ts_middle_line, Language::Typescript, "src/mid.ts", &f_ml);
        assert!(!out_ml
            .applied_edits
            .iter()
            .any(|e| e.rule_id == RULE_PROMPT_VOLATILE_IN_SYSTEM_PROMPT));
        assert!(out_ml
            .skipped_manual
            .iter()
            .any(|s| s.rule_id == RULE_PROMPT_VOLATILE_IN_SYSTEM_PROMPT));
    }

    // -----------------------------------------------------------------------
    // Bonus opt-in: --default-max-tokens <N> for output-no-max-tokens
    // -----------------------------------------------------------------------

    #[test]
    fn opt_in_default_max_tokens_patches_provider_specific_param_and_is_off_by_default() {
        let py_oai_chat = r#"from openai import OpenAI
client = OpenAI()
resp = client.chat.completions.create(
    model="gpt-5.4",
    messages=[{"role": "user", "content": "hi"}],
)
"#;
        // Default FixOptions (None) must NOT touch output-no-max-tokens.
        let initial = run_all_rules(py_oai_chat, Language::Python, "src/chat.py");
        assert!(initial
            .iter()
            .any(|f| f.rule_id == RULE_OUTPUT_NO_MAX_TOKENS));
        let default_out = fix_source(py_oai_chat, Language::Python, "src/chat.py", &initial);
        assert!(!default_out
            .applied_edits
            .iter()
            .any(|e| e.rule_id == RULE_OUTPUT_NO_MAX_TOKENS));
        assert!(default_out
            .skipped_manual
            .iter()
            .any(|s| s.rule_id == RULE_OUTPUT_NO_MAX_TOKENS));

        // With FixOptions { default_max_tokens: Some(1024) }: inserts max_completion_tokens=1024!
        let opts = FixOptions {
            default_max_tokens: Some(1024),
        };
        let opt_out =
            fix_source_with_options(py_oai_chat, Language::Python, "src/chat.py", &initial, opts);
        assert!(opt_out
            .applied_edits
            .iter()
            .any(|e| e.rule_id == RULE_OUTPUT_NO_MAX_TOKENS));
        assert!(opt_out.fixed.contains("    max_completion_tokens=1024,\n"));
        assert!(!parse_cached(&opt_out.fixed, Language::Python)
            .unwrap()
            .root_node()
            .has_error());
        assert!(findings_for_rule(
            &opt_out.fixed,
            Language::Python,
            "src/chat.py",
            RULE_OUTPUT_NO_MAX_TOKENS
        )
        .is_empty());

        // Second pass with same FixOptions is strictly idempotent.
        let second_f = run_all_rules(&opt_out.fixed, Language::Python, "src/chat.py");
        let second_out = fix_source_with_options(
            &opt_out.fixed,
            Language::Python,
            "src/chat.py",
            &second_f,
            opts,
        );
        assert!(second_out.applied_edits.is_empty());

        // Anthropic messages.create -> max_tokens: 512 (TypeScript).
        let ts_anth = r#"import Anthropic from "@anthropic-ai/sdk";
const client = new Anthropic();
await client.messages.create({
  model: "claude-sonnet-4-6",
  system: [{ type: "text", text: "hi", cache_control: { type: "ephemeral" } }],
  messages: [{ role: "user", content: "hi" }],
});
"#;
        let f_anth = run_all_rules(ts_anth, Language::Typescript, "src/anth.ts");
        let out_anth = fix_source_with_options(
            ts_anth,
            Language::Typescript,
            "src/anth.ts",
            &f_anth,
            FixOptions {
                default_max_tokens: Some(512),
            },
        );
        assert!(out_anth.fixed.contains("  max_tokens: 512,\n"));
        assert!(findings_for_rule(
            &out_anth.fixed,
            Language::Typescript,
            "src/anth.ts",
            RULE_OUTPUT_NO_MAX_TOKENS
        )
        .is_empty());

        // OpenAI responses.create on o3 -> combines max_output_tokens + reasoning + store=False cleanly!
        let py_resp = r#"from openai import OpenAI
client = OpenAI()
resp = client.responses.create(
    model="o3",
    input="Analyze this.",
)
"#;
        let f_resp = run_all_rules(py_resp, Language::Python, "src/resp.py");
        let out_resp =
            fix_source_with_options(py_resp, Language::Python, "src/resp.py", &f_resp, opts);
        assert!(!out_resp.rolled_back_on_syntax_error);
        assert!(out_resp.fixed.contains("max_output_tokens=1024"));
        assert!(out_resp.fixed.contains(r#"reasoning={"effort": "medium"}"#));
        assert!(out_resp.fixed.contains("store=False"));
        assert!(findings_for_rule(
            &out_resp.fixed,
            Language::Python,
            "src/resp.py",
            RULE_OUTPUT_NO_MAX_TOKENS
        )
        .is_empty());
    }

    // -----------------------------------------------------------------------
    // SARIF fixes conversion (`--fix-dry-run --format sarif`)
    // -----------------------------------------------------------------------

    #[test]
    fn sarif_fixes_from_report_maps_edits_to_valid_sarif_artifact_changes() {
        let tmp = tempfile::tempdir().unwrap();
        let src_dir = tmp.path().join("src");
        std::fs::create_dir_all(&src_dir).unwrap();
        let file = src_dir.join("legacy.py");
        std::fs::write(
            &file,
            r#"from openai import OpenAI
client = OpenAI()
resp = client.chat.completions.create(
    model="gpt-4-turbo-preview",
    max_completion_tokens=256,
    messages=[{"role": "user", "content": "hi"}],
)
"#,
        )
        .unwrap();

        let report = fix_path_with_every_rule(&src_dir, FixMode::DryRun).unwrap();
        let sarif_fixes = sarif_fixes_from_report(&report);
        assert!(
            !sarif_fixes.is_empty(),
            "expected at least one SARIF fix from dry-run report"
        );

        let sarif_json = tt_inspect_core::output::format_sarif_with_fixes(
            &report.initial_findings,
            &sarif_fixes,
        );
        let parsed: serde_json::Value =
            serde_json::from_str(&sarif_json).expect("SARIF with fixes must be valid JSON");
        let results = parsed["runs"][0]["results"].as_array().unwrap();
        let dep_result = results
            .iter()
            .find(|r| r["ruleId"] == RULE_MODEL_DEPRECATED)
            .expect("model-deprecated result present");
        assert_eq!(dep_result["properties"]["autofixable"], true);
        let fixes = dep_result["fixes"].as_array().expect("fixes attached");
        assert_eq!(fixes.len(), 1);
        let repl = &fixes[0]["artifactChanges"][0]["replacements"][0];
        assert_eq!(repl["deletedRegion"]["startLine"], 4);
        assert_eq!(repl["insertedContent"]["text"], "\"gpt-5.6-sol\"");
    }

    // -----------------------------------------------------------------------
    // 13. openai-stream-missing-include-usage (Python, TS, JS + inline map)
    // -----------------------------------------------------------------------

    #[test]
    fn autofix_openai_stream_missing_include_usage_python_ts_and_js() {
        let py_omitted = r#"from openai import OpenAI
client = OpenAI()
resp = client.chat.completions.create(
    model="gpt-5.4",
    messages=[{"role": "user", "content": "hi"}],
    stream=True,
)
"#;
        let fixed_py = assert_round_trip(
            py_omitted,
            Language::Python,
            "src/stream_chat.py",
            RULE_OPENAI_STREAM_MISSING_INCLUDE_USAGE,
        );
        assert!(fixed_py.contains(r#"stream_options={"include_usage": True}"#));

        let py_inline_empty = r#"from openai import OpenAI
client = OpenAI()
resp = client.chat.completions.create(
    model="gpt-5.4",
    messages=[{"role": "user", "content": "hi"}],
    stream=True,
    stream_options={},
)
"#;
        let fixed_empty = assert_round_trip(
            py_inline_empty,
            Language::Python,
            "src/stream_chat.py",
            RULE_OPENAI_STREAM_MISSING_INCLUDE_USAGE,
        );
        assert!(fixed_empty.contains(r#"stream_options={"include_usage": True}"#));

        let py_inline_false = r#"from openai import OpenAI
client = OpenAI()
resp = client.chat.completions.create(
    model="gpt-5.4",
    messages=[{"role": "user", "content": "hi"}],
    stream=True,
    stream_options={"include_usage": False},
)
"#;
        let fixed_false = assert_round_trip(
            py_inline_false,
            Language::Python,
            "src/stream_chat.py",
            RULE_OPENAI_STREAM_MISSING_INCLUDE_USAGE,
        );
        assert!(fixed_false.contains(r#"stream_options={"include_usage": True}"#));

        let ts_omitted = r#"import OpenAI from "openai";
const client = new OpenAI();
export async function ask(prompt: string) {
  return client.chat.completions.create({
    model: "gpt-5.4",
    messages: [{ role: "user", content: prompt }],
    stream: true,
  });
}
"#;
        let fixed_ts = assert_round_trip(
            ts_omitted,
            Language::Typescript,
            "src/stream_chat.ts",
            RULE_OPENAI_STREAM_MISSING_INCLUDE_USAGE,
        );
        assert!(fixed_ts.contains("stream_options: { include_usage: true }"));

        let ts_inline_obj = r#"import OpenAI from "openai";
const client = new OpenAI();
await client.chat.completions.create({
  model: "gpt-5.4",
  messages: [{ role: "user", content: "hi" }],
  stream: true,
  stream_options: { chunk_size: 16 },
});
"#;
        let fixed_ts_obj = assert_round_trip(
            ts_inline_obj,
            Language::Typescript,
            "src/stream_chat.ts",
            RULE_OPENAI_STREAM_MISSING_INCLUDE_USAGE,
        );
        assert!(fixed_ts_obj.contains("stream_options: { chunk_size: 16, include_usage: true }"));

        let js_null = r#"const OpenAI = require("openai");
const client = new OpenAI();
client.chat.completions.create({
  model: "gpt-5.4",
  messages: [{ role: "user", content: "hi" }],
  stream: true,
  stream_options: null,
});
"#;
        let fixed_js = assert_round_trip(
            js_null,
            Language::Javascript,
            "src/stream_chat.js",
            RULE_OPENAI_STREAM_MISSING_INCLUDE_USAGE,
        );
        assert!(fixed_js.contains("stream_options: { include_usage: true }"));
    }

    // -----------------------------------------------------------------------
    // 14. model-thinking-budget-excessive (Anthropic + Gemini Python & TS/JS)
    // -----------------------------------------------------------------------

    #[test]
    fn autofix_model_thinking_budget_excessive_clamps_to_8192_preserving_formatting() {
        let py_anth = r#"import anthropic
client = anthropic.Anthropic()
resp = client.messages.create(
    model="claude-sonnet-4-6",
    max_tokens=32000,
    thinking={"type": "enabled", "budget_tokens": 24_000},  # keep comment
    messages=[{"role": "user", "content": "Solve."}],
)
"#;
        let fixed_py_anth = assert_round_trip(
            py_anth,
            Language::Python,
            "src/think.py",
            RULE_MODEL_THINKING_BUDGET_EXCESSIVE,
        );
        assert!(fixed_py_anth
            .contains(r#"thinking={"type": "enabled", "budget_tokens": 8192},  # keep comment"#));

        let py_gem = r#"from google import genai
from google.genai import types
client = genai.Client()
resp = client.models.generate_content(
    model="gemini-2.5-pro",
    contents="Debug.",
    config=types.GenerateContentConfig(
        thinking_config=types.ThinkingConfig(
            thinking_budget=24576,  # preserve trailing comment
        ),
    ),
)
"#;
        let fixed_py_gem = assert_round_trip(
            py_gem,
            Language::Python,
            "src/gem.py",
            RULE_MODEL_THINKING_BUDGET_EXCESSIVE,
        );
        assert!(fixed_py_gem.contains("thinking_budget=8192,  # preserve trailing comment"));

        let ts_anth = r#"import Anthropic from "@anthropic-ai/sdk";
const client = new Anthropic();
await client.messages.stream({
  model: "claude-opus-4-7",
  max_tokens: 32000,
  thinking: { type: "enabled", budget_tokens: 32000 },
  messages: [{ role: "user", content: "Prove." }],
});
"#;
        let fixed_ts_anth = assert_round_trip(
            ts_anth,
            Language::Typescript,
            "src/think.ts",
            RULE_MODEL_THINKING_BUDGET_EXCESSIVE,
        );
        assert!(fixed_ts_anth.contains(r#"thinking: { type: "enabled", budget_tokens: 8192 }"#));

        let ts_gem = r#"import { GoogleGenAI } from "@google/genai";
const ai = new GoogleGenAI({});
await ai.models.generateContent({
  model: "gemini-2.5-pro",
  contents: "Analyze.",
  config: {
    thinkingConfig: {
      thinkingBudget: 20_000,
    },
  },
});
"#;
        let fixed_ts_gem = assert_round_trip(
            ts_gem,
            Language::Typescript,
            "src/gem.ts",
            RULE_MODEL_THINKING_BUDGET_EXCESSIVE,
        );
        assert!(fixed_ts_gem.contains("thinkingBudget: 8192,"));
    }

    // -----------------------------------------------------------------------
    // 15. cache-openai-prompt-cache-retention-eligible (Python, TS, JS + multi-fix)
    // -----------------------------------------------------------------------

    #[test]
    fn autofix_openai_prompt_cache_retention_and_multi_fix_coexistence() {
        let big = "Evaluate every API endpoint against security, idempotency, latency, and schema invariants carefully. "
            .repeat(340);

        // Single Python streaming call hitting cache key + stream include_usage + 24h retention!
        let py_combo = format!(
            r#"from openai import OpenAI
client = OpenAI()
resp = client.chat.completions.create(
    model="gpt-5.4",
    stream=True,
    messages=[
        {{"role": "system", "content": "{big}"}},
        {{"role": "user", "content": "check"}},
    ],
)
"#
        );
        let initial = run_all_rules(&py_combo, Language::Python, "src/reviewer.py");
        for expected_rule in [
            RULE_OPENAI_CACHE_KEY,
            RULE_OPENAI_STREAM_MISSING_INCLUDE_USAGE,
            RULE_OPENAI_PROMPT_CACHE_RETENTION_ELIGIBLE,
        ] {
            assert!(
                initial.iter().any(|f| f.rule_id == expected_rule),
                "expected {expected_rule} to fire on combo call"
            );
        }
        let outcome = fix_source(&py_combo, Language::Python, "src/reviewer.py", &initial);
        assert!(!outcome.rolled_back_on_syntax_error);
        assert!(outcome.fixed.contains(r#"prompt_cache_key="reviewer-v1""#));
        assert!(outcome.fixed.contains(r#"prompt_cache_retention="24h""#));
        assert!(outcome
            .fixed
            .contains(r#"stream_options={"include_usage": True}"#));
        assert!(
            !parse_cached(&outcome.fixed, Language::Python)
                .unwrap()
                .root_node()
                .has_error(),
            "combined autofix output must parse cleanly"
        );
        let after = run_all_rules(&outcome.fixed, Language::Python, "src/reviewer.py");
        for fixed_rule in [
            RULE_OPENAI_CACHE_KEY,
            RULE_OPENAI_STREAM_MISSING_INCLUDE_USAGE,
            RULE_OPENAI_PROMPT_CACHE_RETENTION_ELIGIBLE,
        ] {
            assert!(
                !after.iter().any(|f| f.rule_id == fixed_rule),
                "expected {fixed_rule} to be resolved after combo fix"
            );
        }

        // TypeScript Responses API on gpt-6.1 -> prompt_cache_retention: "24h"
        let ts_gpt6 = format!(
            r#"import OpenAI from "openai";
const client = new OpenAI();
await client.responses.create({{
  model: "gpt-6.1",
  instructions: "{big}",
  input: userQuery,
}});
"#
        );
        let fixed_ts = assert_round_trip(
            &ts_gpt6,
            Language::Typescript,
            "src/reviewer.ts",
            RULE_OPENAI_PROMPT_CACHE_RETENTION_ELIGIBLE,
        );
        assert!(fixed_ts.contains(r#"prompt_cache_retention: "24h""#));

        // JSON and SARIF fix metadata cover all 3 new autofixers cleanly.
        let dir = tempfile::tempdir().unwrap();
        let src_dir = dir.path().join("src");
        std::fs::create_dir_all(&src_dir).unwrap();
        let py_path = src_dir.join("wave8.py");
        let py_all_three = format!(
            r#"from openai import OpenAI
import anthropic
oai = OpenAI()
anth = anthropic.Anthropic()
oai.chat.completions.create(
    model="gpt-5.4",
    stream=True,
    messages=[{{"role": "system", "content": "{big}"}}],
)
anth.messages.create(
    model="claude-sonnet-4-6",
    max_tokens=32000,
    thinking={{"type": "enabled", "budget_tokens": 24000}},
    messages=[{{"role": "user", "content": "hi"}}],
)
"#
        );
        std::fs::write(&py_path, py_all_three).unwrap();

        let dry = fix_path_with_every_rule(&src_dir, FixMode::DryRun).unwrap();
        let json_str = tt_inspect_core::output::format_json(&dry.initial_findings);
        let json_val: serde_json::Value = serde_json::from_str(&json_str).unwrap();
        let arr = json_val.as_array().unwrap();
        for rule_id in [
            RULE_OPENAI_STREAM_MISSING_INCLUDE_USAGE,
            RULE_MODEL_THINKING_BUDGET_EXCESSIVE,
            RULE_OPENAI_PROMPT_CACHE_RETENTION_ELIGIBLE,
        ] {
            let entry = arr
                .iter()
                .find(|v| v["rule_id"] == rule_id)
                .unwrap_or_else(|| panic!("expected JSON finding for {rule_id}"));
            assert_eq!(entry["autofixable"], true);
        }

        let sarif_fixes = sarif_fixes_from_report(&dry);
        let sarif_str =
            tt_inspect_core::output::format_sarif_with_fixes(&dry.initial_findings, &sarif_fixes);
        let sarif_val: serde_json::Value = serde_json::from_str(&sarif_str).unwrap();
        let results = sarif_val["runs"][0]["results"].as_array().unwrap();
        for rule_id in [
            RULE_OPENAI_STREAM_MISSING_INCLUDE_USAGE,
            RULE_MODEL_THINKING_BUDGET_EXCESSIVE,
            RULE_OPENAI_PROMPT_CACHE_RETENTION_ELIGIBLE,
        ] {
            let res = results
                .iter()
                .find(|r| r["ruleId"] == rule_id)
                .unwrap_or_else(|| panic!("expected SARIF result for {rule_id}"));
            assert_eq!(res["properties"]["autofixable"], true);
            let fixes = res["fixes"].as_array().expect("SARIF fixes present");
            assert!(!fixes.is_empty());
            assert!(fixes[0]["artifactChanges"][0]["replacements"].is_array());
        }
    }

    #[test]
    fn ast_syntax_guard_rolls_back_corrupt_edit_on_new_autofixer_rules() {
        let src = r#"import anthropic
client = anthropic.Anthropic()
client.messages.create(
    model="claude-sonnet-4-6",
    max_tokens=32000,
    thinking={"type": "enabled", "budget_tokens": 24000},
    messages=[{"role": "user", "content": "hi"}],
)
"#;
        let pos = src.find("24000").unwrap();
        let corrupt = TextEdit {
            start: pos,
            end: pos + 5,
            replacement: "8192 ]]] ???".to_string(),
            rule_id: RULE_MODEL_THINKING_BUDGET_EXCESSIVE.to_string(),
            description: "deliberately broken edit".to_string(),
        };
        let err = apply_edits_with_ast_guard(src, Language::Python, vec![corrupt]).unwrap_err();
        assert!(matches!(err, AstGuardError::SyntaxErrorsIncreased { .. }));
    }

    // -----------------------------------------------------------------------
    // 16–20. Wave 10A-2 framework/SDK autofixers (OpenAI reasoning, Vercel AI,
    //        LangGraph/AgentExecutor, Gemini CachedContent TTL)
    // -----------------------------------------------------------------------

    #[test]
    fn autofix_openai_reasoning_deprecated_max_tokens_renames_in_py_ts_js() {
        let py = r#"from openai import OpenAI
client = OpenAI()
resp = client.chat.completions.create(
    model="o3-mini",
    max_tokens=1024,
    messages=[{"role": "user", "content": "Prove it."}],
)
"#;
        let fixed_py = assert_round_trip(
            py,
            Language::Python,
            "src/reason.py",
            RULE_OPENAI_REASONING_DEPRECATED_MAX_TOKENS,
        );
        assert!(fixed_py.contains("max_completion_tokens=1024,"));
        assert!(!fixed_py.contains("max_tokens="));

        let ts_shorthand = r#"import OpenAI from "openai";
const client = new OpenAI();
export async function run(max_tokens: number, prompt: string) {
  return client.chat.completions.create({
    model: "gpt-5.4",
    max_tokens,
    messages: [{ role: "user", content: prompt }],
  });
}
"#;
        let fixed_ts = assert_round_trip(
            ts_shorthand,
            Language::Typescript,
            "src/reason.ts",
            RULE_OPENAI_REASONING_DEPRECATED_MAX_TOKENS,
        );
        assert!(fixed_ts.contains("max_completion_tokens: max_tokens,"));

        let js_quoted = r#"const OpenAI = require("openai");
const client = new OpenAI();
client.chat.completions.create({
  model: 'gpt-6',
  'max_tokens': 2048,
  messages: [{ role: 'user', content: 'Hi' }],
});
"#;
        let fixed_js = assert_round_trip(
            js_quoted,
            Language::Javascript,
            "src/reason.js",
            RULE_OPENAI_REASONING_DEPRECATED_MAX_TOKENS,
        );
        assert!(fixed_js.contains("'max_completion_tokens': 2048,"));
    }

    #[test]
    fn autofix_vercel_ai_steps_and_anthropic_cache_coexist_cleanly() {
        let big = "Follow every API security and schema compliance guideline strictly. ".repeat(70);
        let ts_combo = format!(
            r#"import {{ generateText, tool }} from "ai";
import {{ anthropic }} from "@ai-sdk/anthropic";

export async function runAgent(prompt: string) {{
  return generateText({{
    model: anthropic("claude-sonnet-4-6"),
    system: `{big}`,
    tools: {{
      searchDocs: tool({{ description: "Search docs" }}),
    }},
    prompt,
  }});
}}
"#
        );

        let initial = run_all_rules(&ts_combo, Language::Typescript, "src/vercel_agent.ts");
        assert!(initial
            .iter()
            .any(|f| f.rule_id == RULE_VERCEL_AI_UNBOUNDED_TOOL_STEPS));
        assert!(initial
            .iter()
            .any(|f| f.rule_id == RULE_VERCEL_AI_ANTHROPIC_CACHE_MISSING));

        let outcome = fix_source(
            &ts_combo,
            Language::Typescript,
            "src/vercel_agent.ts",
            &initial,
        );
        assert!(!outcome.rolled_back_on_syntax_error);
        assert!(outcome.fixed.contains("maxSteps: 10"));
        assert!(outcome.fixed.contains(
            r#"providerOptions: { anthropic: { cacheControl: { type: "ephemeral" } } }"#
        ));
        assert!(!parse_cached(&outcome.fixed, Language::Typescript)
            .unwrap()
            .root_node()
            .has_error());

        let after = run_all_rules(&outcome.fixed, Language::Typescript, "src/vercel_agent.ts");
        assert!(!after
            .iter()
            .any(|f| f.rule_id == RULE_VERCEL_AI_UNBOUNDED_TOOL_STEPS));
        assert!(!after
            .iter()
            .any(|f| f.rule_id == RULE_VERCEL_AI_ANTHROPIC_CACHE_MISSING));

        // Clamping excessive maxSteps > 25 -> 10.
        let ts_clamp = r#"import { streamText } from "ai";
import { openai } from "@ai-sdk/openai";
export async function run(prompt: string, tools: any) {
  return streamText({
    model: openai("gpt-5.4"),
    tools,
    maxSteps: 42,
    prompt,
  });
}
"#;
        let fixed_clamp = assert_round_trip(
            ts_clamp,
            Language::Typescript,
            "src/clamp.ts",
            RULE_VERCEL_AI_UNBOUNDED_TOOL_STEPS,
        );
        assert!(fixed_clamp.contains("maxSteps: 10,"));
    }

    #[test]
    fn autofix_langgraph_recursion_limit_and_agent_executor_py_and_ts() {
        let py_lg = r#"from langgraph.graph import StateGraph
app = StateGraph(dict).compile()
res = app.invoke({"messages": []}, config={"recursion_limit": 200})
"#;
        let fixed_py_lg = assert_round_trip(
            py_lg,
            Language::Python,
            "src/graph.py",
            RULE_LANGGRAPH_RECURSION_LIMIT_UNBOUNDED,
        );
        assert!(fixed_py_lg.contains(r#"{"recursion_limit": 25}"#));

        let ts_lg = r#"import { StateGraph } from "@langchain/langgraph";
const app = new StateGraph(Annotation).compile();
export async function run(input: any) {
  return app.stream(input, { recursionLimit: 120 });
}
"#;
        let fixed_ts_lg = assert_round_trip(
            ts_lg,
            Language::Typescript,
            "src/graph.ts",
            RULE_LANGGRAPH_RECURSION_LIMIT_UNBOUNDED,
        );
        assert!(fixed_ts_lg.contains("recursionLimit: 25"));

        let py_exec = r#"from langchain.agents import AgentExecutor
executor = AgentExecutor(
    agent=agent,
    tools=tools,
)
"#;
        let fixed_py_exec = assert_round_trip(
            py_exec,
            Language::Python,
            "src/exec.py",
            RULE_LANGGRAPH_RECURSION_LIMIT_UNBOUNDED,
        );
        assert!(fixed_py_exec.contains("max_iterations=15"));

        let ts_exec = r#"import { AgentExecutor } from "langchain/agents";
export const executor = new AgentExecutor({
  agent,
  tools,
});
"#;
        let fixed_ts_exec = assert_round_trip(
            ts_exec,
            Language::Typescript,
            "src/exec.ts",
            RULE_LANGGRAPH_RECURSION_LIMIT_UNBOUNDED,
        );
        assert!(fixed_ts_exec.contains("maxIterations: 15"));
    }

    #[test]
    fn autofix_gemini_cached_content_ttl_clamps_and_inserts() {
        let py_clamp = r#"from google import genai
from google.genai import types
client = genai.Client()
cache = client.caches.create(
    model="gemini-2.5-pro",
    config=types.CreateCachedContentConfig(
        contents=["doc"],
        ttl="86400s",
    ),
)
"#;
        let fixed_py_clamp = assert_round_trip(
            py_clamp,
            Language::Python,
            "src/gem_cache.py",
            RULE_GEMINI_CACHED_CONTENT_EXCESSIVE_TTL,
        );
        assert!(fixed_py_clamp.contains(r#"ttl="3600s""#));

        let py_td = r#"import datetime
from google.generativeai import caching
cache = caching.CachedContent.create(
    model="models/gemini-2.5-pro",
    contents=["doc"],
    ttl=datetime.timedelta(hours=24),
)
"#;
        let fixed_py_td = assert_round_trip(
            py_td,
            Language::Python,
            "src/gem_legacy.py",
            RULE_GEMINI_CACHED_CONTENT_EXCESSIVE_TTL,
        );
        assert!(fixed_py_td.contains("ttl=datetime.timedelta(hours=1)"));

        let ts_insert = r#"import { GoogleGenAI } from "@google/genai";
const ai = new GoogleGenAI({});
export async function buildCache(doc: string) {
  return ai.caches.create({
    model: "gemini-2.5-pro",
    config: {
      contents: [doc],
    },
  });
}
"#;
        let fixed_ts = assert_round_trip(
            ts_insert,
            Language::Typescript,
            "src/gem_cache.ts",
            RULE_GEMINI_CACHED_CONTENT_EXCESSIVE_TTL,
        );
        assert!(fixed_ts.contains(r#"ttl: "3600s""#));
    }

    // -----------------------------------------------------------------------
    // 21–25. Wave 16A-1 autofixers (OpenAI Responses tool calls, web search
    //        context size, Anthropic effort, volatile cache key, dynamic prefix)
    // -----------------------------------------------------------------------

    #[test]
    fn autofix_openai_responses_unbounded_tool_calls_clamps_and_inserts() {
        let py_insert = r#"from openai import OpenAI
client = OpenAI()
resp = client.responses.create(
    model="gpt-5.4",
    store=False,
    prompt_cache_key="search-v1",
    tools=[{"type": "web_search_preview"}],
    input="Latest docs",
)
"#;
        let fixed_py = assert_round_trip(
            py_insert,
            Language::Python,
            "src/tools.py",
            RULE_OPENAI_RESPONSES_UNBOUNDED_TOOL_CALLS,
        );
        assert!(fixed_py.contains("max_tool_calls=10,"));

        let py_clamp = r#"from openai import OpenAI
client = OpenAI()
resp = client.responses.create(
    model="gpt-5.4",
    store=False,
    prompt_cache_key="search-v1",
    tools=MY_TOOLS,
    max_tool_calls=60,
    input="Deep dive",
)
"#;
        let fixed_py_clamp = assert_round_trip(
            py_clamp,
            Language::Python,
            "src/tools.py",
            RULE_OPENAI_RESPONSES_UNBOUNDED_TOOL_CALLS,
        );
        assert!(fixed_py_clamp.contains("max_tool_calls=10,"));

        let ts_insert = r#"import OpenAI from "openai";
const client = new OpenAI();
export async function run(prompt: string) {
  return client.responses.create({
    model: "gpt-5.4",
    store: false,
    prompt_cache_key: "run-v1",
    tools: [{ type: "web_search" }],
    input: prompt,
  });
}
"#;
        let fixed_ts = assert_round_trip(
            ts_insert,
            Language::Typescript,
            "src/tools.ts",
            RULE_OPENAI_RESPONSES_UNBOUNDED_TOOL_CALLS,
        );
        assert!(fixed_ts.contains("max_tool_calls: 10,"));

        let js_null = r#"const OpenAI = require("openai");
const client = new OpenAI();
client.responses.create({
  model: "gpt-5.4",
  store: false,
  prompt_cache_key: "run-v1",
  tools: myTools,
  max_tool_calls: undefined,
  input: "hi",
});
"#;
        let fixed_js = assert_round_trip(
            js_null,
            Language::Javascript,
            "src/tools.js",
            RULE_OPENAI_RESPONSES_UNBOUNDED_TOOL_CALLS,
        );
        assert!(fixed_js.contains("max_tool_calls: 10,"));
    }

    #[test]
    fn autofix_openai_web_search_high_context_size_preserves_quotes() {
        let py_single = r#"from openai import OpenAI
client = OpenAI()
resp = client.responses.create(
    model="gpt-5.4",
    store=False,
    prompt_cache_key="search-v1",
    max_tool_calls=5,
    tools=[{'type': 'web_search_preview', 'search_context_size': 'high'}],
    input="Latest benchmarks",
)
"#;
        let fixed_py = assert_round_trip(
            py_single,
            Language::Python,
            "src/web_search.py",
            RULE_OPENAI_WEB_SEARCH_HIGH_CONTEXT_SIZE,
        );
        assert!(fixed_py.contains("'search_context_size': 'medium'"));

        let ts_double = r#"import OpenAI from "openai";
const client = new OpenAI();
export async function search(q: string) {
  return client.chat.completions.create({
    model: "gpt-4o-search-preview",
    max_tokens: 512,
    web_search_options: { search_context_size: "high" },
    messages: [{ role: "user", content: q }],
  });
}
"#;
        let fixed_ts = assert_round_trip(
            ts_double,
            Language::Typescript,
            "src/web_search.ts",
            RULE_OPENAI_WEB_SEARCH_HIGH_CONTEXT_SIZE,
        );
        assert!(fixed_ts.contains(r#"web_search_options: { search_context_size: "medium" }"#));

        let js_single = r#"const WEB_SEARCH = { type: 'web_search', search_context_size: 'high' };
module.exports = { WEB_SEARCH };
"#;
        let fixed_js = assert_round_trip(
            js_single,
            Language::Javascript,
            "src/web_search.js",
            RULE_OPENAI_WEB_SEARCH_HIGH_CONTEXT_SIZE,
        );
        assert!(fixed_js.contains("search_context_size: 'medium'"));
    }

    #[test]
    fn autofix_anthropic_effort_max_or_high_preserves_quotes_across_endpoints() {
        let py_high = r#"import anthropic
client = anthropic.Anthropic()
resp = client.messages.create(
    model="claude-opus-4-7",
    max_tokens=4096,
    system=[{"type": "text", "text": "Audit.", "cache_control": {"type": "ephemeral"}}],
    output_config={"effort": "high"},
    messages=[{"role": "user", "content": "hi"}],
)
"#;
        let fixed_py = assert_round_trip(
            py_high,
            Language::Python,
            "src/effort.py",
            RULE_ANTHROPIC_EFFORT_MAX_OR_HIGH,
        );
        assert!(fixed_py.contains(r#"output_config={"effort": "medium"}"#));

        let py_beta_single = r#"from anthropic import AsyncAnthropic
client = AsyncAnthropic()
async def solve(prompt: str):
    return await client.beta.messages.create(
        model="claude-opus-4-7",
        max_tokens=4096,
        system=[{"type": "text", "text": "Solve.", "cache_control": {"type": "ephemeral"}}],
        output_config={'effort': 'max'},
        messages=[{"role": "user", "content": prompt}],
    )
"#;
        let fixed_py_beta = assert_round_trip(
            py_beta_single,
            Language::Python,
            "src/effort_beta.py",
            RULE_ANTHROPIC_EFFORT_MAX_OR_HIGH,
        );
        assert!(fixed_py_beta.contains("output_config={'effort': 'medium'}"));

        let ts_stream = r#"import Anthropic from "@anthropic-ai/sdk";
const client = new Anthropic();
export function run(prompt: string) {
  return client.messages.stream({
    model: "claude-opus-4-7",
    max_tokens: 4096,
    system: [{ type: "text", text: "Plan.", cache_control: { type: "ephemeral" } }],
    output_config: { effort: 'max' },
    messages: [{ role: "user", content: prompt }],
  });
}
"#;
        let fixed_ts = assert_round_trip(
            ts_stream,
            Language::Typescript,
            "src/effort.ts",
            RULE_ANTHROPIC_EFFORT_MAX_OR_HIGH,
        );
        assert!(fixed_ts.contains("output_config: { effort: 'medium' }"));
    }

    #[test]
    fn autofix_openai_volatile_prompt_cache_key_rewrites_pure_volatile_and_skips_tenant_keys() {
        // Pure volatile Python f-string with leading static prefix.
        let py_prefix = r#"import uuid
from openai import OpenAI
client = OpenAI()
client.responses.create(
    model="gpt-5.4",
    store=False,
    prompt_cache_key=f"agent-{uuid.uuid4()}",
    input="hi",
)
"#;
        let fixed_py = assert_round_trip(
            py_prefix,
            Language::Python,
            "src/triage.py",
            RULE_OPENAI_VOLATILE_PROMPT_CACHE_KEY,
        );
        assert!(fixed_py.contains(r#"prompt_cache_key="agent-v1""#));

        // Pure volatile TS template literal -> plain double-quoted key preserving prefix.
        let ts_prefix = r#"import OpenAI from "openai";
const client = new OpenAI();
await client.responses.create({
  model: "gpt-5.4",
  store: false,
  prompt_cache_key: `triage-${crypto.randomUUID()}`,
  input: "hi",
});
"#;
        let fixed_ts = assert_round_trip(
            ts_prefix,
            Language::Typescript,
            "src/triage.ts",
            RULE_OPENAI_VOLATILE_PROMPT_CACHE_KEY,
        );
        assert!(fixed_ts.contains(r#"prompt_cache_key: "triage-v1""#));

        // JS `+` concatenation with leading static prefix.
        let js_concat = r#"const { nanoid } = require("nanoid");
const OpenAI = require("openai");
const client = new OpenAI();
client.chat.completions.create({
  model: "gpt-5.4",
  prompt_cache_key: "worker-" + nanoid(),
  messages: [{ role: "user", content: "hi" }],
});
"#;
        let fixed_js = assert_round_trip(
            js_concat,
            Language::Javascript,
            "src/worker.js",
            RULE_OPENAI_VOLATILE_PROMPT_CACHE_KEY,
        );
        assert!(fixed_js.contains(r#"prompt_cache_key: "worker-v1""#));

        // Pure volatile with NO static prefix -> falls back to `derive_prompt_cache_key(path)`.
        let py_no_prefix = r#"import uuid
from openai import OpenAI
client = OpenAI()
client.responses.create(
    model="gpt-5.4",
    store=False,
    prompt_cache_key=f"{uuid.uuid4()}",
    input="hi",
)
"#;
        let fixed_fallback = assert_round_trip(
            py_no_prefix,
            Language::Python,
            "src/billing_router.py",
            RULE_OPENAI_VOLATILE_PROMPT_CACHE_KEY,
        );
        assert!(fixed_fallback.contains(r#"prompt_cache_key="billing-router-v1""#));

        // CRITICAL SAFETY GUARD: tenant / org / user / workspace-scoped keys MUST skip to skipped_manual!
        let tenant_cases = [
            (
                Language::Python,
                "src/tenant.py",
                r#"import uuid
from openai import OpenAI
client = OpenAI()
client.responses.create(
    model="gpt-5.4",
    store=False,
    prompt_cache_key=f"agent-{tenant_id}-{uuid.uuid4()}",
    input="hi",
)
"#,
            ),
            (
                Language::Python,
                "src/org.py",
                r#"from openai import OpenAI
client = OpenAI()
client.chat.completions.create(
    model="gpt-5.4",
    prompt_cache_key="org-" + org_id + "-" + str(request_id),
    messages=[{"role": "user", "content": "hi"}],
)
"#,
            ),
            (
                Language::Typescript,
                "src/ws.ts",
                r#"import OpenAI from "openai";
const client = new OpenAI();
await client.responses.create({
  model: "gpt-5.4",
  store: false,
  prompt_cache_key: `triage-${workspaceId}-${crypto.randomUUID()}`,
  input: "hi",
});
"#,
            ),
            (
                Language::Javascript,
                "src/user.js",
                r#"const OpenAI = require("openai");
const client = new OpenAI();
client.chat.completions.create({
  model: "gpt-5.4",
  prompt_cache_key: `chat-${user_id}-${Date.now()}`,
  messages: [{ role: "user", content: "hi" }],
});
"#,
            ),
        ];

        for (lang, path, src) in tenant_cases {
            let initial = findings_for_rule(src, lang, path, RULE_OPENAI_VOLATILE_PROMPT_CACHE_KEY);
            assert_eq!(
                initial.len(),
                1,
                "expected volatile key rule to fire on tenant-scoped case {path}"
            );
            let outcome = fix_source(src, lang, path, &initial);
            assert!(
                outcome.applied_edits.is_empty(),
                "tenant-scoped volatile key MUST NOT be auto-rewritten on {path}; got edits: {:?}",
                outcome.applied_edits
            );
            assert_eq!(outcome.fixed, src);
            assert!(
                outcome
                    .skipped_manual
                    .iter()
                    .any(|s| s.rule_id == RULE_OPENAI_VOLATILE_PROMPT_CACHE_KEY),
                "expected skipped_manual entry for tenant-scoped key on {path}"
            );
        }
    }

    #[test]
    fn autofix_prompt_dynamic_prefix_moves_to_end_and_defers_to_anthropic_two_block_split() {
        let rules = "Cite the policy section that supports each answer. ".repeat(150);
        let rules = rules.trim_end();

        // Python single-quoted f-string keeps its quotes and a single space.
        let py = format!(
            "from datetime import datetime\nfrom openai import OpenAI\nclient = OpenAI()\ndef ask(q):\n    system_prompt = f'{{datetime.now()}} {rules}'\n    return client.responses.create(model=\"gpt-5.4\", instructions=system_prompt, input=q)\n"
        );
        let fixed_py = assert_round_trip(
            &py,
            Language::Python,
            "src/prompt.py",
            RULE_PROMPT_DYNAMIC_PREFIX_BREAKS_CACHE,
        );
        assert!(
            fixed_py.contains("each answer. {datetime.now()}'\n"),
            "unexpected Python dynamic-prefix fix:\n{fixed_py}"
        );

        // TypeScript template string moves the leading substitution to the end.
        let ts = format!(
            "import OpenAI from \"openai\";\nconst client = new OpenAI();\nexport async function ask(q: string) {{\n  const systemPrompt = `${{Date.now()}} {rules}`;\n  return client.responses.create({{ model: \"gpt-5.4\", instructions: systemPrompt, input: q }});\n}}\n"
        );
        let fixed_ts = assert_round_trip(
            &ts,
            Language::Typescript,
            "src/prompt.ts",
            RULE_PROMPT_DYNAMIC_PREFIX_BREAKS_CACHE,
        );
        assert!(
            fixed_ts.contains("each answer. ${Date.now()}`;"),
            "unexpected TS dynamic-prefix fix:\n{fixed_ts}"
        );

        // Moving the value within the prompt restores nothing on models that
        // match whole messages, or inside a marked Anthropic block.
        let whole_message = py.replace("gpt-5.4", "gpt-5.6-sol");
        let marked_block = r#"import anthropic
from datetime import datetime
client = anthropic.Anthropic()
def ask(q, handbook):
    return client.messages.create(
        model="claude-sonnet-4-6",
        max_tokens=1024,
        system=[{"type": "text", "text": f"{datetime.now()} Follow it. {handbook}", "cache_control": {"type": "ephemeral"}}],
        messages=[{"role": "user", "content": q}],
    )
"#;
        for src in [whole_message.as_str(), marked_block] {
            let findings = findings_for_rule(
                src,
                Language::Python,
                "src/claude.py",
                RULE_PROMPT_DYNAMIC_PREFIX_BREAKS_CACHE,
            );
            assert_eq!(findings.len(), 1);
            let out = fix_source(src, Language::Python, "src/claude.py", &findings);
            assert_eq!(out.fixed, src);
            assert_eq!(out.skipped_manual.len(), 1);
        }

        // Without a marker, `prompt-volatile-in-system-prompt` splits the prompt in two.
        let unmarked = r#"import anthropic
from datetime import datetime

client = anthropic.Anthropic()
resp = client.messages.create(
    model="claude-sonnet-4-6",
    max_tokens=1024,
    system=f"{datetime.now()}\nYou are a principal Rust reviewer.",
    messages=[{"role": "user", "content": "audit"}],
)
"#;
        let fixed = assert_round_trip(
            unmarked,
            Language::Python,
            "src/claude.py",
            RULE_PROMPT_VOLATILE_IN_SYSTEM_PROMPT,
        );
        assert!(fixed.contains(r#""cache_control": {"type": "ephemeral"}"#));
        assert!(findings_for_rule(
            &fixed,
            Language::Python,
            "src/claude.py",
            RULE_PROMPT_DYNAMIC_PREFIX_BREAKS_CACHE
        )
        .is_empty());
    }

    // -----------------------------------------------------------------------
    // Existing should-detect fixtures round-trip verification (all 25 rules)
    // -----------------------------------------------------------------------

    #[test]
    fn existing_should_detect_fixtures_fix_cleanly_without_syntax_errors() {
        let fixtures_root =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../inspect-rules-tier1/tests/rules");

        let rules_and_expected_manual: &[(&str, &[&str])] = &[
            (RULE_OPENAI_CACHE_KEY, &[]),
            (
                RULE_NON_DETERMINISTIC_TOOLS,
                &[
                    "04_py_responses_conditional_comp.py",
                    "08_ts_anthropic_conditional_spread.ts",
                ],
            ),
            (RULE_ANTHROPIC_BREAKPOINT_OVERFLOW, &[]),
            (RULE_OUTPUT_N_GT_ONE, &[]),
            (RULE_ANTHROPIC_TTL_ORDER, &[]),
            (RULE_ANTHROPIC_TOOLS_NOT_CACHED, &[]),
            (RULE_ANTHROPIC_PROMPT_CACHE_MISSING, &[]),
            (RULE_OPENAI_RESPONSES_STORE_DEFAULT, &[]),
            (RULE_MODEL_REASONING_EFFORT_HIGH, &[]),
            (
                RULE_MODEL_DEPRECATED,
                &[
                    "gpt-4o-announced.ts",
                    "text-davinci-002.py",
                    "text-davinci-003.ts",
                ],
            ),
            (
                RULE_LIB_ANTHROPIC_SDK_NO_CACHE_CONTROL,
                &[
                    "02_from_import.py",
                    "04_typescript_class.ts",
                    "05_multiple_calls.py",
                ],
            ),
            (
                RULE_PROMPT_VOLATILE_IN_SYSTEM_PROMPT,
                &[
                    "01_py_system_now_midstring.py",
                    "02_py_system_uuid_end.py",
                    "03_ts_system_isostring_mid.ts",
                    "04_js_system_date_now.js",
                    "05_py_system_literal_iso_timestamp.py",
                    "06_py_system_literal_uuid.py",
                    "07_ts_system_datetime_now_template.ts",
                    "08_py_prompt_template_utcnow.py",
                    "09_py_system_literal_hex_token.py",
                ],
            ),
            (RULE_OPENAI_STREAM_MISSING_INCLUDE_USAGE, &[]),
            (RULE_MODEL_THINKING_BUDGET_EXCESSIVE, &[]),
            (RULE_OPENAI_PROMPT_CACHE_RETENTION_ELIGIBLE, &[]),
            (RULE_OPENAI_REASONING_DEPRECATED_MAX_TOKENS, &[]),
            (RULE_VERCEL_AI_UNBOUNDED_TOOL_STEPS, &[]),
            (RULE_VERCEL_AI_ANTHROPIC_CACHE_MISSING, &[]),
            (RULE_LANGGRAPH_RECURSION_LIMIT_UNBOUNDED, &[]),
            (RULE_GEMINI_CACHED_CONTENT_EXCESSIVE_TTL, &[]),
            (RULE_OPENAI_RESPONSES_UNBOUNDED_TOOL_CALLS, &[]),
            (RULE_OPENAI_WEB_SEARCH_HIGH_CONTEXT_SIZE, &[]),
            (RULE_ANTHROPIC_EFFORT_MAX_OR_HIGH, &[]),
            (RULE_OPENAI_VOLATILE_PROMPT_CACHE_KEY, &[]),
            (
                RULE_PROMPT_DYNAMIC_PREFIX_BREAKS_CACHE,
                &[
                    "04_ts_openai_whole_message_date_now.ts",
                    "05_py_anthropic_marked_block_uuid.py",
                ],
            ),
        ];

        assert_eq!(
            rules_and_expected_manual.len(),
            SUPPORTED_AUTOFIX_RULES.len(),
            "round-trip sweep must cover every shipped autofixer"
        );

        let mut total_fixed = 0usize;
        let mut total_expected_manual = 0usize;

        for &(rule_id, manual_files) in rules_and_expected_manual {
            let dir = fixtures_root.join(rule_id).join("should-detect");
            let mut entries: Vec<PathBuf> = std::fs::read_dir(&dir)
                .unwrap_or_else(|e| panic!("failed to read {}: {e}", dir.display()))
                .filter_map(|e| e.ok().map(|e| e.path()))
                .filter(|p| p.is_file())
                .collect();
            entries.sort();
            assert!(
                !entries.is_empty(),
                "expected fixtures in {}",
                dir.display()
            );

            for entry in entries {
                let file_name = entry.file_name().unwrap().to_str().unwrap();
                let ext = entry.extension().unwrap().to_str().unwrap();
                let lang = Language::from_extension(ext).unwrap();
                let source = std::fs::read_to_string(&entry).unwrap();
                // Use a non-fixture virtual path so rules do not skip it.
                let virtual_path = format!("src/{file_name}");

                if manual_files.contains(&file_name) {
                    let initial = run_all_rules(&source, lang, &virtual_path);
                    assert!(
                        initial.iter().any(|f| f.rule_id == rule_id),
                        "expected {rule_id} to fire on {file_name}"
                    );
                    let outcome = fix_source(&source, lang, &virtual_path, &initial);
                    assert!(
                        !outcome.applied_edits.iter().any(|e| e.rule_id == rule_id),
                        "expected {file_name} to be skipped as manual for {rule_id}"
                    );
                    assert!(
                        outcome.skipped_manual.iter().any(|s| s.rule_id == rule_id),
                        "expected skipped_manual entry for {file_name}"
                    );
                    total_expected_manual += 1;
                } else {
                    assert_round_trip(&source, lang, &virtual_path, rule_id);
                    total_fixed += 1;
                }
            }
        }

        assert!(
            total_fixed >= 136,
            "expected at least 136 fixtures fixed cleanly across all 25 autofixers, got {total_fixed}"
        );
        assert_eq!(total_expected_manual, 19);
    }

    #[test]
    fn fix_paths_with_filter_only_scans_patches_and_rescans_selected_rules() {
        let tmp = tempfile::tempdir().unwrap();
        let py_file = tmp.path().join("app.py");
        let original = r#"from openai import OpenAI

client = OpenAI()

def run(user_msg: str):
    return client.chat.completions.create(
        model="gpt-4-turbo-preview",
        n=3,
        max_completion_tokens=256,
        messages=[{"role": "user", "content": user_msg}],
    )
"#;
        std::fs::write(&py_file, original).unwrap();

        let only_n = RuleFilter::new(vec!["output-n-greater-than-one".into()], vec![]).unwrap();

        // 1. Dry-run with --only output-n-greater-than-one: scans, patches, and rescans ONLY that rule.
        let dry = fix_paths_with_filter(
            std::slice::from_ref(&py_file),
            FixMode::DryRun,
            FixOptions::default(),
            Some(&only_n),
        )
        .unwrap();
        assert_eq!(dry.initial_findings.len(), 1);
        assert_eq!(dry.initial_findings[0].rule_id, "output-n-greater-than-one");
        assert_eq!(dry.file_fixes.len(), 1);
        assert_eq!(dry.file_fixes[0].applied_edits.len(), 1);
        assert_eq!(
            dry.file_fixes[0].applied_edits[0].rule_id,
            "output-n-greater-than-one"
        );
        assert!(
            dry.file_fixes[0].fixed.contains("n=1"),
            "n=3 must be patched in dry-run"
        );
        assert!(
            dry.file_fixes[0].fixed.contains("\"gpt-4-turbo-preview\""),
            "unselected model-deprecated rule must NOT be patched"
        );
        assert!(
            dry.remaining_findings.is_empty(),
            "rescan_in_memory must honor RuleFilter and not leak unselected rules: {:?}",
            dry.remaining_findings
        );
        // Disk untouched in DryRun.
        assert_eq!(std::fs::read_to_string(&py_file).unwrap(), original);

        // 2. Apply with --only output-n-greater-than-one: writes ONLY n=1 and keeps deprecated model untouched.
        let applied = fix_paths_with_filter(
            std::slice::from_ref(&py_file),
            FixMode::Apply,
            FixOptions::default(),
            Some(&only_n),
        )
        .unwrap();
        assert!(applied.remaining_findings.is_empty());
        let after = std::fs::read_to_string(&py_file).unwrap();
        assert!(after.contains("n=1"));
        assert!(after.contains("\"gpt-4-turbo-preview\""));

        // 3. Exclude model-deprecated verifies remaining unselected findings are excluded.
        let exclude_dep = RuleFilter::new(vec![], vec!["model-deprecated".into()]).unwrap();
        let ex_engine = engine_with_filter(&exclude_dep);
        let ex_findings = ex_engine.scan(&py_file);
        assert!(
            !ex_findings.iter().any(|f| f.rule_id == "model-deprecated"),
            "excluded rule must not fire: {ex_findings:?}"
        );
    }
}
