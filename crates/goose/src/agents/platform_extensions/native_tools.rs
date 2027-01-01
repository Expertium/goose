use oi_kit_providers::thinking::ThinkingEffortSupport;
use rmcp::model::{CallToolResult, ContentBlock, JsonObject, Tool};
use serde_json::json;

use crate::agents::services::StateMachineServices;
use crate::session::{Session, SessionType};

pub(crate) const SET_THINKING_EFFORT_TOOL_NAME: &str = "set_thinking_effort";
/// Reserved for the future native send_message tool so extension tools cannot claim the name.
pub(crate) const RESERVED_SEND_MESSAGE_TOOL_NAME: &str = "send_message";

pub(crate) fn is_native_tool_name(name: &str) -> bool {
    is_dispatchable_native_tool_name(name) || name == RESERVED_SEND_MESSAGE_TOOL_NAME
}

pub(crate) fn is_dispatchable_native_tool_name(name: &str) -> bool {
    name == SET_THINKING_EFFORT_TOOL_NAME
}

pub(crate) fn tools(session: &Session) -> Vec<Tool> {
    tools_for_session_type(session.session_type)
}

fn tools_for_session_type(session_type: SessionType) -> Vec<Tool> {
    if session_type == SessionType::SubAgent {
        Vec::new()
    } else {
        vec![set_thinking_effort_tool()]
    }
}

fn set_thinking_effort_tool() -> Tool {
    let schema = json!({"type":"object","properties":{"effort":{"type":"string","enum":["low","medium","high","max"],"description":"Thinking effort level for this session."}},"required":["effort"],"additionalProperties":false});
    Tool::new(
        SET_THINKING_EFFORT_TOOL_NAME,
        "Change the thinking effort for this session. The choice persists for all future turns until you or the user changes it.",
        schema.as_object().expect("schema is an object").clone(),
    )
}

fn tool_error(message: impl Into<String>) -> CallToolResult {
    CallToolResult::error(vec![ContentBlock::text(message.into())])
}

pub(crate) async fn call(
    services: std::sync::Arc<StateMachineServices>,
    session: &Session,
    name: &str,
    arguments: Option<JsonObject>,
) -> CallToolResult {
    match name {
        SET_THINKING_EFFORT_TOOL_NAME => {
            if session.session_type == SessionType::SubAgent {
                return tool_error("set_thinking_effort is only available in the main session.");
            }
            let effort = arguments
                .as_ref()
                .and_then(|args| args.get("effort"))
                .and_then(|value| value.as_str())
                .map(str::trim)
                .filter(|effort| !effort.is_empty());
            let Some(effort) = effort else {
                return tool_error("Missing required argument: effort.");
            };
            let effort = match effort {
                "low" | "medium" | "high" | "max" => effort,
                _ => return tool_error("`effort` must be low, medium, high, or max."),
            };
            let provider = match services.providers.provider_for(session).await {
                Ok(provider) => provider,
                Err(error) => return tool_error(error.to_string()),
            };
            let model_config = match crate::agents::provider_manager::model_config_for(session) {
                Ok(config) => config,
                Err(error) => return tool_error(error.to_string()),
            };
            if let Err(error) = validate_requested_effort_support(
                provider.get_name(),
                &model_config,
                &provider.thinking_effort_support(),
                effort,
            ) {
                return tool_error(error);
            }
            match services.update_thinking_effort(&session.id, effort).await {
                Ok(()) => CallToolResult::success(vec![ContentBlock::text(format!(
                    "Thinking effort set to '{effort}' for this session."
                ))]),
                Err(error) => tool_error(format!("Failed to set thinking effort: {error}")),
            }
        }
        _ => tool_error(format!("Unknown tool: {name}")),
    }
}

pub(crate) fn validate_requested_effort_support(
    provider_name: &str,
    model_config: &oi_kit_providers::model::ModelConfig,
    support: &ThinkingEffortSupport,
    effort: &str,
) -> Result<(), String> {
    let unsupported = || format!("Thinking effort '{effort}' is not supported by this provider");
    match support {
        ThinkingEffortSupport::Options(capability) => {
            crate::acp::map_effort_value(capability, effort)
                .map(|_| ())
                .ok_or_else(unsupported)
        }
        ThinkingEffortSupport::Unsupported => Err(unsupported()),
        ThinkingEffortSupport::Unspecified => {
            if unspecified_supports_thinking_effort(provider_name, model_config) {
                Ok(())
            } else {
                Err(unsupported())
            }
        }
    }
}

fn unspecified_supports_thinking_effort(
    provider_name: &str,
    model_config: &oi_kit_providers::model::ModelConfig,
) -> bool {
    if let Some(reasoning) = model_config.reasoning {
        return reasoning;
    }
    if model_config.is_reasoning_model()
        || model_config.thinking_effort_levels(provider_name).is_some()
    {
        return true;
    }
    match oi_kit_providers::canonical::maybe_get_canonical_model(
        provider_name,
        &model_config.model_name,
    ) {
        Some(canonical) => match canonical.reasoning {
            Some(reasoning) => reasoning,
            None => {
                canonical.reasoning_toggle
                    || canonical.thinking_mode.is_some()
                    || canonical
                        .reasoning_efforts
                        .as_ref()
                        .is_some_and(|efforts| !efforts.is_empty())
            }
        },
        None => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use oi_kit_providers::thinking::{ThinkingEffortCapability, ThinkingEffortOption};

    fn has(tools: Vec<Tool>, name: &str) -> bool {
        tools.iter().any(|tool| tool.name.as_ref() == name)
    }

    #[test]
    fn set_thinking_effort_is_main_session_only() {
        assert!(has(
            tools_for_session_type(SessionType::User),
            SET_THINKING_EFFORT_TOOL_NAME
        ));
        let subagent = tools_for_session_type(SessionType::SubAgent);
        assert!(!has(subagent, SET_THINKING_EFFORT_TOOL_NAME));
    }

    #[test]
    fn send_message_name_is_reserved_without_dispatch() {
        assert!(is_native_tool_name(RESERVED_SEND_MESSAGE_TOOL_NAME));
        assert!(!is_dispatchable_native_tool_name(
            RESERVED_SEND_MESSAGE_TOOL_NAME
        ));
        assert!(is_dispatchable_native_tool_name(
            SET_THINKING_EFFORT_TOOL_NAME
        ));
        assert!(crate::agents::platform_extensions::is_native_tool_name(
            "send_message"
        ));
        assert!(!crate::agents::platform_extensions::is_native_tool_name(
            "agent_messages__send_message"
        ));
    }

    #[test]
    fn thinking_effort_validation_checks_support_and_max_mapping() {
        let model = oi_kit_providers::model::ModelConfig::new("test-model");
        assert!(validate_requested_effort_support(
            "p",
            &model,
            &ThinkingEffortSupport::Unsupported,
            "medium"
        )
        .unwrap_err()
        .contains("not supported by this provider"));
        let capability = ThinkingEffortCapability {
            option_id: "effort".into(),
            values: vec![ThinkingEffortOption {
                value: "xhigh".into(),
                label: "xhigh".into(),
            }],
            current: None,
        };
        assert!(validate_requested_effort_support(
            "p",
            &model,
            &ThinkingEffortSupport::Options(capability),
            "max"
        )
        .is_ok());
    }
}
