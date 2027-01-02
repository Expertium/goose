mod active_run;
pub(crate) mod context_footer;
pub mod context_report;
pub mod execute_commands;
pub mod extension;
pub mod extension_config;
pub mod extension_manager;
pub mod extension_runtime;
pub(crate) mod gen_ai_telemetry;
mod large_response_handler;
pub(crate) mod live_events;
pub mod moim;
pub mod platform_extensions;
#[cfg(feature = "scheduler")]
pub mod platform_tools;
pub mod prompt_manager;
pub mod provider_manager;
pub mod reply_parts;
pub mod retry;
#[cfg(feature = "scheduler")]
mod schedule_tool;
mod services;
mod session_hooks;
mod session_runtime;
pub mod state_machine;
mod state_machine_builder;
pub mod subagent_execution_tool;
pub(crate) mod subagent_handler;
pub(crate) mod subagent_task_config;
pub(crate) mod tool_call_placeholders;
mod tool_confirmation_coordinator;
pub mod tool_execution;
pub mod tool_snapshot;
pub mod types;
pub mod validate_extensions;

pub use active_run::ActiveRunRegistry;
pub(crate) use active_run::{CancelAgentRunResult, StartRunError};
pub use execute_commands::{context_management_unsupported_message, COMPACT_TRIGGERS};
pub use extension::{ExtensionConfig, ExtensionError};
pub use extension_manager::{ExtensionLoadResult, ExtensionManager};
pub(crate) use large_response_handler::max_tool_response_size;
pub use live_events::{live_events_channel, LiveEventReceiver, LiveEventSender, TryRecvError};
pub use oi_kit_agent::events::AgentEvent;
pub use oi_kit_agent::mcp::Container;
pub use oi_kit_agent::mcp::{
    container, malware_check as extension_malware_check, tool_schema_normalize,
};
pub use prompt_manager::PromptManager;
#[cfg(feature = "scheduler")]
pub use schedule_tool::ScheduleTool;
pub(crate) use services::model_selection_changed;
pub use services::{GoosePlatform, StateMachineServices, StateMachineServicesConfig, TurnSettings};
pub use session_runtime::SessionLiveEvent;
pub use session_runtime::{Attachment, SessionRuntime};
pub use subagent_handler::SUBAGENT_TOOL_REQUEST_TYPE;
pub use subagent_task_config::TaskConfig;
pub use tool_execution::ToolCallContext;
pub use types::{RetryConfig, SessionConfig, SuccessCheck};

/// The provider session to resume must belong to the same provider and model:
/// a gateway provider can serve several models, and a session id from one model
/// is not valid for another.
pub(crate) fn latest_provider_session_id<'a>(
    messages: &'a [crate::conversation::message::Message],
    provider: &str,
    model: &str,
) -> Option<&'a str> {
    let inference = messages
        .iter()
        .rev()
        .find_map(|message| message.metadata.inference.as_ref())?;
    (inference.provider == provider && inference.requested_model == model)
        .then_some(inference.provider_session_id.as_deref())
        .flatten()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conversation::message::{InferenceMetadata, Message};

    fn inference(provider: &str, model: &str, session_id: &str) -> Message {
        Message::assistant().with_inference(InferenceMetadata {
            provider: provider.to_string(),
            requested_model: model.to_string(),
            resolved_model: None,
            provider_session_id: Some(session_id.to_string()),
        })
    }

    #[test]
    fn provider_session_id_matches_provider_and_model() {
        let messages = [inference("databricks_v2", "claude-opus", "opus-session")];

        assert_eq!(
            latest_provider_session_id(&messages, "databricks_v2", "claude-opus"),
            Some("opus-session")
        );
        assert_eq!(
            latest_provider_session_id(&messages, "databricks_v2", "kimi-k3"),
            None
        );
        assert_eq!(
            latest_provider_session_id(&messages, "openai", "claude-opus"),
            None
        );
    }
}
