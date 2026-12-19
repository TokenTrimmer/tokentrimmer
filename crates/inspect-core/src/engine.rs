//! Rule engine: walks a directory, feeds each file to every applicable rule,
//! and aggregates the resulting [`Finding`]s.
//!
//! # Parallelism and determinism
//!
//! [`Engine::scan`] processes files **in parallel** using rayon's work-stealing
//! thread pool — each file's rules run concurrently across worker threads. The
//! parse cache (`parse_cached`) is guarded by a `Mutex` and is therefore safe
//! to call from multiple threads simultaneously.
//!
//! Because rayon's scheduling is non-deterministic, findings from different
//! files may arrive in any order. After collecting all findings they are sorted
//! by `(file, line, rule_id)` before returning, so the output is byte-for-byte
//! identical regardless of how threads interleave — a property the
//! `tt-inspect-self.sh` diff relies on.

use std::path::Path;

use rayon::prelude::*;

use crate::{walk, Finding, Language, Rule};

/// The central analysis engine.
///
/// Build an `Engine`, register rules with [`add_rule`][Engine::add_rule] or
/// the builder-style [`with_rule`][Engine::with_rule], then call
/// [`scan`][Engine::scan] to run all registered rules against every eligible
/// source file under a given path.
///
/// # Example
///
/// ```rust,no_run
/// use tt_inspect_core::{Engine, Language, Rule, Finding, Severity};
///
/// struct NoOpRule;
/// impl Rule for NoOpRule {
///     fn id(&self) -> &'static str { "no-op" }
///     fn severity(&self) -> Severity { Severity::Low }
///     fn supported_languages(&self) -> &'static [Language] { &[Language::Python] }
///     fn check(&self, _src: &str, _lang: Language, _path: &str) -> Vec<Finding> { vec![] }
/// }
///
/// let findings = Engine::new()
///     .with_rule(Box::new(NoOpRule))
///     .scan(std::path::Path::new("."));
/// ```
pub struct Engine {
    rules: Vec<Box<dyn Rule>>,
}

impl Engine {
    /// Create an engine with no rules registered.
    pub fn new() -> Self {
        Self { rules: Vec::new() }
    }

    /// Builder-style method: add a rule and return `self`.
    pub fn with_rule(mut self, rule: Box<dyn Rule>) -> Self {
        self.rules.push(rule);
        self
    }

    /// Mutating method: add a rule to an already-constructed engine.
    pub fn add_rule(&mut self, rule: Box<dyn Rule>) {
        self.rules.push(rule);
    }

    /// Scan an in-memory source buffer against every registered rule that
    /// supports `language`, without touching the filesystem.
    ///
    /// Findings are sorted deterministically by `(file, line, rule_id)` and
    /// respect inline `tt-inspect-ignore` comment directives placed either on
    /// the finding's line or on an immediately preceding comment-only line
    /// (optionally scoped to specific rule IDs, e.g.
    /// `# tt-inspect-ignore: model-deprecated`).
    #[must_use]
    pub fn scan_source(
        &self,
        source: &str,
        language: Language,
        path: impl AsRef<Path>,
    ) -> Vec<Finding> {
        let path_str = path.as_ref().to_string_lossy().into_owned();
        let mut findings: Vec<Finding> = Vec::new();

        for rule in &self.rules {
            // Only run rules that advertise support for this file's language.
            if !rule.supported_languages().contains(&language) {
                continue;
            }
            let mut rule_findings = rule.check(source, language, &path_str);
            findings.append(&mut rule_findings);
        }

        if source.contains("tt-inspect-ignore") {
            let lines: Vec<&str> = source.lines().collect();
            findings.retain(|f| !is_suppressed_by_inline_directive(&lines, f.line, &f.rule_id));
        }

        findings.sort_by(|a, b| {
            a.file
                .cmp(&b.file)
                .then_with(|| a.line.cmp(&b.line))
                .then_with(|| a.rule_id.cmp(&b.rule_id))
        });

        findings
    }

    /// Scan all eligible source files under `path`, running every registered
    /// rule against each file whose language is supported by that rule.
    ///
    /// Files are processed **in parallel** across rayon worker threads; the
    /// results are sorted by `(file, line, rule_id)` before returning so the
    /// output is deterministic regardless of thread scheduling.
    ///
    /// Errors at the individual-file level (read errors, binary content) are
    /// silently skipped so that a single problem file never aborts the scan.
    /// Parse errors inside rules are similarly the rule's responsibility to
    /// handle gracefully.
    pub fn scan(&self, path: &Path) -> Vec<Finding> {
        // Collect the file list eagerly so we can parallel-iterate over it.
        // walk() is a lazy iterator backed by walkdir, which is not Send, so
        // we materialise the list on the calling thread first.
        let files: Vec<_> = walk::walk(path).collect();

        let mut all: Vec<Finding> = files
            .into_par_iter()
            .flat_map(|(file_path, lang)| {
                // Skip files we cannot read as UTF-8 — they're likely binary or
                // have an encoding issue. Not a fatal error.
                let source = match std::fs::read_to_string(&file_path) {
                    Ok(s) => s,
                    Err(_) => return Vec::new(),
                };

                self.scan_source(&source, lang, &file_path)
            })
            .collect();

        // Sort for deterministic output: file path first, then line number,
        // then rule_id as a tiebreaker. This ensures identical output
        // regardless of rayon thread scheduling — required by tt-inspect-self.sh.
        all.sort_by(|a, b| {
            a.file
                .cmp(&b.file)
                .then_with(|| a.line.cmp(&b.line))
                .then_with(|| a.rule_id.cmp(&b.rule_id))
        });

        all
    }
}

/// Returns `true` when a finding at 1-based `line` for `rule_id` is suppressed
/// by an inline `tt-inspect-ignore` comment on that line or on an immediately
/// preceding comment-only line.
fn is_suppressed_by_inline_directive(lines: &[&str], line: u32, rule_id: &str) -> bool {
    let Some(idx) = line.checked_sub(1).map(|n| n as usize) else {
        return false;
    };
    if let Some(current) = lines.get(idx) {
        if line_has_matching_ignore_directive(current, rule_id, false) {
            return true;
        }
    }
    if idx > 0 {
        if let Some(prev) = lines.get(idx - 1) {
            if line_has_matching_ignore_directive(prev, rule_id, true) {
                return true;
            }
        }
    }
    false
}

fn line_has_matching_ignore_directive(
    line: &str,
    rule_id: &str,
    require_comment_only: bool,
) -> bool {
    let Some(pos) = line.find("tt-inspect-ignore") else {
        return false;
    };
    let before = &line[..pos];
    let trimmed_before = before.trim();
    if require_comment_only {
        let is_comment_only = trimmed_before.starts_with('#')
            || trimmed_before.starts_with("//")
            || trimmed_before.starts_with("/*")
            || trimmed_before.starts_with("<!--");
        if !is_comment_only {
            return false;
        }
    } else {
        let has_comment_marker = before.contains('#')
            || before.contains("//")
            || before.contains("/*")
            || before.contains("<!--");
        if !has_comment_marker {
            return false;
        }
    }

    let mut after = line[pos + "tt-inspect-ignore".len()..].trim();
    for closer in ["*/", "-->"] {
        if let Some(stripped) = after.strip_suffix(closer) {
            after = stripped.trim();
        }
    }

    if after.is_empty() || after.starts_with("--") || after.starts_with('(') {
        return true;
    }

    if let Some(rest) = after.strip_prefix(':').or_else(|| after.strip_prefix('=')) {
        let rule_part = rest
            .split("--")
            .next()
            .unwrap_or(rest)
            .split('(')
            .next()
            .unwrap_or(rest)
            .trim();
        if rule_part.is_empty() {
            return true;
        }
        return rule_part
            .split(|c: char| c == ',' || c.is_whitespace())
            .filter(|s| !s.is_empty())
            .any(|tok| tok == rule_id);
    }

    if let Some(inner) = after
        .strip_prefix('[')
        .and_then(|rest| rest.split(']').next())
    {
        let trimmed = inner.trim();
        if trimmed.is_empty() {
            return true;
        }
        return trimmed
            .split(|c: char| c == ',' || c.is_whitespace())
            .filter(|s| !s.is_empty())
            .any(|tok| tok == rule_id);
    }

    after
        .split(|c: char| c == ',' || c.is_whitespace())
        .filter(|s| !s.is_empty())
        .any(|tok| tok == rule_id)
}

impl Default for Engine {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Severity;

    struct DummyRule {
        id: &'static str,
        langs: &'static [Language],
        token: &'static str,
    }

    impl Rule for DummyRule {
        fn id(&self) -> &'static str {
            self.id
        }

        fn severity(&self) -> Severity {
            Severity::High
        }

        fn supported_languages(&self) -> &'static [Language] {
            self.langs
        }

        fn check(&self, source: &str, _language: Language, path: &str) -> Vec<Finding> {
            source
                .lines()
                .enumerate()
                .filter(|(_, l)| l.contains(self.token))
                .map(|(idx, _)| Finding {
                    rule_id: self.id.to_string(),
                    severity: Severity::High,
                    file: path.to_string(),
                    line: idx as u32 + 1,
                    message: format!("matched {}", self.token),
                    confidence: 1.0,
                    fix_hint: None,
                })
                .collect()
        }
    }

    #[test]
    fn scan_source_runs_in_memory_filters_language_and_sorts_deterministically() {
        let engine = Engine::new()
            .with_rule(Box::new(DummyRule {
                id: "z-rule",
                langs: &[Language::Python],
                token: "BAD",
            }))
            .with_rule(Box::new(DummyRule {
                id: "a-rule",
                langs: &[Language::Python],
                token: "BAD",
            }))
            .with_rule(Box::new(DummyRule {
                id: "ts-only",
                langs: &[Language::Typescript],
                token: "BAD",
            }));

        let findings = engine.scan_source("ok\nBAD\n", Language::Python, "virtual/in_mem.py");
        assert_eq!(findings.len(), 2);
        assert_eq!(findings[0].rule_id, "a-rule");
        assert_eq!(findings[1].rule_id, "z-rule");
        assert_eq!(findings[0].file, "virtual/in_mem.py");
        assert_eq!(findings[0].line, 2);
    }

    #[test]
    fn scan_source_respects_inline_and_previous_line_ignore_directives() {
        let engine = Engine::new()
            .with_rule(Box::new(DummyRule {
                id: "rule-one",
                langs: &[Language::Python],
                token: "BAD",
            }))
            .with_rule(Box::new(DummyRule {
                id: "rule-two",
                langs: &[Language::Python],
                token: "BAD",
            }));

        let src = "\
BAD  # tt-inspect-ignore
BAD  # tt-inspect-ignore: rule-one
# tt-inspect-ignore: rule-two
BAD
BAD
";
        let findings = engine.scan_source(src, Language::Python, "virtual/app.py");
        let pairs: Vec<(u32, &str)> = findings
            .iter()
            .map(|f| (f.line, f.rule_id.as_str()))
            .collect();
        // Line 1: both suppressed; Line 2: only rule-two remains;
        // Line 4: only rule-one remains; Line 5: both remain.
        assert_eq!(
            pairs,
            vec![
                (2, "rule-two"),
                (4, "rule-one"),
                (5, "rule-one"),
                (5, "rule-two"),
            ]
        );
    }
}
