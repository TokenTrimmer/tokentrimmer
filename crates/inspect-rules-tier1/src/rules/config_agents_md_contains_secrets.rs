//! Rule: `config-agents-md-contains-secrets`
//!
//! Scans `AGENTS.md`, `CLAUDE.md`, `.cursorrules`, and `.cursor/rules/*.md`
//! files for common secret patterns. These files are committed to version
//! control and loaded into AI agent contexts — either leakage vector is
//! critical.

use regex::Regex;
use std::sync::OnceLock;
use tt_inspect_core::{Finding, Language, Rule, Severity};

/// Fires when a secret pattern is found inside an agent configuration file.
pub struct ConfigAgentsMdContainsSecretsRule;

impl ConfigAgentsMdContainsSecretsRule {
    /// Create a new instance of this rule.
    pub fn new() -> Self {
        Self
    }
}

impl Default for ConfigAgentsMdContainsSecretsRule {
    fn default() -> Self {
        Self::new()
    }
}

/// Return `true` when `path` is an agent configuration file we should scan.
fn is_agents_config_file(path: &str) -> bool {
    let lower = path.to_lowercase();
    lower.ends_with("agents.md")
        || lower.ends_with("claude.md")
        || lower.ends_with(".cursorrules")
        || lower.contains(".cursor/rules")
}

/// Key formats that vendors publish: (what it is, regex).
static SECRET_PATTERNS: &[(&str, &str)] = &[
    ("an Anthropic API key", r"\bsk-ant-[A-Za-z0-9_-]{32,}"),
    (
        "an OpenAI API key",
        r"\bsk-(?:proj|svcacct|admin)-[A-Za-z0-9_-]{20,}",
    ),
    // Older OpenAI keys have no scope in the prefix: `sk-` and 48 characters.
    ("an OpenAI API key", r"\bsk-[A-Za-z0-9]{32,}"),
    ("a Stripe live key", r"\b[sr]k_live_[A-Za-z0-9]{20,}"),
    ("an AWS access key ID", r"\bAKIA[0-9A-Z]{16}"),
    ("a Google API key", r"\bAIza[0-9A-Za-z_-]{35}"),
    (
        "a GitHub token",
        r"\b(?:gh[pousr]_[A-Za-z0-9]{36,}|github_pat_[A-Za-z0-9_]{60,})",
    ),
    ("a Slack token", r"\bxox[abprs]-[A-Za-z0-9-]{20,}"),
];

/// `true` for documentation stand-ins such as `sk-ant-xxxxxxxx` or AWS's
/// `AKIAIOSFODNN7EXAMPLE`.
fn is_placeholder(key: &str) -> bool {
    let upper = key.to_ascii_uppercase();
    let distinct: std::collections::HashSet<char> = upper.chars().collect();
    distinct.len() < 10
        || ["EXAMPLE", "XXXX", "YOUR", "PLACEHOLDER", "REDACTED"]
            .iter()
            .any(|word| upper.contains(word))
}

/// Compiled regexes, initialised once.
static COMPILED: OnceLock<Vec<(&'static str, Regex)>> = OnceLock::new();

fn compiled_patterns() -> &'static Vec<(&'static str, Regex)> {
    COMPILED.get_or_init(|| {
        SECRET_PATTERNS
            .iter()
            .map(|(label, pattern)| (*label, Regex::new(pattern).expect("invalid secret regex")))
            .collect()
    })
}

impl Rule for ConfigAgentsMdContainsSecretsRule {
    fn id(&self) -> &'static str {
        "config-agents-md-contains-secrets"
    }

    fn severity(&self) -> Severity {
        Severity::Critical
    }

    fn supported_languages(&self) -> &'static [Language] {
        &[Language::Markdown]
    }

    fn check(&self, source: &str, _language: Language, path: &str) -> Vec<Finding> {
        // Only check agent configuration files.
        if !is_agents_config_file(path) {
            return vec![];
        }

        let patterns = compiled_patterns();
        let mut findings = Vec::new();

        for (line_idx, line) in source.lines().enumerate() {
            for (label, re) in patterns {
                if re.find_iter(line).any(|m| !is_placeholder(m.as_str())) {
                    findings.push(Finding {
                        rule_id: self.id().to_string(),
                        severity: self.severity(),
                        file: path.to_string(),
                        line: (line_idx + 1) as u32,
                        message: format!(
                            "This line holds a string in the format of {label}. AI tools send \
                             this file to a model, and anyone who can read the repository can \
                             read the key."
                        ),
                        confidence: 0.95,
                        fix_hint: Some(
                            "Revoke the key with the vendor, then remove it here and refer to an \
                             environment variable by name."
                                .to_string(),
                        ),
                    });
                    // One finding per line is sufficient.
                    break;
                }
            }
        }

        findings
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Varied characters, so it does not look like a placeholder.
    fn body(len: usize) -> String {
        "aB3dE6gH9jK2mN5p".chars().cycle().take(len).collect()
    }

    #[test]
    fn documentation_stand_ins_and_lookalikes_do_not_fire() {
        for line in [
            "AKIAIOSFODNN7EXAMPLE",
            &format!("ANTHROPIC_API_KEY=sk-ant-{}", "x".repeat(40)),
            "sk-proj-your-key-goes-here-1234567890",
            &format!("branch: task-{}", body(40)),
            "api_key = \"SuperSecretDatabasePassword1234567890abc\"",
        ] {
            assert!(scan(line).is_empty(), "fired on {line}");
        }
        assert_eq!(scan("aws: AKIAQ3EGR5XZ7KDW2PLM").len(), 1);
    }

    fn scan(line: &str) -> Vec<Finding> {
        ConfigAgentsMdContainsSecretsRule::new().check(line, Language::Markdown, "CLAUDE.md")
    }

    #[test]
    fn detects_modern_scoped_openai_keys() {
        assert!(
            !scan("OPENAI_API_KEY=sk-proj-abcdefghijklmno0123456789_-XY").is_empty(),
            "sk-proj- scoped key should fire"
        );
        assert!(
            !scan("key: sk-svcacct-abcdefghijklmnopqrst0123").is_empty(),
            "sk-svcacct- scoped key should fire"
        );
    }

    #[test]
    fn detects_legacy_48char_openai_key() {
        // Legacy bare key: sk- + exactly 48 base62 chars.
        let key = format!("token = sk-{}", body(48));
        assert!(!scan(&key).is_empty(), "legacy 48-char key should fire");
    }

    #[test]
    fn does_not_fire_on_short_sk_dash_junk() {
        // The old `sk-`+20-alnum pattern over-matched; a bare sk- + 20 chars
        // that is neither a scoped key nor a 48-char legacy key must not fire
        // as an OpenAI key.
        let findings = scan("ref = sk-abcdefghij1234567890");
        assert!(
            findings.is_empty(),
            "sk-+20-alnum junk should no longer match as an OpenAI key, got {findings:?}"
        );
    }

    #[test]
    fn still_detects_anthropic_keys() {
        let key = format!("ANTHROPIC_API_KEY=sk-ant-{}", body(40));
        let findings = scan(&key);
        assert!(!findings.is_empty(), "anthropic key should still fire");
    }

    #[test]
    fn detects_every_published_token_kind() {
        // Assembled here so that no token-shaped string sits in the source.
        for (prefix, len) in [
            ("rk_live_", 24),
            ("gho_", 36),
            ("ghs_", 36),
            ("github_pat_", 82),
            ("xoxb-", 40),
        ] {
            let line = format!("token: {prefix}{}", body(len));
            assert_eq!(scan(&line).len(), 1, "{prefix} should fire");
        }
    }

    #[test]
    fn ignores_non_config_files() {
        let key = format!("sk-proj-{}", body(30));
        let findings =
            ConfigAgentsMdContainsSecretsRule::new().check(&key, Language::Markdown, "README.md");
        assert!(findings.is_empty(), "non-config file must not be scanned");
    }
}
