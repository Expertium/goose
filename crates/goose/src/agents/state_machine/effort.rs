use oi_kit_providers::thinking::ThinkingEffort;
use serde::{Deserialize, Serialize};

use crate::session::extension_data::{ExtensionData, ExtensionState};
use crate::session::{Session, SessionManager};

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

pub(crate) async fn persist_effort_selection(
    session_manager: &SessionManager,
    session_id: &str,
    value: &str,
) -> anyhow::Result<()> {
    session_manager
        .set_extension_state(
            session_id,
            &EffortSelection {
                value: value.to_string(),
            },
        )
        .await
}

pub(crate) async fn clear_persisted_effort_selection(
    session_manager: &SessionManager,
    session_id: &str,
) -> anyhow::Result<()> {
    session_manager
        .clear_extension_state(
            session_id,
            EffortSelection::EXTENSION_NAME,
            EffortSelection::VERSION,
        )
        .await
}

pub(crate) async fn persist_requested_model(
    session_manager: &SessionManager,
    session_id: &str,
    value: &str,
) -> anyhow::Result<()> {
    session_manager
        .set_extension_state(
            session_id,
            &RequestedModel {
                value: value.to_string(),
            },
        )
        .await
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

#[cfg(test)]
pub(crate) fn store_selection(data: &mut ExtensionData, value: &str) -> anyhow::Result<()> {
    EffortSelection {
        value: value.to_string(),
    }
    .to_extension_data(data)
}

#[cfg(test)]
pub(crate) fn clear_selection(data: &mut ExtensionData) {
    data.extension_states.remove(&format!(
        "{}.{}",
        EffortSelection::EXTENSION_NAME,
        EffortSelection::VERSION
    ));
}

/// Resolve the effort used for a request.
///
/// A per-session user or agent selection wins over the automatic classifier,
/// which wins over the persisted model effort, configured default, and `High`
/// fallback. Unrecognised raw values resolve to `None` instead of falling
/// through, because the provider may manage that raw value itself.
pub(crate) fn resolve_effort(
    selected: Option<&str>,
    classifier: Option<ThinkingEffort>,
    model_effort: Option<&str>,
    default: Option<ThinkingEffort>,
) -> Option<ThinkingEffort> {
    if let Some(value) = selected {
        return value.parse().ok();
    }
    if classifier.is_some() {
        return classifier;
    }
    if let Some(raw) = model_effort {
        return raw.parse().ok();
    }
    default.or(Some(ThinkingEffort::High))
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
                None,
                Some(ThinkingEffort::High)
            ),
            Some(ThinkingEffort::Low)
        );
    }

    #[test]
    fn classifier_beats_default() {
        assert_eq!(
            resolve_effort(
                None,
                Some(ThinkingEffort::Low),
                None,
                Some(ThinkingEffort::High)
            ),
            Some(ThinkingEffort::Low)
        );
    }

    #[test]
    fn default_used_without_classifier_and_high_fallback() {
        assert_eq!(
            resolve_effort(None, None, None, Some(ThinkingEffort::Medium)),
            Some(ThinkingEffort::Medium)
        );
        assert_eq!(
            resolve_effort(None, None, None, None),
            Some(ThinkingEffort::High)
        );
    }

    #[test]
    fn unknown_selected_or_model_value_does_not_fall_through() {
        assert_eq!(
            resolve_effort(
                Some("provider-specific"),
                Some(ThinkingEffort::Low),
                None,
                Some(ThinkingEffort::High)
            ),
            None
        );
        assert_eq!(resolve_effort(None, None, Some("default"), None), None);
    }

    #[test]
    fn parseable_model_effort_beats_configured_default() {
        assert_eq!(
            resolve_effort(None, None, Some("low"), Some(ThinkingEffort::High)),
            Some(ThinkingEffort::Low)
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

    #[test]
    fn requested_model_state_round_trips() {
        let mut data = ExtensionData::default();
        store_requested_model(&mut data, "o3-mini-high").unwrap();
        assert_eq!(
            RequestedModel::from_extension_data(&data).map(|model| model.value),
            Some("o3-mini-high".to_string())
        );
    }
}
