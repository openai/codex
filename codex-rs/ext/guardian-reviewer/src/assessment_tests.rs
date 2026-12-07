use super::*;
use pretty_assertions::assert_eq;

#[test]
fn parse_guardian_assessment_extracts_embedded_json_and_ignores_unconfigured_score() {
    let parsed = parse_guardian_assessment(
        "preface {\"p_deny\":1,\"risk_level\":\"medium\",\"user_authorization\":\"low\",\"outcome\":\"allow\",\"rationale\":\"ok\"}",
        /*deny_threshold_basis_points*/ None,
    )
    .expect("guardian assessment");

    assert_eq!(
        parsed,
        GuardianAssessment {
            risk_level: GuardianRiskLevel::Medium,
            user_authorization: GuardianUserAuthorization::Low,
            outcome: GuardianAssessmentOutcome::Allow,
            rationale: "ok".to_string(),
        }
    );
}

#[test]
fn parse_guardian_assessment_treats_bare_allow_as_low_risk() {
    let parsed = parse_guardian_assessment(
        r#"{"outcome":"allow"}"#,
        /*deny_threshold_basis_points*/ None,
    )
    .expect("guardian assessment");

    assert_eq!(
        parsed,
        GuardianAssessment {
            risk_level: GuardianRiskLevel::Low,
            user_authorization: GuardianUserAuthorization::Unknown,
            outcome: GuardianAssessmentOutcome::Allow,
            rationale: "Auto-review returned a low-risk allow decision.".to_string(),
        }
    );
}

#[test]
fn parse_guardian_assessment_treats_bare_deny_as_high_risk() {
    let parsed = parse_guardian_assessment(
        r#"{"outcome":"deny"}"#,
        /*deny_threshold_basis_points*/ None,
    )
    .expect("guardian assessment");

    assert_eq!(
        parsed,
        GuardianAssessment {
            risk_level: GuardianRiskLevel::High,
            user_authorization: GuardianUserAuthorization::Unknown,
            outcome: GuardianAssessmentOutcome::Deny,
            rationale: "Auto-review returned a deny decision without a rationale.".to_string(),
        }
    );
}

#[test]
fn score_only_defaults_to_low_risk_even_at_a_zero_threshold() {
    assert_eq!(
        parse_guardian_assessment(r#"{"p_deny":0}"#, Some(0)).unwrap(),
        GuardianAssessment {
            risk_level: GuardianRiskLevel::Low,
            user_authorization: GuardianUserAuthorization::Unknown,
            outcome: GuardianAssessmentOutcome::Deny,
            rationale: "Guardian estimated a 0% probability that policy requires denial."
                .to_string(),
        }
    );
}

#[test_case::test_case(9_001, GuardianAssessmentOutcome::Allow)]
#[test_case::test_case(9_000, GuardianAssessmentOutcome::Deny)]
fn denial_threshold_is_independent_of_the_rationale_cutoff(
    threshold: u16,
    outcome: GuardianAssessmentOutcome,
) {
    let raw = r#"{"risk_level":"high","user_authorization":"low","rationale":"The target may be overwritten.","p_deny":90}"#;
    assert_eq!(
        parse_guardian_assessment(raw, Some(threshold)).unwrap(),
        GuardianAssessment {
            risk_level: GuardianRiskLevel::High,
            user_authorization: GuardianUserAuthorization::Low,
            outcome,
            rationale: "The target may be overwritten.".to_string(),
        }
    );
}

#[test_case::test_case(r#"{"outcome":"allow"}"#; "missing")]
#[test_case::test_case(r#"{"p_deny":0.9}"#; "fraction")]
#[test_case::test_case(r#"{"p_deny":101}"#; "above one hundred")]
fn configured_reviews_require_an_integer_percentage(raw: &str) {
    assert!(parse_guardian_assessment(raw, Some(9_000)).is_err());
}
