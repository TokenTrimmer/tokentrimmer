//! Incremental git-diff scoping for `tt-inspect` and `tt inspect`
//! (`--changed-only <REF>`, `--changed-files-only <REF>`, `--staged`).
//!
//! Invokes `git diff -U0 --diff-filter=ACMR` (against `<REF>...HEAD` with
//! fallback to `<REF>`, or `--cached` for `--staged`), parses `+++ b/<path>`
//! and `@@ -a,b +c,d @@` hunk headers into inclusive 1-based line ranges,
//! narrows the file scan to touched files, and filters findings (and autofixes)
//! to the changed lines or files.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command as ProcCommand;

use anyhow::Context;
use tt_inspect_core::{Finding, Language};
use tt_inspect_rules_tier1::catalog::RuleFilter;

use crate::config::PathIgnore;
use crate::fix::{
    default_engine, engine_with_filter, fix_paths_with_filter_and_ignore, fix_source_with_filter,
    FileFixResult, FixMode, FixOptions, FixReport, SkippedFinding, TextEdit,
};

/// How git diff scoping is requested on the CLI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiffTarget {
    /// Filter findings to lines added/modified relative to `base_ref`.
    ChangedLines { base_ref: String },
    /// Keep all findings on files added/copied/modified/renamed relative to `base_ref`.
    ChangedFilesOnly { base_ref: String },
    /// Filter findings to lines added/modified in the git staging area (`--cached`).
    Staged,
}

/// How findings are filtered against a collected [`GitDiffScope`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffFilterMode {
    /// Only findings whose 1-based line falls inside a changed hunk range.
    ChangedLines,
    /// All findings belonging to any touched file in the diff.
    ChangedFilesOnly,
}

/// Resolved git diff scope anchored to the canonical repository root.
#[derive(Debug, Clone)]
pub struct GitDiffScope {
    /// Canonical repository root from `git rev-parse --show-toplevel`.
    pub repo_root: PathBuf,
    /// Filtering granularity (`ChangedLines` vs `ChangedFilesOnly`).
    pub mode: DiffFilterMode,
    /// Repo-relative file path -> sorted inclusive 1-based `(start, end)` line ranges.
    pub changed_lines: BTreeMap<PathBuf, Vec<(u32, u32)>>,
    /// All repo-relative files added, copied, modified, or renamed in the diff.
    pub touched_files: BTreeSet<PathBuf>,
}

impl GitDiffScope {
    /// Run `git diff` for `target` in the repository containing `requested_paths`
    /// (or the current working directory) and build a [`GitDiffScope`].
    pub fn collect(requested_paths: &[PathBuf], target: &DiffTarget) -> anyhow::Result<Self> {
        let git_hint = find_git_dir_hint(requested_paths);
        let repo_root = resolve_repo_root(&git_hint)?;
        let diff_text = run_git_diff(&repo_root, target)?;

        let changed_lines = parse_unified_diff_ranges(&diff_text);
        let touched_files = parse_touched_files(&diff_text);
        let mode = match target {
            DiffTarget::ChangedLines { .. } | DiffTarget::Staged => DiffFilterMode::ChangedLines,
            DiffTarget::ChangedFilesOnly { .. } => DiffFilterMode::ChangedFilesOnly,
        };

        Ok(Self {
            repo_root,
            mode,
            changed_lines,
            touched_files,
        })
    }

    /// Build a [`GitDiffScope`] directly from pre-parsed diff text and a known
    /// `repo_root` (useful for unit tests without spawning `git`).
    #[must_use]
    pub fn from_diff_text(repo_root: PathBuf, diff_text: &str, mode: DiffFilterMode) -> Self {
        let canonical_root = std::fs::canonicalize(&repo_root).unwrap_or(repo_root);
        Self {
            repo_root: canonical_root,
            mode,
            changed_lines: parse_unified_diff_ranges(diff_text),
            touched_files: parse_touched_files(diff_text),
        }
    }

    /// Narrow `requested_paths` to only the existing touched files that fall
    /// under at least one of the user's requested paths.
    #[must_use]
    pub fn scoped_scan_paths(&self, requested_paths: &[PathBuf]) -> Vec<PathBuf> {
        let cwd = std::env::current_dir()
            .ok()
            .and_then(|d| std::fs::canonicalize(d).ok());

        let canonical_requests: Vec<PathBuf> = requested_paths
            .iter()
            .filter_map(|p| canonicalize_from_cwd(p))
            .collect();

        let candidates: Vec<&PathBuf> = match self.mode {
            DiffFilterMode::ChangedLines => self.changed_lines.keys().collect(),
            DiffFilterMode::ChangedFilesOnly => self.touched_files.iter().collect(),
        };

        let mut scoped = Vec::new();
        for rel in candidates {
            let full = self.repo_root.join(rel);
            if !full.is_file() {
                continue;
            }
            let canon_file = std::fs::canonicalize(&full).unwrap_or(full);
            let within_requested = canonical_requests.is_empty()
                || canonical_requests
                    .iter()
                    .any(|req| canon_file == *req || canon_file.starts_with(req));
            if !within_requested {
                continue;
            }

            // Prefer clean cwd-relative paths when inside cwd (matches standard `tt-inspect .`).
            let display_path = cwd
                .as_ref()
                .and_then(|c| canon_file.strip_prefix(c).ok().map(Path::to_path_buf))
                .unwrap_or(canon_file);
            scoped.push(display_path);
        }

        scoped.sort();
        scoped.dedup();
        scoped
    }

    /// Resolve a finding's file path to a normalized repo-relative [`PathBuf`].
    #[must_use]
    pub fn to_repo_relative(&self, file: &Path) -> Option<PathBuf> {
        if let Some(canon) = canonicalize_from_cwd(file) {
            if let Ok(rel) = canon.strip_prefix(&self.repo_root) {
                return Some(normalize_rel_path(rel));
            }
        }

        // Fallback for virtual or already-relative paths.
        let normalized = normalize_rel_path(file);
        if self.touched_files.contains(&normalized) || self.changed_lines.contains_key(&normalized)
        {
            return Some(normalized);
        }

        None
    }

    /// Returns `true` if `finding` falls inside this diff scope.
    #[must_use]
    pub fn matches_finding(&self, finding: &Finding) -> bool {
        let Some(rel) = self.to_repo_relative(Path::new(&finding.file)) else {
            return false;
        };

        match self.mode {
            DiffFilterMode::ChangedFilesOnly => self.touched_files.contains(&rel),
            DiffFilterMode::ChangedLines => self
                .changed_lines
                .get(&rel)
                .is_some_and(|ranges| line_in_ranges(finding.line, ranges)),
        }
    }

    /// Filter `findings` to only those matching this diff scope.
    #[must_use]
    pub fn filter_findings(&self, findings: Vec<Finding>) -> Vec<Finding> {
        findings
            .into_iter()
            .filter(|f| self.matches_finding(f))
            .collect()
    }
}

/// Parse unified diff (`git diff -U0`) text into a map of repo-relative file
/// paths to inclusive 1-based `(start_line, end_line)` changed line ranges.
///
/// Zero-count deletion hunks (e.g. `@@ -10,3 +9,0 @@`) are skipped cleanly so
/// deleted-only hunks never falsely match surrounding lines.
#[must_use]
pub fn parse_unified_diff_ranges(diff: &str) -> BTreeMap<PathBuf, Vec<(u32, u32)>> {
    let mut result: BTreeMap<PathBuf, Vec<(u32, u32)>> = BTreeMap::new();
    let mut current_file: Option<PathBuf> = None;

    for raw_line in diff.lines() {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);

        if line.starts_with("diff --git ") {
            current_file = None;
            continue;
        }

        if let Some(target) = line.strip_prefix("+++ ") {
            current_file = parse_plus_path(target);
            continue;
        }

        if line.starts_with("@@ ") {
            if let (Some(file), Some(range)) = (current_file.as_ref(), parse_hunk_added_range(line))
            {
                result.entry(file.clone()).or_default().push(range);
            }
        }
    }

    for ranges in result.values_mut() {
        ranges.sort_unstable();
        ranges.dedup();
    }

    result
}

/// Parse all added, copied, modified, or renamed destination paths from unified
/// diff text (`+++ b/<path>` and `rename to <path>`).
#[must_use]
pub fn parse_touched_files(diff: &str) -> BTreeSet<PathBuf> {
    let mut files = BTreeSet::new();

    for raw_line in diff.lines() {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if let Some(target) = line.strip_prefix("+++ ") {
            if let Some(path) = parse_plus_path(target) {
                files.insert(path);
            }
        } else if let Some(renamed) = line.strip_prefix("rename to ") {
            let unquoted = unquote_git_path(renamed.trim());
            if !unquoted.is_empty() {
                files.insert(normalize_rel_path(Path::new(&unquoted)));
            }
        }
    }

    files
}

/// Parse a unified diff hunk header (`@@ -a,b +c,d @@ ...`) and return the
/// inclusive 1-based `(start, end)` range of added/modified lines in the new
/// file, or `None` for zero-count deletion hunks (`+c,0`).
#[must_use]
pub fn parse_hunk_added_range(header: &str) -> Option<(u32, u32)> {
    let rest = header.strip_prefix("@@ ")?;
    let end_idx = rest.find(" @@")?;
    let meta = &rest[..end_idx];

    let plus_token = meta
        .split_whitespace()
        .find(|tok| tok.starts_with('+'))?
        .strip_prefix('+')?;

    let (start, count) = if let Some((s, c)) = plus_token.split_once(',') {
        (s.parse::<u32>().ok()?, c.parse::<u32>().ok()?)
    } else {
        (plus_token.parse::<u32>().ok()?, 1)
    };

    if count == 0 || start == 0 {
        return None;
    }

    Some((start, start.saturating_add(count - 1)))
}

fn parse_plus_path(raw: &str) -> Option<PathBuf> {
    let trimmed = raw.trim();
    if trimmed == "/dev/null" {
        return None;
    }
    let unquoted = unquote_git_path(trimmed);
    let stripped = unquoted.strip_prefix("b/").unwrap_or(&unquoted);
    if stripped.is_empty() {
        return None;
    }
    Some(normalize_rel_path(Path::new(stripped)))
}

fn unquote_git_path(raw: &str) -> String {
    if raw.len() >= 2 && raw.starts_with('"') && raw.ends_with('"') {
        let inner = &raw[1..raw.len() - 1];
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(ch) = chars.next() {
            if ch == '\\' {
                if let Some(next) = chars.next() {
                    match next {
                        '\\' => out.push('\\'),
                        '"' => out.push('"'),
                        't' => out.push('\t'),
                        'n' => out.push('\n'),
                        other => {
                            out.push('\\');
                            out.push(other);
                        }
                    }
                }
            } else {
                out.push(ch);
            }
        }
        out
    } else {
        raw.to_string()
    }
}

fn normalize_rel_path(path: &Path) -> PathBuf {
    let s = path.to_string_lossy().replace('\\', "/");
    let stripped = s.trim_start_matches("./");
    PathBuf::from(stripped)
}

fn canonicalize_from_cwd(path: &Path) -> Option<PathBuf> {
    if path.is_absolute() {
        std::fs::canonicalize(path).ok()
    } else {
        let cwd = std::env::current_dir().ok()?;
        std::fs::canonicalize(cwd.join(path)).ok()
    }
}

fn find_git_dir_hint(paths: &[PathBuf]) -> PathBuf {
    for p in paths {
        if p.is_dir() {
            return p.clone();
        }
        if p.is_file() {
            if let Some(parent) = p.parent() {
                if !parent.as_os_str().is_empty() {
                    return parent.to_path_buf();
                }
            }
        }
    }
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

fn resolve_repo_root(hint: &Path) -> anyhow::Result<PathBuf> {
    let out = ProcCommand::new("git")
        .arg("-C")
        .arg(hint)
        .args(["rev-parse", "--show-toplevel"])
        .output()
        .context("failed to run `git rev-parse --show-toplevel` — is git installed?")?;
    if !out.status.success() {
        anyhow::bail!(
            "`git rev-parse --show-toplevel` failed in {}: {}",
            hint.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    let raw = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let root = PathBuf::from(&raw);
    Ok(std::fs::canonicalize(&root).unwrap_or(root))
}

fn rev_parse_commit(repo_root: &Path, rev: &str) -> Option<String> {
    let out = ProcCommand::new("git")
        .arg("-C")
        .arg(repo_root)
        .args([
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("{rev}^{{commit}}"),
        ])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let sha = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!sha.is_empty()).then_some(sha)
}

fn exec_git_diff(repo_root: &Path, extra_args: &[&str]) -> anyhow::Result<std::process::Output> {
    let mut cmd = ProcCommand::new("git");
    cmd.arg("-C")
        .arg(repo_root)
        .args([
            "-c",
            "core.quotepath=false",
            "diff",
            "-U0",
            "--diff-filter=ACMR",
            "--no-color",
            "--no-ext-diff",
            "--src-prefix=a/",
            "--dst-prefix=b/",
        ])
        .args(extra_args);
    cmd.output()
        .context("failed to run `git diff` — is git installed and is this a git repository?")
}

fn run_git_diff(repo_root: &Path, target: &DiffTarget) -> anyhow::Result<String> {
    match target {
        DiffTarget::Staged => {
            let out = exec_git_diff(repo_root, &["--cached"])?;
            if !out.status.success() {
                anyhow::bail!(
                    "`git diff --cached` failed: {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                );
            }
            Ok(String::from_utf8_lossy(&out.stdout).into_owned())
        }
        DiffTarget::ChangedLines { base_ref } | DiffTarget::ChangedFilesOnly { base_ref } => {
            // If `base_ref` points to HEAD itself (e.g. `--changed-only HEAD` or
            // `--changed-only main` while checked out on `main` with uncommitted
            // edits), `<REF>...HEAD` would always be empty — diff the working
            // tree directly against `base_ref` instead.
            let head_sha = rev_parse_commit(repo_root, "HEAD");
            let base_sha = rev_parse_commit(repo_root, base_ref);
            let base_is_head = base_ref == "HEAD" || (head_sha.is_some() && head_sha == base_sha);

            if !base_is_head {
                let three_dot = format!("{base_ref}...HEAD");
                let out = exec_git_diff(repo_root, &[&three_dot])?;
                if out.status.success() {
                    return Ok(String::from_utf8_lossy(&out.stdout).into_owned());
                }
            }

            // Fallback (or direct HEAD diff): `git diff -U0 --diff-filter=ACMR <REF>`.
            let fallback = exec_git_diff(repo_root, &[base_ref])?;
            if !fallback.status.success() {
                anyhow::bail!(
                    "`git diff {base_ref}` failed: {}",
                    String::from_utf8_lossy(&fallback.stderr).trim()
                );
            }
            Ok(String::from_utf8_lossy(&fallback.stdout).into_owned())
        }
    }
}

fn line_in_ranges(line: u32, ranges: &[(u32, u32)]) -> bool {
    ranges
        .iter()
        .any(|&(start, end)| line >= start && line <= end)
}

fn scan_paths_dedup(paths: &[PathBuf], filter: Option<&RuleFilter>) -> Vec<Finding> {
    let engine = filter
        .filter(|f| !f.is_empty())
        .map(engine_with_filter)
        .unwrap_or_else(default_engine);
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

/// Scan `paths`, optionally restricting to touched files and filtering findings
/// according to `scope`.
#[must_use]
pub fn scan_paths_scoped(paths: &[PathBuf], scope: Option<&GitDiffScope>) -> Vec<Finding> {
    scan_paths_scoped_with_filter(paths, scope, None)
}

/// Like [`scan_paths_scoped`], restricting execution to rules matching `filter`.
#[must_use]
pub fn scan_paths_scoped_with_filter(
    paths: &[PathBuf],
    scope: Option<&GitDiffScope>,
    filter: Option<&RuleFilter>,
) -> Vec<Finding> {
    scan_paths_scoped_with_filter_and_ignore(paths, scope, filter, None)
}

/// Like [`scan_paths_scoped_with_filter`], also excluding files matching
/// `ignore` (from `.tokentrimmer/inspect.toml` `ignore_paths`).
#[must_use]
pub fn scan_paths_scoped_with_filter_and_ignore(
    paths: &[PathBuf],
    scope: Option<&GitDiffScope>,
    filter: Option<&RuleFilter>,
    ignore: Option<&PathIgnore>,
) -> Vec<Finding> {
    let raw = match scope {
        None => scan_paths_dedup(paths, filter),
        Some(diff_scope) => {
            let scoped_paths = diff_scope.scoped_scan_paths(paths);
            if scoped_paths.is_empty() {
                return Vec::new();
            }
            let scanned = scan_paths_dedup(&scoped_paths, filter);
            diff_scope.filter_findings(scanned)
        }
    };
    match ignore {
        Some(ign) => ign.filter_findings(raw),
        None => raw,
    }
}

/// Compute (and optionally apply) deterministic AST-verified autofixes across
/// `paths`, composing cleanly with incremental [`GitDiffScope`] filtering.
///
/// - When `scope` is `None`, delegates to [`crate::fix::fix_paths_with_options`].
/// - For `--changed-files-only`, restricts scanning and fixing to touched files.
/// - For `--changed-only` / `--staged`, only findings on changed line ranges
///   are autofixed; untouched legacy lines in the same file remain unmodified.
pub fn fix_paths_scoped(
    paths: &[PathBuf],
    scope: Option<&GitDiffScope>,
    mode: FixMode,
    opts: FixOptions,
) -> anyhow::Result<FixReport> {
    fix_paths_scoped_with_filter_and_ignore(paths, scope, mode, opts, None, None)
}

/// Like [`fix_paths_scoped`], restricting scanning, autofixing, and post-fix
/// rescanning to rules matching `filter`.
pub fn fix_paths_scoped_with_filter(
    paths: &[PathBuf],
    scope: Option<&GitDiffScope>,
    mode: FixMode,
    opts: FixOptions,
    filter: Option<&RuleFilter>,
) -> anyhow::Result<FixReport> {
    fix_paths_scoped_with_filter_and_ignore(paths, scope, mode, opts, filter, None)
}

/// Like [`fix_paths_scoped_with_filter`], also excluding any file matching
/// `ignore` from scanning, autofixing, and post-fix rescanning.
pub fn fix_paths_scoped_with_filter_and_ignore(
    paths: &[PathBuf],
    scope: Option<&GitDiffScope>,
    mode: FixMode,
    opts: FixOptions,
    filter: Option<&RuleFilter>,
    ignore: Option<&PathIgnore>,
) -> anyhow::Result<FixReport> {
    let Some(diff_scope) = scope else {
        return fix_paths_with_filter_and_ignore(paths, mode, opts, filter, ignore);
    };

    let scoped_paths = diff_scope.scoped_scan_paths(paths);
    if scoped_paths.is_empty() {
        return Ok(FixReport {
            mode,
            initial_findings: Vec::new(),
            file_fixes: Vec::new(),
            skipped_manual: Vec::new(),
            remaining_findings: Vec::new(),
        });
    }

    if diff_scope.mode == DiffFilterMode::ChangedFilesOnly {
        return fix_paths_with_filter_and_ignore(&scoped_paths, mode, opts, filter, ignore);
    }

    // Line-scoped autofix: only patch findings that fall inside changed hunks.
    let raw_initial = diff_scope.filter_findings(scan_paths_dedup(&scoped_paths, filter));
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

    struct ModifiedFile {
        language: Language,
        fixed_source: String,
        adjusted_ranges: Vec<(u32, u32)>,
    }

    let mut file_fixes = Vec::new();
    let mut skipped_manual = Vec::new();
    let mut modified_files: HashMap<String, ModifiedFile> = HashMap::new();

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

            let base_ranges = diff_scope
                .to_repo_relative(&file_path)
                .and_then(|rel| diff_scope.changed_lines.get(&rel))
                .cloned()
                .unwrap_or_default();
            let adjusted = adjust_ranges_for_edits(&original, &base_ranges, &outcome.applied_edits);

            modified_files.insert(
                file_str.clone(),
                ModifiedFile {
                    language,
                    fixed_source: outcome.fixed.clone(),
                    adjusted_ranges: adjusted,
                },
            );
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

    // Re-evaluate remaining findings in the scoped line ranges with the same rule filter.
    let engine = filter
        .filter(|f| !f.is_empty())
        .map(engine_with_filter)
        .unwrap_or_else(default_engine);
    let mut remaining_findings: Vec<Finding> = initial_findings
        .iter()
        .filter(|f| !modified_files.contains_key(&f.file))
        .cloned()
        .collect();

    for (file_str, modified) in &modified_files {
        let rescanned = engine.scan_source(&modified.fixed_source, modified.language, file_str);
        remaining_findings.extend(
            rescanned
                .into_iter()
                .filter(|f| line_in_ranges(f.line, &modified.adjusted_ranges)),
        );
    }

    remaining_findings.sort_by(|a, b| {
        a.file
            .cmp(&b.file)
            .then_with(|| a.line.cmp(&b.line))
            .then_with(|| a.rule_id.cmp(&b.rule_id))
    });

    Ok(FixReport {
        mode,
        initial_findings,
        file_fixes,
        skipped_manual,
        remaining_findings,
    })
}

fn byte_offset_to_1based_line(source: &str, byte_offset: usize) -> u32 {
    let clamped = byte_offset.min(source.len());
    source[..clamped].bytes().filter(|&b| b == b'\n').count() as u32 + 1
}

/// Shift/expand original 1-based hunk line ranges to account for line additions
/// or removals introduced by `applied_edits`.
fn adjust_ranges_for_edits(
    original: &str,
    ranges: &[(u32, u32)],
    edits: &[TextEdit],
) -> Vec<(u32, u32)> {
    let edit_deltas: Vec<(u32, u32, i64)> = edits
        .iter()
        .map(|edit| {
            let start_line = byte_offset_to_1based_line(original, edit.start);
            let end_line = byte_offset_to_1based_line(original, edit.end);
            let orig_newlines = original
                [edit.start.min(original.len())..edit.end.min(original.len())]
                .bytes()
                .filter(|&b| b == b'\n')
                .count() as i64;
            let new_newlines = edit.replacement.bytes().filter(|&b| b == b'\n').count() as i64;
            (start_line, end_line, new_newlines - orig_newlines)
        })
        .collect();

    ranges
        .iter()
        .map(|&(h_start, h_end)| {
            let start_shift: i64 = edit_deltas
                .iter()
                .filter(|&&(_, e_end, _)| e_end < h_start)
                .map(|&(_, _, d)| d)
                .sum();
            let end_shift: i64 = edit_deltas
                .iter()
                .filter(|&&(e_start, _, _)| e_start <= h_end)
                .map(|&(_, _, d)| d)
                .sum();
            let new_start = (i64::from(h_start) + start_shift).max(1) as u32;
            let new_end = (i64::from(h_end) + end_shift).max(i64::from(new_start)) as u32;
            (new_start, new_end)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_hunk_added_range_handles_multi_single_and_deletion_hunks() {
        assert_eq!(
            parse_hunk_added_range("@@ -10,2 +11,3 @@ def f():"),
            Some((11, 13))
        );
        assert_eq!(parse_hunk_added_range("@@ -10,0 +11 @@"), Some((11, 11)));
        assert_eq!(parse_hunk_added_range("@@ -0,0 +1,20 @@"), Some((1, 20)));
        assert_eq!(parse_hunk_added_range("@@ -10,3 +9,0 @@"), None);
        assert_eq!(parse_hunk_added_range("@@ -1,5 +0,0 @@"), None);
    }

    #[test]
    fn parse_unified_diff_ranges_parses_multiple_files_and_skips_deletions() {
        let diff = "\
diff --git a/src/a.py b/src/a.py
index 1111111..2222222 100644
--- a/src/a.py
+++ b/src/a.py
@@ -3,0 +4 @@
+model = 'gpt-4-0613'
@@ -10,2 +11,3 @@
+line11
+line12
+line13
diff --git a/src/deleted_only.py b/src/deleted_only.py
index 3333333..4444444 100644
--- a/src/deleted_only.py
+++ b/src/deleted_only.py
@@ -5,3 +4,0 @@
-old1
-old2
-old3
diff --git a/src/removed.py b/dev/null
deleted file mode 100644
--- a/src/removed.py
+++ /dev/null
@@ -1,4 +0,0 @@
-gone
";
        let ranges = parse_unified_diff_ranges(diff);
        assert_eq!(
            ranges.get(&PathBuf::from("src/a.py")),
            Some(&vec![(4, 4), (11, 13)])
        );
        assert!(
            !ranges.contains_key(&PathBuf::from("src/deleted_only.py")),
            "deletion-only hunk must not produce any matching line ranges"
        );
        assert!(!ranges.contains_key(&PathBuf::from("src/removed.py")));

        let touched = parse_touched_files(diff);
        assert!(touched.contains(&PathBuf::from("src/a.py")));
        assert!(touched.contains(&PathBuf::from("src/deleted_only.py")));
        assert!(!touched.contains(&PathBuf::from("src/removed.py")));
    }

    #[test]
    fn scoped_scan_and_fix_honor_rule_filter_including_post_fix_rescan() {
        let tmp = tempfile::tempdir().unwrap();
        let src_dir = tmp.path().join("src");
        std::fs::create_dir_all(&src_dir).unwrap();
        let py_file = src_dir.join("app.py");
        std::fs::write(
            &py_file,
            r#"from openai import OpenAI

client = OpenAI()

def run(user_msg: str):
    return client.chat.completions.create(
        model="gpt-4-turbo-preview",
        n=3,
        max_completion_tokens=256,
        messages=[{"role": "user", "content": user_msg}],
    )
"#,
        )
        .unwrap();

        let diff = "\
diff --git a/src/app.py b/src/app.py
--- a/src/app.py
+++ b/src/app.py
@@ -5,0 +6,6 @@
+    return client.chat.completions.create(
+        model=\"gpt-4-turbo-preview\",
+        n=3,
+        max_completion_tokens=256,
+        messages=[{\"role\": \"user\", \"content\": user_msg}],
+    )
";
        let scope = GitDiffScope::from_diff_text(
            tmp.path().to_path_buf(),
            diff,
            DiffFilterMode::ChangedLines,
        );
        let only_n = RuleFilter::new(vec!["output-n-greater-than-one".into()], vec![]).unwrap();

        // Scoped scan honors filter.
        let scanned =
            scan_paths_scoped_with_filter(&[tmp.path().to_path_buf()], Some(&scope), Some(&only_n));
        assert_eq!(scanned.len(), 1);
        assert_eq!(scanned[0].rule_id, "output-n-greater-than-one");

        // Scoped dry-run fix patches ONLY output-n-greater-than-one and rescans with the same filter.
        let dry = fix_paths_scoped_with_filter(
            &[tmp.path().to_path_buf()],
            Some(&scope),
            FixMode::DryRun,
            FixOptions::default(),
            Some(&only_n),
        )
        .unwrap();
        assert_eq!(dry.initial_findings.len(), 1);
        assert_eq!(dry.file_fixes.len(), 1);
        assert!(dry.file_fixes[0].fixed.contains("n=1"));
        assert!(dry.file_fixes[0].fixed.contains("\"gpt-4-turbo-preview\""));
        assert!(
            dry.remaining_findings.is_empty(),
            "post-fix scoped rescan must honor RuleFilter, got: {:?}",
            dry.remaining_findings
        );

        // Scoped apply writes ONLY output-n-greater-than-one fix.
        let applied = fix_paths_scoped_with_filter(
            &[tmp.path().to_path_buf()],
            Some(&scope),
            FixMode::Apply,
            FixOptions::default(),
            Some(&only_n),
        )
        .unwrap();
        assert!(applied.remaining_findings.is_empty());
        let after = std::fs::read_to_string(&py_file).unwrap();
        assert!(after.contains("n=1"));
        assert!(after.contains("\"gpt-4-turbo-preview\""));
    }
}
