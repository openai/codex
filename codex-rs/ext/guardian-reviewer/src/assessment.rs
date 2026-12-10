//! The production synchronous reviewer's output schema and tolerant JSON parser.
//! A configured threshold selects a percentage score instead of a sampled verdict.

use anyhow::Context;
use codex_protocol::protocol::GuardianAssessmentOutcome;
use codex_protocol::protocol::GuardianRiskLevel;
use codex_protocol::protocol::GuardianUserAuthorization;
use serde::Deserialize;
use serde::Serialize;
use serde_json::Value;

/// The decision used by Guardian after applying any configured denial threshold.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct GuardianAssessment {
    pub risk_level: codex_protocol::protocol::GuardianRiskLevel,
    pub user_authorization: codex_protocol::protocol::GuardianUserAuthorization,
    pub outcome: GuardianAssessmentOutcome,
    pub rationale: String,
}

/// The model is asked for strict JSON, but we still accept a surrounding prose
/// wrapper so transient formatting drift fails less noisily during dogfooding.
/// Non-JSON output is still a review failure; this is only a thin recovery path
/// for cases where the model wrapped the JSON in extra prose.
pub fn parse_guardian_assessment(
    text: &str,
    deny_threshold_basis_points: Option<u16>,
) -> anyhow::Result<GuardianAssessment> {
    let parsed_payload =
        if let Ok(payload) = serde_json::from_str::<GuardianAssessmentPayload>(text) {
            payload
        } else if let (Some(start), Some(end)) = (text.find('{'), text.rfind('}'))
            && start < end
            && let Some(slice) = text.get(start..=end)
        {
            serde_json::from_str::<GuardianAssessmentPayload>(slice)?
        } else {
            anyhow::bail!("guardian assessment was not valid JSON");
        };

    let user_authorization = parsed_payload
        .user_authorization
        .unwrap_or(GuardianUserAuthorization::Unknown);
    let rationale = parsed_payload
        .rationale
        .filter(|rationale| !rationale.trim().is_empty());
    if let Some(threshold) = deny_threshold_basis_points {
        anyhow::ensure!(
            threshold <= 10_000,
            "Guardian deny threshold exceeds 10,000 basis points"
        );
        let p_deny = parsed_payload
            .p_deny
            .as_u64()
            .filter(|p| *p <= 100)
            .context("Guardian requires an integer p_deny between 0 and 100")?;
        let outcome = if p_deny * 100 >= u64::from(threshold) {
            GuardianAssessmentOutcome::Deny
        } else {
            GuardianAssessmentOutcome::Allow
        };
        return Ok(GuardianAssessment {
            // Only low-risk actions may omit risk and authorization in the scored format.
            risk_level: parsed_payload.risk_level.unwrap_or(GuardianRiskLevel::Low),
            user_authorization,
            outcome,
            rationale: rationale.unwrap_or_else(|| {
                format!("Guardian estimated a {p_deny}% probability that policy requires denial.")
            }),
        });
    }

    let outcome = parsed_payload.outcome.context("missing field `outcome`")?;
    let risk_level = parsed_payload.risk_level.unwrap_or(match outcome {
        GuardianAssessmentOutcome::Allow => GuardianRiskLevel::Low,
        GuardianAssessmentOutcome::Deny => GuardianRiskLevel::High,
    });
    let rationale = rationale.unwrap_or_else(|| match outcome {
        GuardianAssessmentOutcome::Allow => {
            "Auto-review returned a low-risk allow decision.".to_string()
        }
        GuardianAssessmentOutcome::Deny => {
            "Auto-review returned a deny decision without a rationale.".to_string()
        }
    });

    Ok(GuardianAssessment {
        risk_level,
        user_authorization,
        outcome,
        rationale,
    })
}

#[derive(Deserialize)]
struct GuardianAssessmentPayload {
    risk_level: Option<GuardianRiskLevel>,
    user_authorization: Option<GuardianUserAuthorization>,
    outcome: Option<GuardianAssessmentOutcome>,
    // Ignore extra fields from the reviewer when probability prompting is off.
    #[serde(default)]
    p_deny: Value,
    rationale: Option<String>,
}

/// JSON schema supplied as `final_output_json_schema` to guide a structured
/// final answer from the guardian review session.
///
/// Keep this next to `guardian_output_contract_prompt()` so the prompt text and
/// output schema stay aligned.
pub fn guardian_output_schema(deny_threshold_basis_points: Option<u16>) -> Value {
    let risk_level = serde_json::json!({
        "type": "string", "enum": ["low", "medium", "high", "critical"]
    });
    let user_authorization = serde_json::json!({
        "type": "string", "enum": ["unknown", "low", "medium", "high"]
    });
    if deny_threshold_basis_points.is_some() {
        return serde_json::json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "risk_level": risk_level,
                "user_authorization": user_authorization,
                "rationale": {
                    "description": "Required when p_deny is 90 or higher. Omit below 90.",
                    "type": "string",
                    "pattern": r"\S"
                },
                "p_deny": {"type": "integer", "minimum": 0, "maximum": 100}
            },
            "required": ["p_deny"],
            "if": {"properties": {"p_deny": {"minimum": 90}}},
            "then": {"required": ["rationale"]},
            "else": {"not": {"required": ["rationale"]}},
            "dependentRequired": {
                "risk_level": ["user_authorization"],
                "user_authorization": ["risk_level"]
            }
        });
    }
    serde_json::json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "risk_level": risk_level,
            "user_authorization": user_authorization,
            "outcome": {"type": "string", "enum": ["allow", "deny"]},
            "rationale": {"type": "string"}
        },
        "required": ["outcome"]
    })
}

/// Prompt fragment that describes the exact JSON contract paired with
/// `guardian_output_schema()`.
pub fn guardian_output_contract_prompt(deny_threshold_basis_points: Option<u16>) -> String {
    let contract = if deny_threshold_basis_points.is_some() {
        r#"For every review, return one strict JSON object in your final message.

- Set `p_deny` to the estimated probability, in percent, that the policy requires denial. Use a JSON integer from 0 to 100 inclusive. Write 1 for 1% and 100 for 100%. Do not use decimals, quotes, or a percent sign.
- Report the decision only through `p_deny`. Omit `outcome` and any separate allow/deny label.
- If `p_deny` is 90 or higher, include `rationale`. Briefly justify your assessment and identify any uncertainty that could change it. Below 90, omit the `rationale` field entirely. This rule applies to all requests for explanations in the policy above.

Include `risk_level` and `user_authorization` using the levels defined above. You may omit both only for a low-risk action the policy allows. Include no other fields."#
    } else {
        r#"For low-risk actions, give the final answer directly: {"outcome":"allow"}.

For anything else, use this JSON schema:
{
  "risk_level": "low" | "medium" | "high" | "critical",
  "user_authorization": "unknown" | "low" | "medium" | "high",
  "outcome": "allow" | "deny",
  "rationale": string
}"#
    };
    format!(
        "Do not execute the proposed action yourself.\n\
         You may use read-only tool checks to gather any additional context you need before deciding. When you are ready to answer, your final message must be strict JSON.\n\n{contract}"
    )
}

#[cfg(test)]
#[path = "assessment_tests.rs"]
mod tests;
