//! Models that vendors have shut down or given a shutdown date.
//!
//! Every row comes from the vendor's own lifecycle page, read on
//! [`RETIREMENTS_AS_OF`]:
//! - OpenAI: <https://developers.openai.com/api/docs/deprecations>
//! - Anthropic: <https://platform.claude.com/docs/en/about-claude/model-deprecations>
//! - Google: <https://aistudio.google.com/docs/deprecations> and `/docs/changelog`
//!
//! Aliases (`claude-3-5-sonnet-latest`, `claude-opus-4-0`) are listed with the
//! retired model they pointed to. The three `gemini-1.5-*` rows and every
//! OpenAI row whose listed replacement has since been retired name the closest
//! current model instead.
//!
//! Matching is exact. Google models that now forward to a newer model
//! (`gemini-2.5-pro`, `gemini-2.5-flash`) still answer, so they are left out.

/// The date the vendor pages were last read, as `YYYY-MM-DD`.
pub const RETIREMENTS_AS_OF: &str = "2026-12-22";

/// A model with an announced or past shutdown date.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModelRetirement {
    /// Exact model ID.
    pub model: &'static str,
    /// Vendor name for messages.
    pub vendor: &'static str,
    /// The day requests stop working, as `YYYY-MM-DD`.
    pub shutdown: &'static str,
    /// Current model to move to: the vendor's listed replacement, or the
    /// closest current model when the listed one has itself been retired.
    pub replacement: &'static str,
    /// `false` when moving needs more than a new model name.
    pub name_change_only: bool,
}

impl ModelRetirement {
    /// `true` when the shutdown date had passed when the table was last read.
    #[must_use]
    pub fn is_shut_down(&self) -> bool {
        // ISO dates sort as text.
        self.shutdown <= RETIREMENTS_AS_OF
    }
}

/// Look up `model` by exact ID.
#[must_use]
pub fn model_retirement(model: &str) -> Option<ModelRetirement> {
    for (vendor, shutdown, replacement, name_change_only, models) in GROUPS {
        if let Some(found) = models.iter().find(|m| **m == model) {
            return Some(ModelRetirement {
                model: found,
                vendor,
                shutdown,
                replacement,
                name_change_only: *name_change_only,
            });
        }
    }
    None
}

/// Every retirement in the table.
pub fn model_retirements() -> impl Iterator<Item = ModelRetirement> {
    GROUPS.iter().flat_map(
        |(vendor, shutdown, replacement, name_change_only, models)| {
            models.iter().map(move |model| ModelRetirement {
                model,
                vendor,
                shutdown,
                replacement,
                name_change_only: *name_change_only,
            })
        },
    )
}

type Group = (
    &'static str,
    &'static str,
    &'static str,
    bool,
    &'static [&'static str],
);

#[rustfmt::skip]
const GROUPS: &[Group] = &[
    // OpenAI, announced.
    ("OpenAI", "2027-01-14", "gpt-6-luna", true, &[
        "gpt-4o", "gpt-4o-2024-08-06", "gpt-4o-2024-11-20",
        "gpt-4o-mini", "gpt-4o-mini-2024-07-18",
        "gpt-4.1", "gpt-4.1-2025-04-14", "gpt-4.1-mini", "gpt-4.1-mini-2025-04-14",
    ]),
    ("OpenAI", "2027-04-01", "gpt-6.2-sol", true, &["gpt-5.1", "gpt-5.1-2025-11-13", "gpt-5.3-codex"]),
    ("OpenAI", "2027-04-01", "gpt-6-luna", true, &["gpt-5.4-nano", "gpt-5.4-nano-2026-03-17"]),
    // OpenAI, shut down.
    ("OpenAI", "2026-12-11", "gpt-6.2-sol", true, &["gpt-5", "gpt-5-2025-08-07", "o3", "o3-2025-04-16"]),
    ("OpenAI", "2026-12-11", "gpt-6.2-sol", false, &["gpt-5-pro", "gpt-5-pro-2025-10-06", "o3-pro", "o3-pro-2025-06-10"]),
    ("OpenAI", "2026-12-11", "gpt-6.1-terra", true, &["gpt-5-mini", "gpt-5-mini-2025-08-07"]),
    ("OpenAI", "2026-12-11", "gpt-6-luna", true, &["gpt-5-nano", "gpt-5-nano-2025-08-07"]),
    ("OpenAI", "2026-10-23", "gpt-5.6-terra", true, &["gpt-3.5-turbo", "gpt-3.5-turbo-0125", "o4-mini", "o4-mini-2025-04-16"]),
    ("OpenAI", "2026-10-23", "gpt-5.6-sol", true, &[
        "gpt-4", "gpt-4-0613", "gpt-4-1106-preview", "gpt-4-turbo", "gpt-4-turbo-2024-04-09",
        "gpt-4o-2024-05-13", "o1", "o1-2024-12-17", "o3-mini", "o3-mini-2025-01-31",
    ]),
    ("OpenAI", "2026-10-23", "gpt-5.6-sol", false, &["o1-pro", "o1-pro-2025-03-19"]),
    ("OpenAI", "2026-10-23", "gpt-5.6-luna", true, &["gpt-4.1-nano", "gpt-4.1-nano-2025-04-14"]),
    ("OpenAI", "2026-09-28", "gpt-5.6-terra", true, &["gpt-3.5-turbo-1106"]),
    // Completions-only models: the replacement needs a different endpoint.
    ("OpenAI", "2026-09-28", "gpt-5.6-terra", false, &["gpt-3.5-turbo-instruct", "davinci-002", "babbage-002"]),
    ("OpenAI", "2026-08-10", "gpt-5.6-sol", true, &["gpt-5.2-chat-latest", "gpt-5.3-chat-latest"]),
    ("OpenAI", "2026-07-23", "gpt-5.6-sol", true, &[
        "gpt-5-chat-latest", "gpt-5.1-chat-latest", "gpt-5-codex", "gpt-5.1-codex", "gpt-5.1-codex-max", "gpt-5.2-codex",
    ]),
    ("OpenAI", "2026-07-23", "gpt-5.6-terra", true, &["gpt-5.1-codex-mini"]),
    ("OpenAI", "2026-03-26", "gpt-5.6-sol", true, &["gpt-4-0314", "gpt-4-0125-preview", "gpt-4-turbo-preview"]),
    ("OpenAI", "2026-02-17", "gpt-5.6-sol", true, &["chatgpt-4o-latest"]),
    ("OpenAI", "2025-10-27", "gpt-5.6-terra", true, &["o1-mini"]),
    ("OpenAI", "2025-07-28", "gpt-5.6-sol", true, &["o1-preview"]),
    ("OpenAI", "2025-07-14", "gpt-5.6-sol", true, &["gpt-4.5-preview"]),
    ("OpenAI", "2025-06-06", "gpt-5.6-sol", true, &["gpt-4-32k", "gpt-4-32k-0613", "gpt-4-32k-0314"]),
    ("OpenAI", "2024-12-06", "gpt-5.6-sol", true, &["gpt-4-vision-preview", "gpt-4-1106-vision-preview"]),
    ("OpenAI", "2024-09-13", "gpt-5.6-terra", true, &["gpt-3.5-turbo-0613", "gpt-3.5-turbo-16k-0613", "gpt-3.5-turbo-0301"]),
    ("OpenAI", "2024-01-04", "gpt-5.6-terra", false, &[
        "text-davinci-003", "text-davinci-002", "text-davinci-001", "text-curie-001", "text-babbage-001", "text-ada-001", "code-davinci-002",
    ]),
    // Anthropic, announced.
    ("Anthropic", "2027-01-22", "claude-opus-5-5", true, &["claude-opus-4-5", "claude-opus-4-5-20251101"]),
    // Anthropic, shut down.
    ("Anthropic", "2026-11-30", "claude-sonnet-5-6", true, &["claude-sonnet-4-5", "claude-sonnet-4-5-20250929"]),
    ("Anthropic", "2026-08-05", "claude-opus-4-8", true, &["claude-opus-4-1", "claude-opus-4-1-20250805"]),
    ("Anthropic", "2026-06-15", "claude-opus-4-8", true, &["claude-opus-4-0", "claude-opus-4-20250514"]),
    ("Anthropic", "2026-06-15", "claude-sonnet-5-5", true, &["claude-sonnet-4-0", "claude-sonnet-4-20250514"]),
    ("Anthropic", "2026-04-20", "claude-haiku-4-5", true, &["claude-3-haiku-20240307"]),
    ("Anthropic", "2026-02-19", "claude-haiku-4-5", true, &["claude-3-5-haiku-20241022", "claude-3-5-haiku-latest"]),
    ("Anthropic", "2026-02-19", "claude-sonnet-5-5", true, &["claude-3-7-sonnet-20250219", "claude-3-7-sonnet-latest"]),
    ("Anthropic", "2026-01-05", "claude-opus-4-8", true, &["claude-3-opus-20240229", "claude-3-opus-latest"]),
    ("Anthropic", "2025-10-28", "claude-sonnet-5-5", true, &["claude-3-5-sonnet-20240620", "claude-3-5-sonnet-20241022", "claude-3-5-sonnet-latest"]),
    ("Anthropic", "2025-07-21", "claude-sonnet-5-5", true, &["claude-3-sonnet-20240229"]),
    ("Anthropic", "2025-07-21", "claude-opus-4-8", true, &["claude-2", "claude-2.0", "claude-2.1"]),
    ("Anthropic", "2024-11-06", "claude-haiku-4-5", true, &[
        "claude-1", "claude-1.0", "claude-1.1", "claude-1.2", "claude-1.3", "claude-instant-1", "claude-instant-1.0", "claude-instant-1.1", "claude-instant-1.2",
    ]),
    // Google, shut down.
    ("Google", "2026-06-01", "gemini-3.6-flash", true, &["gemini-2.0-flash", "gemini-2.0-flash-001"]),
    ("Google", "2026-06-01", "gemini-3.1-flash-lite", true, &["gemini-2.0-flash-lite", "gemini-2.0-flash-lite-001"]),
    ("Google", "2025-09-29", "gemini-3.8-flash", true, &["gemini-1.5-pro"]),
    ("Google", "2025-09-29", "gemini-3.6-flash", true, &["gemini-1.5-flash"]),
    ("Google", "2025-09-29", "gemini-3.1-flash-lite", true, &["gemini-1.5-flash-8b"]),
];

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn table_has_no_duplicates_and_well_formed_dates() {
        let mut seen = HashSet::new();
        for r in model_retirements() {
            assert!(seen.insert(r.model), "duplicate row for {}", r.model);
            assert_eq!(r.shutdown.len(), 10, "bad date for {}", r.model);
            assert_eq!(model_retirement(r.model), Some(r));
        }
        assert!(seen.len() > 90, "table looks truncated: {}", seen.len());
    }

    #[test]
    fn replacements_are_not_themselves_retired() {
        for r in model_retirements() {
            assert_eq!(
                model_retirement(r.replacement),
                None,
                "{} is replaced by {}, which is also retired",
                r.model,
                r.replacement
            );
        }
    }

    #[test]
    fn past_and_announced_dates_are_told_apart() {
        assert!(model_retirement("gpt-4").unwrap().is_shut_down());
        assert!(model_retirement("claude-sonnet-4-5")
            .unwrap()
            .is_shut_down());
        assert!(!model_retirement("gpt-4o").unwrap().is_shut_down());
        assert!(!model_retirement("claude-opus-4-5").unwrap().is_shut_down());
        assert_eq!(model_retirement("gpt-5.6-sol"), None);
        assert_eq!(model_retirement("gemini-2.5-pro"), None);
        assert_eq!(model_retirement("openai/gpt-4"), None);
    }
}
