use oi_kit_providers::thinking::ThinkingEffort;
use serde::{Deserialize, Serialize};

use crate::session::extension_data::{ExtensionData, ExtensionState};
use crate::session::Session;

const SELECTION_STATE: &str = "effort_selection.v1";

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

pub(crate) fn store_selection(data: &mut ExtensionData, value: &str) -> anyhow::Result<()> {
    EffortSelection {
        value: value.to_string(),
    }
    .to_extension_data(data)
}

pub(crate) fn clear_selection(data: &mut ExtensionData) {
    data.extension_states.remove(SELECTION_STATE);
}

/// Resolve the effort used for a request.
///
/// A per-session user or agent selection wins over the automatic classifier,
/// which wins over the configured default. `High` is the fallback default.
/// An unrecognised selected value resolves to `None` instead of falling
/// through, because the provider may manage that raw value itself.
pub(crate) fn resolve_effort(
    selected: Option<&str>,
    classifier: Option<ThinkingEffort>,
    default: Option<ThinkingEffort>,
) -> Option<ThinkingEffort> {
    match selected {
        Some(value) => value.parse().ok(),
        None => classifier.or(default).or(Some(ThinkingEffort::High)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selection_beats_classifier_and_default() {
        assert_eq!(
            resolve_effort(
                Some("low"),
                Some(ThinkingEffort::Medium),
                Some(ThinkingEffort::High)
            ),
            Some(ThinkingEffort::Low)
        );
    }

    #[test]
    fn classifier_beats_default() {
        assert_eq!(
            resolve_effort(None, Some(ThinkingEffort::Low), Some(ThinkingEffort::High)),
            Some(ThinkingEffort::Low)
        );
    }

    #[test]
    fn default_used_without_classifier_and_high_fallback() {
        assert_eq!(
            resolve_effort(None, None, Some(ThinkingEffort::Medium)),
            Some(ThinkingEffort::Medium)
        );
        assert_eq!(resolve_effort(None, None, None), Some(ThinkingEffort::High));
    }

    #[test]
    fn unknown_selected_value_does_not_fall_through() {
        assert_eq!(
            resolve_effort(Some("provider-specific"), None, Some(ThinkingEffort::High)),
            None
        );
    }

    #[test]
    fn selection_state_round_trips_and_clears() {
        let mut data = ExtensionData::default();
        store_selection(&mut data, "medium").unwrap();
        assert_eq!(
            EffortSelection::from_extension_data(&data).map(|selection| selection.value),
            Some("medium".to_string())
        );
        clear_selection(&mut data);
        assert!(EffortSelection::from_extension_data(&data).is_none());
    }
}
