use std::sync::Arc;

use rmcp::model::{CallToolResult, ContentBlock, JsonObject, Tool};
use serde_json::json;

use crate::agents::platform_extensions::agent_messages::{self, AgentMessagesClient};
use crate::agents::services::StateMachineServices;
use crate::agents::tool_execution::ToolCallContext;
use crate::session::{Session, SessionType};

pub(crate) const SET_THINKING_EFFORT_TOOL_NAME: &str = "set_thinking_effort";

pub(crate) fn is_native_tool_name(name: &str) -> bool {
    name == SET_THINKING_EFFORT_TOOL_NAME || name == agent_messages::SEND_MESSAGE_TOOL_NAME
}

pub(crate) fn tools(session: &Session) -> Vec<Tool> {
    tools_for_session_type(session.session_type)
}

fn is_main_session(session_type: SessionType) -> bool {
    session_type != SessionType::SubAgent
}

fn tools_for_session_type(session_type: SessionType) -> Vec<Tool> {
    let mut tools = Vec::new();
    if is_main_session(session_type) {
        tools.push(set_thinking_effort_tool());
    }
    tools.push(agent_messages::send_message_tool());
    tools
}

fn set_thinking_effort_tool() -> Tool {
    let schema = json!({
        "type": "object",
        "properties": {
            "effort": {
                "type": "string",
                "enum": ["off", "low", "medium", "high", "max"],
                "description": "Thinking effort level for this session."
            }
        },
        "required": ["effort"],
        "additionalProperties": false
    });
    Tool::new(
        SET_THINKING_EFFORT_TOOL_NAME,
        "Set the thinking effort level for this session.",
        schema.as_object().expect("schema is an object").clone(),
    )
}

pub(crate) async fn call(
    services: Arc<StateMachineServices>,
    session: &Session,
    name: &str,
    arguments: Option<JsonObject>,
) -> CallToolResult {
    match name {
        SET_THINKING_EFFORT_TOOL_NAME => {
            if !is_main_session(session.session_type) {
                return CallToolResult::error(vec![ContentBlock::text(
                    "set_thinking_effort is only available in the main session.",
                )]);
            }
            let Some(effort) = arguments
                .as_ref()
                .and_then(|args| args.get("effort"))
                .and_then(|value| value.as_str())
                .map(str::trim)
                .filter(|effort| !effort.is_empty())
            else {
                return CallToolResult::error(vec![ContentBlock::text(
                    "Missing required argument: effort.",
                )]);
            };
            match services.update_thinking_effort(&session.id, effort).await {
                Ok(()) => CallToolResult::success(vec![ContentBlock::text(format!(
                    "Thinking effort set to '{effort}' for this session."
                ))]),
                Err(error) => CallToolResult::error(vec![ContentBlock::text(format!(
                    "Failed to set thinking effort: {error}"
                ))]),
            }
        }
        agent_messages::SEND_MESSAGE_TOOL_NAME => {
            let client = AgentMessagesClient::from_services(&services);
            let ctx =
                ToolCallContext::new(session.id.clone(), Some(session.working_dir.clone()), None)
                    .with_services(services);
            client.handle_send_message(&ctx, arguments).await
        }
        _ => CallToolResult::error(vec![ContentBlock::text(format!("Unknown tool: {name}"))]),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn set_thinking_effort_is_main_session_only() {
        let main = tools_for_session_type(SessionType::User);
        assert!(main
            .iter()
            .any(|tool| tool.name.as_ref() == SET_THINKING_EFFORT_TOOL_NAME));
        let subagent = tools_for_session_type(SessionType::SubAgent);
        assert!(!subagent
            .iter()
            .any(|tool| tool.name.as_ref() == SET_THINKING_EFFORT_TOOL_NAME));
        assert!(subagent
            .iter()
            .any(|tool| tool.name.as_ref() == agent_messages::SEND_MESSAGE_TOOL_NAME));
    }
}
