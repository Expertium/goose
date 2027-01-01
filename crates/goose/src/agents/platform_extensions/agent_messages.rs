//! Send messages between agents in different chats (sessions).

use std::sync::Arc;

use futures::StreamExt;
use rmcp::model::{
    CallToolResult, ContentBlock, Implementation, InitializeResult, JsonObject, ServerCapabilities,
    Tool,
};
use serde::Deserialize;
use tokio_util::sync::CancellationToken;

use crate::agents::platform_extensions::{PlatformExtension, PlatformExtensionContext};
use crate::agents::tool_execution::ToolCallContext;
use crate::agents::{
    AgentEvent, SessionConfig, SessionLiveEvent, StartRunError, StateMachineServices,
};
use crate::conversation::message::{
    ActionRequiredData, AgentMessageContent, Message, MessageContent,
};
use crate::permission::Permission;
use crate::session::{Session, SessionType};
use crate::utils::sanitize_unicode_tags;
use oi_kit_agent::mcp::client::Error;

pub const EXTENSION_NAME: &str = "agent_messages";
pub const SEND_MESSAGE_TOOL_NAME: &str = "send_message";
pub const LIST_CHATS_TOOL_NAME: &str = "list_chats";

const MAX_CHATS_SHOWN: usize = 40;
const VISIBLE_CHAT_TYPES: &[SessionType] = &[
    SessionType::User,
    SessionType::Acp,
    SessionType::Gateway,
    SessionType::Scheduled,
];

pub struct AgentMessagesClient {
    info: InitializeResult,
    context: PlatformExtensionContext,
}

impl AgentMessagesClient {
    pub fn new(context: PlatformExtensionContext) -> Option<Self> {
        let info = InitializeResult::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(
                Implementation::new(EXTENSION_NAME, "1.0.0").with_title("Agent Messages"),
            )
            .with_instructions(
                "Send messages to agents in other chats. A message wakes the recipient chat if \
                 it is idle. Use list_chats to find a chat title or session id.",
            );
        Some(Self { info, context })
    }

    async fn visible_chats(&self) -> Vec<ChatSummary> {
        let sessions = self
            .context
            .session_manager
            .list_sessions_by_types(VISIBLE_CHAT_TYPES)
            .await
            .unwrap_or_default();
        sessions
            .into_iter()
            .filter(|session| session.archived_at.is_none())
            .map(|session| ChatSummary {
                id: session.id.clone(),
                title: display_title(&session),
                updated_at: session.updated_at,
            })
            .collect()
    }

    async fn handle_list_chats(&self, current_session_id: &str) -> CallToolResult {
        let mut chats = self.visible_chats().await;
        chats.sort_by_key(|a| std::cmp::Reverse(a.updated_at));
        let total = chats.len();
        chats.truncate(MAX_CHATS_SHOWN);

        let mut lines = vec![
            "Chats you can message (use the title or session id as the 'to' value):".to_string(),
        ];
        for chat in &chats {
            let marker = if chat.id == current_session_id {
                " (this chat)"
            } else {
                ""
            };
            lines.push(format!("- \"{}\" (id: {}){}", chat.title, chat.id, marker));
        }
        if total > chats.len() {
            lines.push(format!(
                "(Showing {} of {} chats; use a chat's session id if it is not listed.)",
                chats.len(),
                total
            ));
        }
        CallToolResult::success(vec![ContentBlock::text(lines.join("\n"))])
    }

    async fn handle_send_message(
        &self,
        ctx: &ToolCallContext,
        arguments: Option<JsonObject>,
    ) -> CallToolResult {
        let args: SendMessageArgs = match serde_json::from_value(serde_json::Value::Object(
            arguments.unwrap_or_default(),
        )) {
            Ok(args) => args,
            Err(error) => {
                return CallToolResult::error(vec![ContentBlock::text(format!(
                    "Invalid arguments: {error}"
                ))]);
            }
        };
        let body = args.message.trim();
        if body.is_empty() {
            return CallToolResult::error(vec![ContentBlock::text(
                "Message text must not be empty.",
            )]);
        }
        let to = args.to.trim();
        if to.is_empty() {
            return CallToolResult::error(vec![ContentBlock::text(
                "Recipient chat must not be empty.",
            )]);
        }

        let Some(services) = ctx.services().cloned() else {
            return CallToolResult::error(vec![ContentBlock::text(
                "Sending messages is not available in this context.",
            )]);
        };

        let from_title = match self
            .context
            .session_manager
            .get_session(&ctx.session_id, false)
            .await
        {
            Ok(session) => display_title(&session),
            Err(_) => ctx.session_id.clone(),
        };

        let chats = self.visible_chats().await;
        let recipient = match resolve_recipient(&chats, to, &ctx.session_id) {
            Ok(chat) => chat,
            Err(error) => return CallToolResult::error(vec![ContentBlock::text(error)]),
        };

        let message = build_agent_message(&ctx.session_id, &from_title, body);
        let summary = format!("Sent a message to '{}'.", recipient.title);

        let steered = services.session_is_busy(&recipient.id)
            && match services
                .steer_if_active(&recipient.id, message.clone())
                .await
            {
                Ok(accepted) => accepted,
                Err(error) => {
                    return CallToolResult::error(vec![ContentBlock::text(format!(
                        "Could not deliver message to '{}': {error}",
                        recipient.title
                    ))]);
                }
            };
        if !steered {
            let target = match self
                .context
                .session_manager
                .get_session(&recipient.id, false)
                .await
            {
                Ok(session) => session,
                Err(error) => {
                    return CallToolResult::error(vec![ContentBlock::text(format!(
                        "Could not open chat '{}': {error}",
                        recipient.title
                    ))]);
                }
            };
            services.touch_session(&recipient.id).await;
            if let Err(error) = services.restore_provider_from_session(&target).await {
                return CallToolResult::error(vec![ContentBlock::text(format!(
                    "Could not wake chat '{}': {error}",
                    recipient.title
                ))]);
            }
            let services_bg = Arc::clone(&services);
            let target_id = recipient.id.clone();
            let (started_tx, started_rx) = tokio::sync::oneshot::channel();
            tokio::spawn(async move {
                run_background_reply(services_bg, target_id, message, Some(started_tx)).await;
            });
            match started_rx.await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    return CallToolResult::error(vec![ContentBlock::text(format!(
                        "Could not wake chat '{}': {error}",
                        recipient.title
                    ))]);
                }
                Err(_) => {
                    return CallToolResult::error(vec![ContentBlock::text(format!(
                        "Could not wake chat '{}'.",
                        recipient.title
                    ))]);
                }
            }
        }

        let mut result = CallToolResult::success(vec![ContentBlock::text(summary)]);
        result.structured_content = Some(serde_json::json!({
            "status": "sent",
            "recipient": recipient.title,
            "recipientSessionId": recipient.id,
            "message": body,
        }));
        result
    }
}

#[async_trait::async_trait]
impl PlatformExtension for AgentMessagesClient {
    async fn list_tools(&self, _session_id: &str) -> Result<Vec<Tool>, Error> {
        Ok(vec![send_message_tool(), list_chats_tool()])
    }

    async fn call_tool(
        &self,
        ctx: &ToolCallContext,
        name: &str,
        arguments: Option<JsonObject>,
        _cancellation_token: CancellationToken,
    ) -> Result<CallToolResult, Error> {
        Ok(match name {
            SEND_MESSAGE_TOOL_NAME => self.handle_send_message(ctx, arguments).await,
            LIST_CHATS_TOOL_NAME => self.handle_list_chats(&ctx.session_id).await,
            _ => CallToolResult::error(vec![ContentBlock::text(format!("Unknown tool: {name}"))]),
        })
    }

    fn get_info(&self) -> Option<&InitializeResult> {
        Some(&self.info)
    }
}

#[derive(Debug, Deserialize)]
struct SendMessageArgs {
    to: String,
    message: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ChatSummary {
    id: String,
    title: String,
    updated_at: chrono::DateTime<chrono::Utc>,
}

fn send_message_tool() -> Tool {
    let schema = serde_json::json!({
        "type": "object",
        "properties": {
            "to": {
                "type": "string",
                "description": "Recipient chat title or session id. Call list_chats to see available chats."
            },
            "message": {
                "type": "string",
                "description": "Message text to deliver to the agent in the recipient chat."
            }
        },
        "required": ["to", "message"],
        "additionalProperties": false
    });
    Tool::new(
        SEND_MESSAGE_TOOL_NAME.to_string(),
        "Send a message to the agent in another chat. The recipient chat sees the message as received from this chat and wakes up to process it if it is idle. The result confirms which chat the message was sent to.".to_string(),
        schema.as_object().expect("send_message schema is an object").clone(),
    )
}

fn list_chats_tool() -> Tool {
    let schema = serde_json::json!({
        "type": "object",
        "properties": {},
        "additionalProperties": false
    });
    Tool::new(
        LIST_CHATS_TOOL_NAME.to_string(),
        "List the chats (sessions) that can receive messages with send_message, including their titles and session ids.".to_string(),
        schema.as_object().expect("list_chats schema is an object").clone(),
    )
}

fn display_title(session: &Session) -> String {
    let name = session.name.trim();
    if name.is_empty() {
        session.id.clone()
    } else {
        name.to_string()
    }
}

fn resolve_recipient(
    chats: &[ChatSummary],
    query: &str,
    current_session_id: &str,
) -> Result<ChatSummary, String> {
    let query = query.trim();
    if query == current_session_id {
        return Err("You cannot send a message to the current chat.".to_string());
    }
    if let Some(chat) = chats.iter().find(|chat| chat.id == query) {
        return Ok(chat.clone());
    }

    let lower = query.to_lowercase();
    let exact: Vec<&ChatSummary> = chats
        .iter()
        .filter(|chat| chat.title.to_lowercase() == lower)
        .collect();
    if exact.len() == 1 {
        if exact[0].id == current_session_id {
            return Err("You cannot send a message to the current chat.".to_string());
        }
        return Ok(exact[0].clone());
    }
    if exact.len() > 1 {
        return Err(ambiguous_error(query, &exact));
    }

    let partial: Vec<&ChatSummary> = chats
        .iter()
        .filter(|chat| chat.title.to_lowercase().contains(&lower))
        .collect();
    if partial.len() == 1 {
        if partial[0].id == current_session_id {
            return Err("You cannot send a message to the current chat.".to_string());
        }
        return Ok(partial[0].clone());
    }
    if partial.len() > 1 {
        return Err(ambiguous_error(query, &partial));
    }

    Err(format!(
        "No chat matches '{query}'. Call list_chats to see available chats."
    ))
}

fn ambiguous_error(query: &str, matches: &[&ChatSummary]) -> String {
    let mut message = format!("Multiple chats match '{query}'. Use a session id instead:");
    for chat in matches {
        message.push_str(&format!("\n- \"{}\" (id: {})", chat.title, chat.id));
    }
    message
}

fn build_agent_message(from_session_id: &str, from_title: &str, body: &str) -> Message {
    let mut message = Message::user();
    message.content.clear();
    message.content.push(MessageContent::AgentMessage(Box::new(
        AgentMessageContent {
            from_session_id: sanitize_unicode_tags(from_session_id),
            from_title: sanitize_unicode_tags(from_title),
            body: sanitize_unicode_tags(body),
        },
    )));
    message
}

struct BackgroundRunGuard {
    services: Arc<StateMachineServices>,
    session_id: String,
    run_id: String,
}

impl BackgroundRunGuard {
    async fn finish(self) {
        if self
            .services
            .clear_background_run(&self.session_id, &self.run_id)
        {
            self.services.trim_sessions().await;
        }
    }
}

impl Drop for BackgroundRunGuard {
    fn drop(&mut self) {
        if !self
            .services
            .clear_background_run(&self.session_id, &self.run_id)
        {
            return;
        }
        let services = Arc::clone(&self.services);
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                services.trim_sessions().await;
            });
        }
    }
}

async fn answer_background_action_required(
    services: &StateMachineServices,
    session_id: &str,
    message: &Message,
) {
    for content in &message.content {
        if let MessageContent::ActionRequired(action) = content {
            let result = match &action.data {
                ActionRequiredData::ToolConfirmation { id, .. } => {
                    services
                        .submit_tool_confirmation(session_id, id, Permission::DenyOnce)
                        .await
                }
                ActionRequiredData::Elicitation { id, .. } => {
                    crate::elicitation::complete_elicitation_with_generated_message(
                        &services.session_manager,
                        session_id,
                        id,
                        crate::action_required_manager::ElicitationOutcome::Cancel,
                    )
                    .await
                }
                _ => Ok(()),
            };
            if let Err(error) = result {
                tracing::warn!(session_id = %session_id, error = %error, "agent message: could not auto-answer action request");
            }
        }
    }
}

async fn run_background_reply(
    services: Arc<StateMachineServices>,
    session_id: String,
    message: Message,
    started: Option<tokio::sync::oneshot::Sender<Result<(), String>>>,
) {
    let message = message.with_generated_id_if_missing();
    let (run_id, cancel_token) = loop {
        let run_id = format!("run_{}", uuid::Uuid::new_v4());
        let cancel_token = CancellationToken::new();
        match services
            .start_background_run(&session_id, run_id.clone(), cancel_token.clone())
            .await
        {
            Ok(()) => break (run_id, cancel_token),
            Err(StartRunError::AgentRunExists { .. }) => {
                tracing::debug!(session_id = %session_id, "agent message: recipient became busy, steering instead");
                match services.steer_if_active(&session_id, message.clone()).await {
                    Ok(true) => {
                        if let Some(sender) = started {
                            let _ = sender.send(Ok(()));
                        }
                        return;
                    }
                    Ok(false) => continue,
                    Err(error) => {
                        if let Some(sender) = started {
                            let _ = sender.send(Err(error.to_string()));
                        }
                        return;
                    }
                }
            }
            Err(error) => {
                if let Some(sender) = started {
                    let _ = sender.send(Err(format!("{error:?}")));
                }
                return;
            }
        }
    };

    let guard = BackgroundRunGuard {
        services: Arc::clone(&services),
        session_id: session_id.clone(),
        run_id: run_id.clone(),
    };
    services.publish_live_event(&session_id, SessionLiveEvent::ActiveRun(Some(run_id)));

    let session_config = SessionConfig {
        id: session_id.clone(),
        schedule_id: None,
        max_turns: None,
    };
    let mut stream = match services
        .reply(message.clone(), session_config, Some(cancel_token))
        .await
    {
        Ok(stream) => stream,
        Err(error) => {
            tracing::warn!(session_id = %session_id, error = %error, "agent message: could not start reply");
            let persisted = services
                .session_manager
                .get_message_cursor(&session_id, message.id.as_deref().unwrap_or_default())
                .await
                .ok()
                .flatten()
                .is_some();
            if persisted {
                services
                    .publish_live_event(&session_id, SessionLiveEvent::Message(Arc::new(message)));
            }
            guard.finish().await;
            if let Some(sender) = started {
                let _ = sender.send(Err(error.to_string()));
            }
            return;
        }
    };

    services.publish_live_event(&session_id, SessionLiveEvent::Message(Arc::new(message)));
    if let Some(sender) = started {
        let _ = sender.send(Ok(()));
    }

    while let Some(event) = stream.next().await {
        match event {
            Ok(AgentEvent::Message(msg)) => {
                answer_background_action_required(&services, &session_id, &msg).await;
                services.publish_live_event(&session_id, SessionLiveEvent::Message(Arc::new(msg)));
            }
            Ok(AgentEvent::MessageUsage { message_id, usage }) => {
                services.publish_live_event(
                    &session_id,
                    SessionLiveEvent::MessageUsage { message_id, usage },
                );
            }
            Ok(AgentEvent::Usage(_)) => {
                services.publish_live_event(&session_id, SessionLiveEvent::Usage);
            }
            Ok(AgentEvent::McpNotification(notification)) => {
                services.publish_live_event(
                    &session_id,
                    SessionLiveEvent::McpNotification(notification),
                );
            }
            Ok(AgentEvent::HistoryReplaced(_)) => {
                services.publish_live_event(&session_id, SessionLiveEvent::HistoryReplaced);
            }
            Err(error) => {
                tracing::warn!(session_id = %session_id, error = %error, "agent message: reply failed");
                break;
            }
        }
    }

    services.publish_live_event(&session_id, SessionLiveEvent::Usage);
    guard.finish().await;
    tracing::debug!(session_id = %session_id, "agent message: reply finished");
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;

    fn chat(id: &str, title: &str) -> ChatSummary {
        ChatSummary {
            id: id.to_string(),
            title: title.to_string(),
            updated_at: Utc::now(),
        }
    }

    #[test]
    fn resolves_recipient_by_id_title_and_unique_partial() {
        let chats = vec![
            chat("current", "This Chat"),
            chat("a", "Manifold Market"),
            chat("b", "Gardening Notes"),
        ];

        assert_eq!(
            resolve_recipient(&chats, "b", "current").unwrap().title,
            "Gardening Notes"
        );
        assert_eq!(
            resolve_recipient(&chats, "manifold market", "current")
                .unwrap()
                .id,
            "a"
        );
        assert_eq!(
            resolve_recipient(&chats, "garden", "current").unwrap().id,
            "b"
        );
    }

    #[test]
    fn rejects_self_missing_and_ambiguous_recipients() {
        let chats = vec![
            chat("current", "This Chat"),
            chat("a", "Alpha one"),
            chat("b", "Alpha two"),
        ];

        assert!(resolve_recipient(&chats, "current", "current")
            .unwrap_err()
            .contains("current chat"));
        assert!(resolve_recipient(&chats, "this chat", "current")
            .unwrap_err()
            .contains("current chat"));
        assert!(resolve_recipient(&chats, "unknown", "current")
            .unwrap_err()
            .contains("No chat matches"));
        let error = resolve_recipient(&chats, "alpha", "current").unwrap_err();
        assert!(error.contains("Multiple chats match"));
        assert!(error.contains("a"));
        assert!(error.contains("b"));
    }

    #[test]
    fn agent_message_is_a_typed_peer_content_block() {
        let message = build_agent_message("session-a", "Chat A", "hello there");
        let agent = message
            .content
            .iter()
            .find_map(|content| match content {
                MessageContent::AgentMessage(agent) => Some(agent.as_ref()),
                _ => None,
            })
            .expect("agent message content");
        assert_eq!(agent.from_session_id, "session-a");
        assert_eq!(agent.from_title, "Chat A");
        assert_eq!(agent.body, "hello there");
        let model_text = agent.to_model_text();
        assert!(model_text.contains("Chat A"));
        assert!(model_text.contains("hello there"));
        assert!(model_text.contains("NOT from the user"));
        assert!(message.metadata.user_visible);
    }

    #[test]
    fn peer_message_sanitizes_unicode_tags_from_sender_and_body() {
        let message = build_agent_message(
            "session-a\u{E0041}",
            "Chat A\u{E0042}",
            "hello\u{E0043}world",
        );
        let MessageContent::AgentMessage(agent) = &message.content[0] else {
            panic!("expected agent message");
        };
        assert_eq!(agent.from_session_id, "session-a");
        assert_eq!(agent.from_title, "Chat A");
        assert_eq!(agent.body, "helloworld");
        assert!(!agent.to_model_text().contains('\u{E0041}'));
        assert!(!agent.to_model_text().contains('\u{E0043}'));
    }

    async fn services_with_live_attachment(
        disable_session_naming: bool,
    ) -> (
        Arc<StateMachineServices>,
        tempfile::TempDir,
        crate::agents::live_events::LiveEventReceiver,
    ) {
        let temp_dir = tempfile::tempdir().unwrap();
        let config = crate::agents::StateMachineServicesConfig::new(
            Arc::new(crate::session::SessionManager::new(
                temp_dir.path().to_path_buf(),
            )),
            crate::config::permission::PermissionManager::instance(),
            None,
            disable_session_naming,
            crate::agents::GoosePlatform::GooseDesktop,
        );
        let services = StateMachineServices::with_config(config);
        let (tx, rx) = crate::agents::live_events::live_events_channel(64);
        let client = crate::agents::extension_manager::client_context(
            &crate::agents::GoosePlatform::GooseDesktop,
            None,
        );
        let attachment = crate::agents::Attachment {
            client,
            session_names: None,
            live_events: Some(tx),
        };
        services.attach_session("s", 1, attachment).await;
        (services, temp_dir, rx)
    }

    #[tokio::test]
    async fn a_reply_failing_after_saving_still_publishes_the_message() {
        let (services, _dir, mut rx) = services_with_live_attachment(false).await;
        services
            .session_manager
            .create_session_with_id(
                "s",
                std::path::PathBuf::from("."),
                "Chat".into(),
                crate::session::session_manager::SessionType::User,
                crate::config::GooseMode::default(),
            )
            .await
            .unwrap();
        services
            .session_manager
            .update("s")
            .provider_name("missing-provider")
            .apply()
            .await
            .unwrap();
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        run_background_reply(
            Arc::clone(&services),
            "s".into(),
            build_agent_message("other", "Other Chat", "hello"),
            Some(started_tx),
        )
        .await;
        assert!(!services.session_is_busy("s"));
        assert!(started_rx.await.unwrap().is_err());
        assert!(std::iter::from_fn(|| rx.try_recv().ok())
            .any(|event| matches!(event, SessionLiveEvent::Message(_))));
    }

    #[tokio::test]
    async fn background_guard_clears_the_run_once_on_drop_or_finish() {
        let (services, _dir, mut rx) = services_with_live_attachment(true).await;
        services
            .start_background_run("s", "run_1".into(), CancellationToken::new())
            .await
            .unwrap();
        assert!(services.session_is_busy("s"));
        services.publish_live_event("s", SessionLiveEvent::ActiveRun(Some("run_1".into())));
        assert!(matches!(
            rx.try_recv().unwrap(),
            SessionLiveEvent::ActiveRun(Some(_))
        ));
        drop(BackgroundRunGuard {
            services: Arc::clone(&services),
            session_id: "s".into(),
            run_id: "run_1".into(),
        });
        assert!(!services.session_is_busy("s"));
        assert!(matches!(
            rx.try_recv().unwrap(),
            SessionLiveEvent::ActiveRun(None)
        ));
        assert!(rx.try_recv().is_err(), "idle is announced only once");
        services
            .start_background_run("s", "run_2".into(), CancellationToken::new())
            .await
            .unwrap();
        services.publish_live_event("s", SessionLiveEvent::ActiveRun(Some("run_2".into())));
        assert!(matches!(
            rx.try_recv().unwrap(),
            SessionLiveEvent::ActiveRun(Some(_))
        ));
        BackgroundRunGuard {
            services: Arc::clone(&services),
            session_id: "s".into(),
            run_id: "run_2".into(),
        }
        .finish()
        .await;
        services
            .start_background_run("s", "run_3".into(), CancellationToken::new())
            .await
            .unwrap();
        assert!(services.session_is_busy("s"));
        assert!(matches!(
            rx.try_recv().unwrap(),
            SessionLiveEvent::ActiveRun(None)
        ));
        assert!(rx.try_recv().is_err());
        assert!(services.clear_background_run("s", "run_3"));
    }

    #[tokio::test]
    async fn a_reply_that_cannot_start_announces_idle_and_reports_the_error() {
        let (services, _dir, mut rx) = services_with_live_attachment(true).await;
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        run_background_reply(
            Arc::clone(&services),
            "s".into(),
            build_agent_message("other", "Other Chat", "hello"),
            Some(started_tx),
        )
        .await;
        assert!(!services.session_is_busy("s"));
        assert!(started_rx.await.unwrap().is_err());
        let events: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        let active: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                SessionLiveEvent::ActiveRun(run_id) => Some(run_id.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(active.len(), 2);
        assert!(active[0].is_some());
        assert!(active[1].is_none());
    }

    #[tokio::test]
    async fn background_action_required_cancels_pending_elicitation() {
        let (services, _dir, _rx) = services_with_live_attachment(true).await;
        services
            .session_manager
            .create_session_with_id(
                "s",
                std::path::PathBuf::from("."),
                "Chat".into(),
                crate::session::session_manager::SessionType::User,
                crate::config::GooseMode::default(),
            )
            .await
            .unwrap();
        let action_required = services.session_manager.action_required();
        let mut requests = action_required
            .register_action_required_stream("s".into(), "call-1".into())
            .await;
        let waiter = {
            let action_required = Arc::clone(&action_required);
            tokio::spawn(async move {
                action_required
                    .request_and_wait(
                        "s".into(),
                        "call-1".into(),
                        "Need input".into(),
                        serde_json::json!({"type": "object"}),
                        std::time::Duration::from_secs(5),
                    )
                    .await
            })
        };
        let message = tokio::time::timeout(std::time::Duration::from_secs(1), requests.recv())
            .await
            .unwrap()
            .unwrap();
        let id = match &message.content[0] {
            MessageContent::ActionRequired(action) => match &action.data {
                ActionRequiredData::Elicitation { id, .. } => id.clone(),
                _ => panic!("expected elicitation request"),
            },
            _ => panic!("expected action required message"),
        };
        assert!(action_required
            .pending_elicitation("s", &id)
            .await
            .is_some());
        answer_background_action_required(&services, "s", &message).await;
        let outcome = tokio::time::timeout(std::time::Duration::from_secs(1), waiter)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(
            outcome,
            crate::action_required_manager::ElicitationOutcome::Cancel
        );
        assert!(action_required
            .pending_elicitation("s", &id)
            .await
            .is_none());
    }
}
