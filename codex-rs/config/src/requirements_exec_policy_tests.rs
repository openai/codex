#![cfg(test)]

//! Parsing managed prefix rules and converting them to an executable policy.

use super::*;
use codex_execpolicy_rules::Evaluation;
use codex_execpolicy_rules::RuleMatch;
use pretty_assertions::assert_eq;
use toml::from_str;

fn tokens(cmd: &[&str]) -> Vec<String> {
    cmd.iter().map(std::string::ToString::to_string).collect()
}

fn panic_if_called(_: &[String]) -> Decision {
    panic!("rule should match so heuristic should not be called");
}

#[test]
fn parses_single_prefix_rule_from_raw_toml() -> anyhow::Result<()> {
    let toml_str = r#"
prefix_rules = [
    { pattern = [{ token = "rm" }], decision = "forbidden" },
]
"#;

    let parsed: RequirementsExecPolicyToml = from_str(toml_str)?;

    assert_eq!(
        parsed,
        RequirementsExecPolicyToml {
            prefix_rules: vec![RequirementsExecPolicyPrefixRuleToml {
                canonical_matching: false,
                pattern: vec![RequirementsExecPolicyPatternTokenToml {
                    token: Some("rm".to_string()),
                    any_of: None,
                }],
                decision: Some(RequirementsExecPolicyDecisionToml::Forbidden),
                justification: None,
            }],
        }
    );

    Ok(())
}

#[test]
fn parses_multiple_prefix_rules_from_raw_toml() -> anyhow::Result<()> {
    let toml_str = r#"
prefix_rules = [
    { pattern = [{ token = "rm" }], decision = "forbidden" },
    { pattern = [{ token = "git" }, { any_of = ["push", "commit"] }], decision = "prompt", justification = "review changes before push or commit" },
]
"#;

    let parsed: RequirementsExecPolicyToml = from_str(toml_str)?;

    assert_eq!(
        parsed,
        RequirementsExecPolicyToml {
            prefix_rules: vec![
                RequirementsExecPolicyPrefixRuleToml {
                    canonical_matching: false,
                    pattern: vec![RequirementsExecPolicyPatternTokenToml {
                        token: Some("rm".to_string()),
                        any_of: None,
                    }],
                    decision: Some(RequirementsExecPolicyDecisionToml::Forbidden),
                    justification: None,
                },
                RequirementsExecPolicyPrefixRuleToml {
                    canonical_matching: false,
                    pattern: vec![
                        RequirementsExecPolicyPatternTokenToml {
                            token: Some("git".to_string()),
                            any_of: None,
                        },
                        RequirementsExecPolicyPatternTokenToml {
                            token: None,
                            any_of: Some(vec!["push".to_string(), "commit".to_string()]),
                        },
                    ],
                    decision: Some(RequirementsExecPolicyDecisionToml::Prompt),
                    justification: Some("review changes before push or commit".to_string()),
                },
            ],
        }
    );

    Ok(())
}

#[test]
fn converts_rules_toml_into_internal_policy_representation() -> anyhow::Result<()> {
    let toml_str = r#"
prefix_rules = [
    { pattern = [{ token = "rm" }], decision = "forbidden" },
]
"#;

    let parsed: RequirementsExecPolicyToml = from_str(toml_str)?;
    let policy = parsed.to_policy()?;

    assert_eq!(
        policy.check(&tokens(&["rm", "-rf", "/tmp"]), &panic_if_called),
        Evaluation {
            decision: Decision::Forbidden,
            matched_rules: vec![RuleMatch::PrefixRuleMatch {
                matched_prefix: tokens(&["rm"]),
                decision: Decision::Forbidden,
                resolved_program: None,
                justification: None,
            }],
        }
    );

    Ok(())
}

#[test]
fn head_any_of_expands_into_multiple_program_rules() -> anyhow::Result<()> {
    let toml_str = r#"
prefix_rules = [
    { pattern = [{ any_of = ["git", "hg"] }, { token = "status" }], decision = "prompt" },
]
"#;
    let parsed: RequirementsExecPolicyToml = from_str(toml_str)?;
    let policy = parsed.to_policy()?;

    assert_eq!(
        policy.check(&tokens(&["git", "status"]), &panic_if_called),
        Evaluation {
            decision: Decision::Prompt,
            matched_rules: vec![RuleMatch::PrefixRuleMatch {
                matched_prefix: tokens(&["git", "status"]),
                decision: Decision::Prompt,
                resolved_program: None,
                justification: None,
            }],
        }
    );
    assert_eq!(
        policy.check(&tokens(&["hg", "status"]), &panic_if_called),
        Evaluation {
            decision: Decision::Prompt,
            matched_rules: vec![RuleMatch::PrefixRuleMatch {
                matched_prefix: tokens(&["hg", "status"]),
                decision: Decision::Prompt,
                resolved_program: None,
                justification: None,
            }],
        }
    );

    Ok(())
}

#[test]
fn missing_decision_is_rejected() -> anyhow::Result<()> {
    let toml_str = r#"
prefix_rules = [
    { pattern = [{ token = "rm" }] },
]
"#;

    let parsed: RequirementsExecPolicyToml = from_str(toml_str)?;
    let err = parsed.to_policy().expect_err("missing decision");

    assert!(matches!(
        err,
        RequirementsExecPolicyParseError::MissingDecision { rule_index: 0 }
    ));
    Ok(())
}

#[test]
fn allow_decision_is_rejected() -> anyhow::Result<()> {
    let toml_str = r#"
prefix_rules = [
    { pattern = [{ token = "rm" }], decision = "allow" },
]
"#;

    let parsed: RequirementsExecPolicyToml = from_str(toml_str)?;
    let err = parsed.to_policy().expect_err("allow decision not allowed");

    assert!(matches!(
        err,
        RequirementsExecPolicyParseError::AllowDecisionNotAllowed { rule_index: 0 }
    ));
    Ok(())
}

#[test]
fn empty_prefix_rules_is_rejected() -> anyhow::Result<()> {
    let toml_str = r#"
prefix_rules = []
"#;

    let parsed: RequirementsExecPolicyToml = from_str(toml_str)?;
    let err = parsed.to_policy().expect_err("empty prefix rules");

    assert!(matches!(
        err,
        RequirementsExecPolicyParseError::EmptyPrefixRules
    ));
    Ok(())
}
