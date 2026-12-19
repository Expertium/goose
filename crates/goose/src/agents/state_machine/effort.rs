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

pub(crate) async fn persist_model_selection(
    session_manager: &SessionManager,
    session_id: &str,
    selected_effort: Option<&str>,
    requested_model: &str,
) -> anyhow::Result<()> {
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
    session_manager
        .update_extension_data(session_id, move |data| {
            if let Some(value) = selection_value {
                data.set_extension_state(
                    EffortSelection::EXTENSION_NAME,
                    EffortSelection::VERSION,
                    value,
                );
            } else {
                data.extension_states.remove(&selection_key);
            }
            data.set_extension_state(
                RequestedModel::EXTENSION_NAME,
                RequestedModel::VERSION,
                requested_value,
            );
        })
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

/// Resolve the effort used for a request.
///
/// A per-session user or agent selection wins over the automatic classifier,
/// which wins over the persisted model effort, configured default, and `High`
/// fallback. Unrecognised raw values resolve to `None` instead of falling
/// through, because the provider may manage that raw value itself.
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
    if let Some(value) = selected {
        return value.parse().ok();
    }
    if classifier.is_some() {
        return classifier;
    }
    if let Some(raw) = model_effort {
        return raw.parse().ok();
    }
    default
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolver_precedence_and_unparseable_values() {
        let high = Some(ThinkingEffort::High);
        let low = Some(ThinkingEffort::Low);
        assert_eq!(
            resolve_effort(Some("low"), Some(ThinkingEffort::Medium), None, high),
            low
        );
        assert_eq!(
            resolve_effort(None, Some(ThinkingEffort::Low), None, high),
            low
        );
        assert_eq!(resolve_effort(None, None, Some("low"), high), low);
        assert_eq!(resolve_effort(None, None, None, high), high);
        assert_eq!(resolve_effort(None, None, None, None), None);
        assert_eq!(
            resolve_effort(Some("provider-specific"), low, None, high),
            None
        );
        assert_eq!(resolve_effort(None, None, Some("default"), None), None);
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
        let model = RequestedModel::from_extension_data(&data);
        assert_eq!(
            model.map(|model| model.value).as_deref(),
            Some("o3-mini-high")
        );
    }
}
