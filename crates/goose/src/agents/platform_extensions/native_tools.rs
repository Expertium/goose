use std::sync::Arc;

use oi_kit_providers::thinking::ThinkingEffortSupport;
use rmcp::model::{CallToolResult, ContentBlock, JsonObject, Tool};
use serde_json::json;

use crate::agents::platform_extensions::agent_messages::{self, AgentMessagesClient};
use crate::agents::services::StateMachineServices;
use crate::agents::tool_execution::ToolCallContext;
use crate::config::Config;
use crate::session::{Session, SessionType};

pub(crate) const SET_THINKING_EFFORT_TOOL_NAME: &str = "set_thinking_effort";
const AGENT_MESSAGES_EXTENSION: &str = "agent_messages";

pub(crate) fn is_native_tool_name(name: &str) -> bool {
    name == SET_THINKING_EFFORT_TOOL_NAME || name == agent_messages::SEND_MESSAGE_TOOL_NAME
}

pub(crate) fn tools(session: &Session) -> Vec<Tool> {
    tools_for_session_type(session.session_type, send_message_enabled())
}

fn tools_for_session_type(session_type: SessionType, send_message_enabled: bool) -> Vec<Tool> {
    let mut tools = Vec::new();
    if session_type != SessionType::SubAgent {
        tools.push(set_thinking_effort_tool());
    }
    if send_message_enabled {
        tools.push(agent_messages::send_message_tool());
    }
    tools
}

fn send_message_enabled() -> bool {
    send_message_enabled_with(Config::global())
}

fn send_message_enabled_with(config: &Config) -> bool {
    let Ok(merged) = config.load_raw_merged() else {
        return true;
    };
    let Some(raw) = merged
        .get("extensions")
        .and_then(serde_yaml::Value::as_mapping)
    else {
        return true;
    };
    let target_key = crate::config::extensions::name_to_key(AGENT_MESSAGES_EXTENSION);
    let matches_key = |value: &str| crate::config::extensions::name_to_key(value) == target_key;
    !raw.iter().any(|(candidate, value)| {
        let key_match = candidate.as_str().is_some_and(matches_key);
        let name_match = value
            .get("name")
            .and_then(serde_yaml::Value::as_str)
            .is_some_and(matches_key);
        (key_match || name_match)
            && value.get("enabled").and_then(serde_yaml::Value::as_bool) == Some(false)
    })
}

fn set_thinking_effort_tool() -> Tool {
    let schema = json!({"type":"object","properties":{"effort":{"type":"string","enum":["low","medium","high","max"],"description":"Thinking effort level for this session."}},"required":["effort"],"additionalProperties":false});
    Tool::new(
        SET_THINKING_EFFORT_TOOL_NAME,
        "Set the thinking effort level for this session.",
        schema.as_object().expect("schema is an object").clone(),
    )
}

fn tool_error(message: impl Into<String>) -> CallToolResult {
    CallToolResult::error(vec![ContentBlock::text(message.into())])
}

pub(crate) async fn call(
    services: Arc<StateMachineServices>,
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
        agent_messages::SEND_MESSAGE_TOOL_NAME => {
            if !send_message_enabled() {
                return tool_error(
                    "send_message is disabled by extensions.agent_messages.enabled: false.",
                );
            }
            let client = AgentMessagesClient::from_services(&services);
            let ctx =
                ToolCallContext::new(session.id.clone(), Some(session.working_dir.clone()), None)
                    .with_services(services);
            client.handle_send_message(&ctx, arguments).await
        }
        _ => tool_error(format!("Unknown tool: {name}")),
    }
}

fn validate_requested_effort_support(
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
    use tempfile::NamedTempFile;

    fn has(tools: Vec<Tool>, name: &str) -> bool {
        tools.iter().any(|tool| tool.name.as_ref() == name)
    }

    #[test]
    fn set_thinking_effort_is_main_session_only() {
        assert!(has(
            tools_for_session_type(SessionType::User, true),
            SET_THINKING_EFFORT_TOOL_NAME
        ));
        let subagent = tools_for_session_type(SessionType::SubAgent, true);
        assert!(!has(subagent.clone(), SET_THINKING_EFFORT_TOOL_NAME));
        assert!(has(subagent, agent_messages::SEND_MESSAGE_TOOL_NAME));
        assert!(!has(
            tools_for_session_type(SessionType::User, false),
            agent_messages::SEND_MESSAGE_TOOL_NAME
        ));
    }

    #[test]
    fn send_message_is_enabled_by_default_and_honors_disable_config() {
        let cf = NamedTempFile::new().unwrap();
        let sf = NamedTempFile::new().unwrap();
        assert!(send_message_enabled_with(
            &Config::new_with_file_secrets(cf.path(), sf.path()).unwrap()
        ));
        let disabled = NamedTempFile::new().unwrap();
        std::fs::write(disabled.path(), "extensions:\n  agent_messages:\n    type: builtin\n    name: agent_messages\n    enabled: false\n").unwrap();
        assert!(!send_message_enabled_with(
            &Config::new_with_file_secrets(disabled.path(), sf.path()).unwrap()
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
