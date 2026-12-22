//! Opt-in metadata export. Never serialize Finding itself, paths, hints, or configuration.
use std::collections::BTreeMap;
use std::sync::OnceLock;
use tt_inspect_core::Finding;
use tt_inspect_rules_tier1::catalog::{lookup_rule, rule_catalog, DEFAULT_RULE_IDS};

pub fn identity() -> &'static str {
    static IDENTITY: OnceLock<String> = OnceLock::new();
    IDENTITY.get_or_init(|| {
        format!(
            "{} ({} default rules, {} experimental; embedded catalog {:016x}; CI release default {}; source {}; review format v1, unpriced)",
            env!("CARGO_PKG_VERSION"),
            DEFAULT_RULE_IDS.len(),
            rule_catalog().len() - DEFAULT_RULE_IDS.len(),
            crate::pricing::catalog_id(),
            crate::init::DEFAULT_RELEASE_TAG,
            option_env!("TT_BUILD_REV").unwrap_or("not recorded"),
        )
    })
}

/// Counts reflect the selected paths and post-baseline filters. No clean-repo or savings inference.
pub fn format_review(findings: &[Finding]) -> anyhow::Result<String> {
    let mut counts = BTreeMap::new();
    for finding in findings {
        let rule = lookup_rule(&finding.rule_id)
            .ok_or_else(|| anyhow::anyhow!("cannot export an unregistered rule"))?;
        *counts.entry(rule.id).or_insert(0usize) += 1;
    }
    Ok(serde_json::to_string_pretty(&serde_json::json!({
        "schema": "tt.inspect-review.v1",
        "scanner": env!("CARGO_PKG_VERSION"),
        "scope": "selected-findings",
        "pricing": null,
        "counts": counts,
    }))? + "\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use tt_inspect_core::Severity;

    #[test]
    fn counts_only_registered_rule_ids_without_payload_or_file_data() {
        let mut finding = Finding {
            rule_id: "output-no-max-tokens".into(),
            severity: Severity::High,
            file: "private.py".into(),
            message: "secret prompt".into(),
            line: 129,
            confidence: 0.99,
            fix_hint: Some("private patch".into()),
        };
        let text = format_review(&[finding.clone(), finding.clone()]).unwrap();
        let wire: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(
            wire,
            serde_json::json!({
                "schema":"tt.inspect-review.v1", "scope":"selected-findings",
                "scanner":env!("CARGO_PKG_VERSION"), "pricing":null,
                "counts":{"output-no-max-tokens":2}
            })
        );
        finding.rule_id = "private.py".into();
        assert!(format_review(&[finding]).is_err());
    }
}
