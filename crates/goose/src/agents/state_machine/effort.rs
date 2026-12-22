use crate::session::extension_data::{ExtensionData, ExtensionState};
use crate::session::Session;
use oi_kit_providers::thinking::ThinkingEffort;
use serde::{Deserialize, Serialize};
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct RequestedModel {
    pub value: String,
}
impl ExtensionState for RequestedModel {
    const EXTENSION_NAME: &'static str = "requested_model";
    const VERSION: &'static str = "v1";
}
pub(crate) fn requested_model(session: &Session) -> Option<String> {
    RequestedModel::from_extension_data(&session.extension_data).map(|model| model.value)
}
pub(crate) fn store_requested_model(data: &mut ExtensionData, value: &str) -> anyhow::Result<()> {
    RequestedModel {
        value: value.to_string(),
    }
    .to_extension_data(data)
}
pub(crate) fn effort_selection_updater(
    value: &str,
) -> anyhow::Result<impl FnOnce(&mut ExtensionData)> {
    let value = EffortSelection {
        value: value.to_string(),
    }
    .to_value()?;
    Ok(move |data: &mut ExtensionData| {
        data.set_extension_state(
            EffortSelection::EXTENSION_NAME,
            EffortSelection::VERSION,
            value,
        );
    })
}
pub(crate) fn model_selection_updater(
    selected_effort: Option<&str>,
    preserve_selection: bool,
    requested_model: &str,
) -> anyhow::Result<impl FnOnce(&mut ExtensionData)> {
    let selection_value = selected_effort
        .map(|value| {
            EffortSelection {
                value: value.to_string(),
            }
            .to_value()
        })
        .transpose()?;
    let requested_value = RequestedModel {
        value: requested_model.to_string(),
    }
    .to_value()?;
    let selection_key = format!(
        "{}.{}",
        EffortSelection::EXTENSION_NAME,
        EffortSelection::VERSION
    );
    Ok(move |data: &mut ExtensionData| {
        if !preserve_selection {
            if let Some(value) = selection_value {
                data.set_extension_state(
                    EffortSelection::EXTENSION_NAME,
                    EffortSelection::VERSION,
                    value,
                );
            } else {
                data.extension_states.remove(&selection_key);
            }
        }
        data.set_extension_state(
            RequestedModel::EXTENSION_NAME,
            RequestedModel::VERSION,
            requested_value,
        );
    })
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct EffortSelection {
    pub value: String,
}
impl ExtensionState for EffortSelection {
    const EXTENSION_NAME: &'static str = "effort_selection";
    const VERSION: &'static str = "v1";
}
pub(crate) fn effort_selection(session: &Session) -> Option<String> {
    EffortSelection::from_extension_data(&session.extension_data).map(|selection| selection.value)
}
pub(crate) fn default_effort(
    configured: Option<ThinkingEffort>,
    supports_reasoning_effort: bool,
) -> Option<ThinkingEffort> {
    configured.or_else(|| supports_reasoning_effort.then_some(ThinkingEffort::High))
}
pub(crate) fn resolve_effort(
    selected: Option<&str>,
    classifier: Option<ThinkingEffort>,
    model_effort: Option<&str>,
    default: Option<ThinkingEffort>,
) -> Option<ThinkingEffort> {
    match (selected, classifier, model_effort) {
        (Some(value), _, _) => value.parse().ok(),
        (_, Some(classifier), _) => Some(classifier),
        (_, _, Some(raw)) => raw.parse().ok(),
        _ => default,
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn resolver_precedence_and_unparseable_values() {
        let (high, low) = (Some(ThinkingEffort::High), Some(ThinkingEffort::Low));
        let cases = [
            ((Some("low"), Some(ThinkingEffort::Medium), None), high, low),
            ((None, Some(ThinkingEffort::Low), None), high, low),
            ((None, None, Some("low")), high, low),
            ((None, None, None), high, high),
            ((None, None, None), None, None),
            ((Some("provider-specific"), low, None), high, None),
            ((None, None, Some("default")), None, None),
        ];
        for ((selected, classifier, model_effort), default, expected) in cases {
            assert_eq!(
                resolve_effort(selected, classifier, model_effort, default),
                expected
            );
        }
    }
    #[test]
    fn default_effort_is_high_only_for_reasoning_models() {
        assert_eq!(default_effort(None, false), None);
        assert_eq!(default_effort(None, true), Some(ThinkingEffort::High));
        assert_eq!(
            default_effort(Some(ThinkingEffort::Low), true),
            Some(ThinkingEffort::Low)
        );
    }
    #[test]
    fn requested_model_state_round_trips() {
        let mut data = ExtensionData::default();
        store_requested_model(&mut data, "o3-mini-high").unwrap();
        let value = RequestedModel::from_extension_data(&data).map(|model| model.value);
        assert_eq!(value.as_deref(), Some("o3-mini-high"));
    }
    #[test]
    fn model_updater_preserves_or_clears_selection() {
        let mut data = ExtensionData::default();
        effort_selection_updater("high").unwrap()(&mut data);
        model_selection_updater(None, true, "o3").unwrap()(&mut data);
        let kept = EffortSelection::from_extension_data(&data).map(|s| s.value);
        assert_eq!(kept.as_deref(), Some("high"));
        model_selection_updater(None, false, "o3").unwrap()(&mut data);
        assert!(EffortSelection::from_extension_data(&data).is_none());
    }
}
