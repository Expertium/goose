//! Goose-specific inference request preparation.

use crate::agents::tool_call_placeholders::{
    advance_tool_call_placeholders, apply_tool_call_placeholders, is_near_compaction,
    ToolCallPlaceholderSettings, ToolCallPlaceholderState,
};
use crate::agents::tool_snapshot::ToolSnapshot;
use crate::agents::PromptManager;
use crate::agents::StateMachineServices;
use crate::config::GooseMode;
use crate::session::extension_data::ExtensionState;
use crate::session::Session;
use crate::tool_inspection::ToolInspectionManager;
use anyhow::Result;
use async_trait::async_trait;
use oi_kit_agent::inference::{InferenceRequestPreparer, PreparedInferenceRequest};
use oi_kit_agent::operation::{messages_since_kickoff, InferenceInput};
use oi_kit_providers::conversation::message::Message;
use oi_kit_providers::conversation::Conversation;
use std::sync::{Arc, Mutex as StdMutex};

pub struct GooseInferenceRequestPreparer<'a> {
    pub(crate) services: Arc<StateMachineServices>,
    pub(crate) tool_snapshot: Arc<StdMutex<Option<Arc<ToolSnapshot>>>>,
    pub(crate) tool_inspection_manager: &'a ToolInspectionManager,
    pub(crate) context_limit: usize,
    pub(crate) tool_call_placeholders: Option<ToolCallPlaceholderSettings>,
}

#[async_trait]
impl InferenceRequestPreparer<Session> for GooseInferenceRequestPreparer<'_> {
    async fn prepare_session(&self, session: &Session) -> Result<Option<Session>> {
        let (session, lease) = self.services.current_session_snapshot(session).await?;
        *self
            .tool_snapshot
            .lock()
            .expect("tool snapshot unavailable") = Some(Arc::new(lease));
        Ok(Some(session))
    }

    async fn prepare(
        &self,
        session: &Session,
        conversation: &Conversation,
        input: InferenceInput,
    ) -> Result<PreparedInferenceRequest> {
        #[cfg(feature = "code-mode")]
        let code_execution_mode = self
            .tool_snapshot
            .lock()
            .expect("tool snapshot unavailable")
            .as_ref()
            .is_some_and(|lease| {
                lease.is_enabled(crate::agents::platform_extensions::code_execution::EXTENSION_NAME)
            });
        #[cfg(not(feature = "code-mode"))]
        let code_execution_mode = false;

        let goose_mode = session.goose_mode;
        if goose_mode == GooseMode::SmartApprove {
            self.tool_inspection_manager
                .apply_tool_annotations(&input.tools);
        }
        let tools = crate::agents::reply_parts::prepare_inference_tools(
            input.tools,
            code_execution_mode,
            goose_mode,
            self.tool_inspection_manager,
        );
        let system_prompt =
            PromptManager::new().build_system_prompt(session, input.prompt_parts, goose_mode)?;
        let turn = messages_since_kickoff(conversation)?;
        let turn_start = turn
            .first()
            .and_then(|message| chrono::DateTime::from_timestamp(message.created, 0))
            .map(|timestamp| timestamp.with_timezone(&chrono::Local))
            .unwrap_or_else(chrono::Local::now);
        let last = turn
            .iter()
            .rev()
            .find(|message| message.is_turn_context())
            .map(Message::as_concat_text);
        let context_limit = Some(self.context_limit);
        let additional_messages = crate::agents::moim::turn_context_event(
            &session.working_dir,
            context_limit,
            input.moim_parts,
            turn_start,
        )
        .filter(|event| Some(event.as_concat_text()) != last)
        .into_iter()
        .collect();
        Ok(PreparedInferenceRequest {
            system_prompt,
            tools,
            additional_messages,
        })
    }

    async fn prepare_provider_messages(
        &self,
        session: &Session,
        _conversation: &Conversation,
        messages: &mut Vec<Message>,
        tools: &[rmcp::model::Tool],
    ) -> Result<()> {
        let Some(settings) = &self.tool_call_placeholders else {
            return Ok(());
        };
        let mut state = ToolCallPlaceholderState::from_extension_data(&session.extension_data)
            .unwrap_or_default();
        let counter = match crate::token_counter::shared_token_counter().await {
            Ok(counter) => Some(counter),
            Err(error) => {
                tracing::warn!("Failed to create token counter for tool placeholders: {error}");
                None
            }
        };
        let compaction_threshold = crate::context_mgmt::auto_compact_threshold(self.context_limit);
        if let Some(counter) = counter {
            if !is_near_compaction(
                session.usage.total_tokens,
                self.context_limit,
                compaction_threshold,
            ) {
                if let Some(next) =
                    advance_tool_call_placeholders(&state, messages, tools, settings, &counter)
                {
                    if next != state {
                        match self
                            .services
                            .session_manager
                            .set_extension_state(&session.id, &next)
                            .await
                        {
                            Ok(()) => {
                                let placeholders_before = state.placeholders.len();
                                let placeholders_after = next.placeholders.len();
                                state = next;
                                crate::providers::cache_events::record_cache_event(
                                    "tool_call_placeholder_advance",
                                    serde_json::json!({
                                        "placeholders_before": placeholders_before,
                                        "placeholders_after": placeholders_after,
                                        "new_placeholders": placeholders_after.saturating_sub(placeholders_before),
                                    }),
                                );
                            }
                            Err(error) => {
                                tracing::warn!("Failed to persist tool placeholder state: {error}");
                            }
                        }
                    }
                }
            }
        }
        apply_tool_call_placeholders(messages, &state);
        Ok(())
    }
}
