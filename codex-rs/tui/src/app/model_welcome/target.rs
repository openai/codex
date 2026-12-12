//! Trial policy for the first catalog announcement. Unknown versions cannot opt in.

use crate::bottom_pane::BottomPane;
use codex_protocol::openai_models::ModelPreset;
use codex_protocol::openai_models::ReasoningEffort;

pub(in crate::app) const ASTRA: &str = "gpt-6.3-astra";

/// A newer general-purpose model or a catalog upgrade retires the 6.3 launch.
pub(super) fn superseded(models: &[ModelPreset]) -> bool {
    models.iter().any(|m| {
        (m.model == ASTRA && m.upgrade.is_some())
            || ((m.show_in_picker || m.is_default)
                && m.model_specialty.is_none()
                && version(&m.model).is_some_and(|v| v.as_slice() > &[6, 3][..]))
    })
}

// 2027-01-15 00:00 Pacific. The invitation expires independently of model access.
pub(super) const END: i64 = 1_800_000_000;
pub(super) const SMALLER: [&str; 4] = [
    "gpt-6-luna",
    "gpt-6.1-terra",
    "gpt-5.6-terra",
    "gpt-5.6-luna",
];

pub(super) fn older_astra(model: &str) -> bool {
    matches!(model, "gpt-6-astra" | "gpt-6.2-astra")
}

pub(in crate::app) fn eligible(models: &[ModelPreset], source: &str, now: i64) -> bool {
    let sol = matches!(
        source,
        "gpt-5.6-sol" | "gpt-6-sol" | "gpt-6.1-sol" | "gpt-6.2-sol"
    );
    now < END
        && (source == ASTRA || older_astra(source) || sol || SMALLER.contains(&source))
        && !models
            .iter()
            .any(|m| m.model == source && m.model_specialty.is_some())
}

pub(in crate::app) fn announced_model(models: &[ModelPreset]) -> Option<&ModelPreset> {
    let target = models.iter().find(|m| m.availability_nux.is_some())?;
    (target.show_in_picker
        && !target.display_name.is_empty()
        && !target.display_name.chars().any(char::is_control)
        && target.model_specialty.is_none()
        && BottomPane::is_sparkle_model(&target.model)
        && (target.model != ASTRA || !superseded(models)))
    .then_some(target)
}

pub(super) fn light(model: &ModelPreset) -> Option<ReasoningEffort> {
    let levels = &model.supported_reasoning_efforts;
    let at = |name| levels.iter().find(|l| l.effort.as_str() == name);
    at("light").or_else(|| at("low")).map(|l| l.effort.clone())
}

pub(super) fn trial_effort(
    current: &str,
    effort: Option<ReasoningEffort>,
    target: &ModelPreset,
) -> Option<ReasoningEffort> {
    let (source, next) = (version(current)?, version(&target.model)?);
    let levels = &target.supported_reasoning_efforts;
    if source <= next && current.ends_with("-sol") {
        return light(target);
    }
    if source >= next || !BottomPane::is_sparkle_model(current) {
        return None;
    }
    let supported = effort.filter(|value| levels.iter().any(|l| &l.effort == value));
    supported.or_else(|| match &target.default_reasoning_effort {
        ReasoningEffort::Max | ReasoningEffort::Ultra => None,
        default => Some(default.clone()),
    })
}

fn version(model: &str) -> Option<Vec<u32>> {
    let version = model.strip_prefix("gpt-")?.split('-').next()?;
    let parts = version.split('.').map(str::parse);
    let mut parts = parts.collect::<Result<Vec<_>, _>>().ok()?;
    while parts.last() == Some(&0) {
        parts.pop();
    }
    Some(parts)
}
