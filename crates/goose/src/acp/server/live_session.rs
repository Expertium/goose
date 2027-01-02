use super::*;
use crate::agents::SessionLiveEvent;

pub(super) fn spawn_live_session_forwarder(
    cx: ConnectionTo<Client>,
    services: Arc<StateMachineServices>,
    acp_session_id: SessionId,
    goose_session_id: String,
    connection: u64,
    supports_goose_custom_notifications: bool,
) -> mpsc::UnboundedSender<SessionLiveEvent> {
    let (tx, mut rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        let mut forwarder = LiveSessionForwarder {
            cx,
            services,
            acp_session_id,
            goose_session_id,
            connection,
            supports_goose_custom_notifications,
            output_token_limit_reached: false,
            output_limit: OutputTokenLimitTracker::default(),
            tool_requests: HashMap::new(),
            context_limit: None,
            local_tokens: None,
        };
        while let Some(event) = rx.recv().await {
            if let Err(error) = forwarder.handle(event).await {
                debug!(
                    session_id = %forwarder.goose_session_id,
                    ?error,
                    "Connection closed while forwarding background session events"
                );
                break;
            }
        }
    });
    tx
}

struct LiveSessionForwarder {
    cx: ConnectionTo<Client>,
    services: Arc<StateMachineServices>,
    acp_session_id: SessionId,
    goose_session_id: String,
    connection: u64,
    supports_goose_custom_notifications: bool,
    output_token_limit_reached: bool,
    output_limit: OutputTokenLimitTracker,
    tool_requests: HashMap<String, ToolRequest>,
    context_limit: Option<usize>,
    local_tokens: Option<u64>,
}

impl LiveSessionForwarder {
    async fn handle(
        &mut self,
        event: SessionLiveEvent,
    ) -> Result<(), agent_client_protocol::Error> {
        match event {
            SessionLiveEvent::ActiveRun(run_id) => {
                self.reset_for_turn();
                if run_id.is_some() {
                    return AcpConnection::send_active_run_update(
                        &self.cx,
                        &self.acp_session_id,
                        run_id.as_deref(),
                    );
                }
                // A stale idle must not land after a newer run's direct busy update on the
                // connection that started that run, so skip it only for that connection, under
                // the run-transition lock registration and finish also take. Sending is a
                // synchronous enqueue, never an await here.
                self.services
                    .runtime
                    .unless_connection_prompts(&self.goose_session_id, self.connection, || {
                        AcpConnection::send_active_run_update(&self.cx, &self.acp_session_id, None)
                    })
                    .unwrap_or(Ok(()))
            }
            SessionLiveEvent::Message(message) => self.forward_message(&message).await,
            SessionLiveEvent::McpNotification((request_id, notification)) => {
                if let Some(update) =
                    tool_notifications::tool_notification_update(request_id, notification)
                {
                    self.cx.send_notification(SessionNotification::new(
                        self.acp_session_id.clone(),
                        SessionUpdate::ToolCallUpdate(update),
                    ))?;
                }
                Ok(())
            }
            SessionLiveEvent::MessageUsage { message_id, usage } => {
                if self.supports_goose_custom_notifications {
                    self.cx.send_notification(GooseSessionNotification {
                        session_id: self.goose_session_id.clone(),
                        update: GooseSessionUpdate::MessageUsage(message_usage_update(
                            message_id, &usage,
                        )),
                    })?;
                }
                Ok(())
            }
            SessionLiveEvent::Usage => {
                self.output_limit.reset();
                if let Err(error) = self.send_usage_updates().await {
                    warn!(
                        session_id = %self.goose_session_id,
                        ?error,
                        "Failed to send background turn usage update"
                    );
                }
                Ok(())
            }
            SessionLiveEvent::HistoryReplaced => {
                self.output_limit.reset();
                self.local_tokens = None;
                if let Err(error) = self.send_usage_updates().await {
                    warn!(
                        session_id = %self.goose_session_id,
                        ?error,
                        "Failed to send post-compaction usage update"
                    );
                }
                if self.supports_goose_custom_notifications {
                    self.cx.send_notification(GooseSessionNotification {
                        session_id: self.goose_session_id.clone(),
                        update: GooseSessionUpdate::StatusMessage(StatusMessageUpdate {
                            status: StatusMessage::Notice {
                                message: "Context compacted — earlier messages archived"
                                    .to_string(),
                            },
                        }),
                    })?;
                }
                Ok(())
            }
        }
    }

    fn reset_for_turn(&mut self) {
        self.output_token_limit_reached = false;
        self.output_limit.reset();
        self.tool_requests.clear();
        self.context_limit = None;
        self.local_tokens = None;
    }

    async fn send_usage_updates(&mut self) -> Result<(), agent_client_protocol::Error> {
        send_session_usage_updates_for_connection(
            &self.cx,
            &self.services,
            self.supports_goose_custom_notifications,
            &self.acp_session_id,
            &self.goose_session_id,
            &mut self.context_limit,
            &mut self.local_tokens,
        )
        .await
        .map(|_| ())
    }

    async fn forward_message(
        &mut self,
        message: &Message,
    ) -> Result<(), agent_client_protocol::Error> {
        self.local_tokens = None;
        update_output_token_limit_reached(&mut self.output_token_limit_reached, message);

        let mut message = message.clone();
        let limit = self.output_limit.observe(&message);
        populate_output_token_limit_content(&mut message, limit);

        for content_item in &message.content {
            if let MessageContent::ToolRequest(tool_request) = content_item {
                self.tool_requests
                    .insert(tool_request.id.clone(), tool_request.clone());
            }
            self.forward_content(content_item, &message)?;
        }
        Ok(())
    }

    fn forward_content(
        &self,
        content_item: &MessageContent,
        message: &Message,
    ) -> Result<(), agent_client_protocol::Error> {
        match content_item {
            MessageContent::ToolRequest(tool_request) => {
                let initial_tool_call =
                    build_initial_tool_call_with_message_meta(tool_request, message, false);
                self.cx.send_notification(SessionNotification::new(
                    self.acp_session_id.clone(),
                    SessionUpdate::ToolCall(initial_tool_call),
                ))?;
            }
            MessageContent::ToolResponse(tool_response) => {
                let fields = tool_call_update_fields_from_response(
                    tool_response,
                    self.tool_requests.get(&tool_response.id),
                );
                let update = ToolCallUpdate::new(ToolCallId::new(tool_response.id.clone()), fields)
                    .meta(tool_response_meta(tool_response));
                self.cx.send_notification(SessionNotification::new(
                    self.acp_session_id.clone(),
                    SessionUpdate::ToolCallUpdate(update),
                ))?;
            }
            MessageContent::SystemNotification(notification) => {
                send_status_message_update(
                    &self.cx,
                    self.supports_goose_custom_notifications,
                    &self.goose_session_id,
                    notification,
                )?;
            }
            other => {
                if let Some(update) = message_content_update(other, message) {
                    self.cx.send_notification(SessionNotification::new(
                        self.acp_session_id.clone(),
                        update,
                    ))?;
                }
            }
        }
        Ok(())
    }
}

fn message_content_update(
    content_item: &MessageContent,
    message: &Message,
) -> Option<SessionUpdate> {
    let role_chunk_update = |block| match message.role {
        Role::User => SessionUpdate::UserMessageChunk(content_chunk_for_message(message, block)),
        Role::Assistant => {
            SessionUpdate::AgentMessageChunk(content_chunk_for_message(message, block))
        }
    };
    match content_item {
        MessageContent::Text(text) => Some(role_chunk_update(ContentBlock::Text(
            TextContent::new(text.text.clone()),
        ))),
        MessageContent::AgentMessage(agent) => {
            Some(SessionUpdate::UserMessageChunk(content_chunk_for_message(
                message,
                ContentBlock::Text(TextContent::new(agent.to_model_text())),
            )))
        }
        MessageContent::Thinking(thinking) => {
            Some(SessionUpdate::AgentThoughtChunk(content_chunk_for_message(
                message,
                ContentBlock::Text(TextContent::new(thinking.thinking.clone())),
            )))
        }
        MessageContent::Image(image) => {
            let mut image_content = ImageContent::new(image.data.clone(), image.mime_type.clone());
            if let Some(audience) = image.annotations.as_ref().and_then(|a| a.audience.as_ref()) {
                image_content = image_content.annotations(
                    Annotations::new().audience(
                        audience
                            .iter()
                            .map(|r| match r {
                                Role::Assistant => {
                                    agent_client_protocol::schema::v1::Role::Assistant
                                }
                                Role::User => agent_client_protocol::schema::v1::Role::User,
                            })
                            .collect::<Vec<_>>(),
                    ),
                );
            }
            Some(role_chunk_update(ContentBlock::Image(image_content)))
        }
        MessageContent::Error(error) => {
            Some(SessionUpdate::AgentMessageChunk(content_chunk_for_message(
                message,
                ContentBlock::Text(TextContent::new(error.message.clone())),
            )))
        }
        _ => None,
    }
}

async fn send_session_usage_updates_for_connection(
    cx: &ConnectionTo<Client>,
    services: &Arc<StateMachineServices>,
    supports_goose_custom_notifications: bool,
    acp_session_id: &SessionId,
    session_id: &str,
    cached_context_limit: &mut Option<usize>,
    cached_local_tokens: &mut Option<u64>,
) -> Result<(Session, usize, u64), agent_client_protocol::Error> {
    let session = services
        .session_manager
        .get_session(session_id, false)
        .await
        .internal_err_ctx("Failed to load session")?;
    let totals = services
        .session_manager
        .get_session_usage_totals(session_id)
        .await
        .unwrap_or_default();
    let context_limit = match *cached_context_limit {
        Some(limit) => limit,
        None => {
            let limit = AcpConnection::resolve_context_limit(&session, services).await?;
            *cached_context_limit = Some(limit);
            limit
        }
    };
    let use_local = session.usage_estimated || session.usage.total_tokens.unwrap_or(0) <= 0;
    let unreported_tool_tokens = if use_local {
        0
    } else {
        crate::context_mgmt::estimate_session_unreported_tool_tokens(
            &services.session_manager,
            session_id,
        )
        .await
    };
    let local_request_tokens = if use_local {
        if cached_local_tokens.is_none() {
            let estimate = services.estimate_context_tokens(session_id).await;
            cache_local_estimate(cached_local_tokens, estimate);
        }
        *cached_local_tokens
    } else {
        None
    };
    let updates = build_usage_updates(
        &session,
        &totals,
        context_limit,
        unreported_tool_tokens,
        local_request_tokens,
    );
    let used_tokens = updates.standard.used;
    if supports_goose_custom_notifications {
        cx.send_notification(updates.custom)?;
    }
    cx.send_notification(SessionNotification::new(
        acp_session_id.clone(),
        SessionUpdate::UsageUpdate(updates.standard),
    ))?;

    Ok((session, context_limit, used_tokens))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conversation::message::MessageUsage;
    use crate::providers::base::MessageStream;
    use agent_client_protocol::{ByteStreams, Client, ConnectionTo};
    use rmcp::model::{
        NumberOrString, ProgressNotificationParam, ProgressToken, ServerNotification,
    };
    use std::sync::Mutex;
    use tokio::sync::watch;

    struct MockProvider;

    #[async_trait::async_trait]
    impl Provider for MockProvider {
        fn get_name(&self) -> &str {
            "mock"
        }

        async fn get_context_limit(&self, _model: &str, _override_limit: Option<usize>) -> usize {
            4096
        }

        async fn stream(
            &self,
            _model_config: &oi_kit_providers::model::ModelConfig,
            _system: &str,
            _messages: &[Message],
            _tools: &[rmcp::model::Tool],
        ) -> Result<MessageStream, ProviderError> {
            Ok(Box::pin(futures::stream::empty()))
        }
    }

    async fn forward(
        supports_custom: bool,
        expected: (usize, usize),
        events: Vec<SessionLiveEvent>,
    ) -> (String, Vec<serde_json::Value>, Vec<serde_json::Value>) {
        let root = tempfile::tempdir().unwrap();
        let services = StateMachineServices::with_config(super::super::acp_services_config(
            Arc::new(SessionManager::new(root.path().to_path_buf())),
            root.path().to_path_buf(),
            true,
            GoosePlatform::GooseCli,
        ));
        let session = services
            .session_manager
            .create_session(
                root.path().to_path_buf(),
                "live session".into(),
                SessionType::Acp,
                GooseMode::Auto,
            )
            .await
            .unwrap();
        services
            .providers
            .set_provider(&session.id, Arc::new(MockProvider))
            .await;
        services
            .session_manager
            .update_model_config_and_extension_data(
                &session.id,
                Some("mock"),
                &oi_kit_providers::model::ModelConfig::new("mock-model"),
                |_| {},
            )
            .await
            .unwrap();
        let goose_session_id = session.id.clone();
        let (client_read, server_write) = tokio::io::duplex(64 * 1024);
        let (server_read, client_write) = tokio::io::duplex(64 * 1024);
        let sessions = Arc::new(Mutex::new(Vec::new()));
        let customs = Arc::new(Mutex::new(Vec::new()));
        let (session_count_tx, session_count_rx) = watch::channel(0usize);
        let (custom_count_tx, custom_count_rx) = watch::channel(0usize);
        let client_sessions = Arc::clone(&sessions);
        let client_customs = Arc::clone(&customs);
        let client = tokio::spawn(async move {
            Client
                .builder()
                .on_receive_notification(
                    async move |notification: SessionNotification, _cx| {
                        let value = serde_json::to_value(notification).unwrap();
                        let count = {
                            let mut sessions = client_sessions.lock().unwrap();
                            sessions.push(value);
                            sessions.len()
                        };
                        session_count_tx.send(count).ok();
                        Ok(())
                    },
                    agent_client_protocol::on_receive_notification!(),
                )
                .on_receive_notification(
                    async move |notification: GooseSessionNotification, _cx| {
                        let value = serde_json::to_value(notification).unwrap();
                        let count = {
                            let mut customs = client_customs.lock().unwrap();
                            customs.push(value);
                            customs.len()
                        };
                        custom_count_tx.send(count).ok();
                        Ok(())
                    },
                    agent_client_protocol::on_receive_notification!(),
                )
                .connect_to(ByteStreams::new(
                    client_write.compat_write(),
                    client_read.compat(),
                ))
                .await
        });
        let services_for_forwarder = Arc::clone(&services);
        let goose_session_for_forwarder = goose_session_id.clone();
        SacpAgent
            .builder()
            .name("live-session-test")
            .connect_with(
                ByteStreams::new(server_write.compat_write(), server_read.compat()),
                async move |cx: ConnectionTo<Client>| {
                    let mut forwarder = LiveSessionForwarder {
                        cx,
                        services: services_for_forwarder,
                        acp_session_id: SessionId::new("acp-live".to_string()),
                        goose_session_id: goose_session_for_forwarder,
                        connection: 0,
                        supports_goose_custom_notifications: supports_custom,
                        output_token_limit_reached: false,
                        output_limit: OutputTokenLimitTracker::default(),
                        tool_requests: HashMap::new(),
                        context_limit: None,
                        local_tokens: None,
                    };
                    for event in events {
                        forwarder.handle(event).await?;
                    }
                    let mut session_count_rx = session_count_rx;
                    let mut custom_count_rx = custom_count_rx;
                    let wait = tokio::time::timeout(std::time::Duration::from_secs(5), async {
                        while *session_count_rx.borrow() < expected.0 {
                            session_count_rx.changed().await.unwrap();
                        }
                        while *custom_count_rx.borrow() < expected.1 {
                            custom_count_rx.changed().await.unwrap();
                        }
                    })
                    .await;
                    if wait.is_err() {
                        panic!(
                            "timed out waiting for notifications: expected {:?}, got ({}, {})",
                            expected,
                            *session_count_rx.borrow(),
                            *custom_count_rx.borrow()
                        );
                    }
                    Ok(())
                },
            )
            .await
            .unwrap();
        client.await.unwrap().unwrap();
        let sessions = sessions.lock().unwrap().clone();
        let customs = customs.lock().unwrap().clone();
        (goose_session_id, sessions, customs)
    }

    #[tokio::test]
    async fn forwards_active_run_metadata() {
        let (_, sessions, _) = forward(
            false,
            (2, 0),
            vec![
                SessionLiveEvent::ActiveRun(Some("run-1".into())),
                SessionLiveEvent::ActiveRun(None),
            ],
        )
        .await;
        assert_eq!(sessions.len(), 2);
        assert_eq!(sessions[0]["sessionId"], "acp-live");
        assert_eq!(
            sessions[0]["update"]["sessionUpdate"],
            "session_info_update"
        );
        assert_eq!(
            sessions[0]["update"]["_meta"]["goose"]["activeRunId"],
            "run-1"
        );
        assert_eq!(
            sessions[1]["update"]["_meta"]["goose"]["activeRunId"],
            serde_json::Value::Null
        );
    }

    #[tokio::test]
    async fn forwards_message_chunks_tool_calls_and_responses() {
        let message = Arc::new(
            Message::assistant()
                .with_id("msg-1")
                .with_text("hello")
                .with_tool_request(
                    "call-1",
                    Ok(rmcp::model::CallToolRequestParams::new("developer__shell")),
                ),
        );
        let response = Arc::new(
            Message::user()
                .with_id("msg-2")
                .with_tool_response("call-1", Ok(rmcp::model::CallToolResult::success(vec![]))),
        );
        let (_, sessions, _) = forward(
            false,
            (3, 0),
            vec![
                SessionLiveEvent::Message(message),
                SessionLiveEvent::Message(response),
            ],
        )
        .await;
        assert_eq!(sessions.len(), 3);
        let chunk = &sessions[0]["update"];
        assert_eq!(chunk["sessionUpdate"], "agent_message_chunk");
        assert_eq!(chunk["content"]["text"], "hello");
        assert_eq!(chunk["messageId"], "msg-1");
        assert_eq!(chunk["_meta"]["goose"]["messageId"], "msg-1");
        let call = &sessions[1]["update"];
        assert_eq!(call["sessionUpdate"], "tool_call");
        assert_eq!(call["toolCallId"], "call-1");
        assert_eq!(call["_meta"]["goose"]["messageId"], "msg-1");
        let update = &sessions[2]["update"];
        assert_eq!(update["sessionUpdate"], "tool_call_update");
        assert_eq!(update["toolCallId"], "call-1");
        assert_eq!(update["status"], "completed");
    }

    #[tokio::test]
    async fn message_usage_requires_custom_notification_support() {
        let event = || SessionLiveEvent::MessageUsage {
            message_id: Some("msg-1".into()),
            usage: MessageUsage {
                input_tokens: Some(10),
                output_tokens: Some(5),
                ..Default::default()
            },
        };
        let (_, sessions, customs) = forward(true, (0, 1), vec![event()]).await;
        assert!(sessions.is_empty());
        assert_eq!(customs.len(), 1);
        assert_eq!(customs[0]["update"]["sessionUpdate"], "message_usage");
        assert_eq!(customs[0]["update"]["messageId"], "msg-1");
        assert_eq!(customs[0]["update"]["usage"]["inputTokens"], 10);
        assert_eq!(customs[0]["update"]["usage"]["outputTokens"], 5);
        let (_, sessions, customs) = forward(
            false,
            (1, 0),
            vec![event(), SessionLiveEvent::ActiveRun(None)],
        )
        .await;
        assert_eq!(sessions.len(), 1);
        assert!(customs.is_empty());
    }

    #[tokio::test]
    async fn usage_and_history_replaced_emit_usage_updates_and_notice() {
        let (goose_id, sessions, customs) =
            forward(true, (1, 1), vec![SessionLiveEvent::Usage]).await;
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0]["sessionId"], "acp-live");
        assert_eq!(sessions[0]["update"]["sessionUpdate"], "usage_update");
        assert!(sessions[0]["update"]["used"].as_u64().unwrap() > 0);
        assert_eq!(sessions[0]["update"]["size"], 4096);
        assert_eq!(customs.len(), 1);
        assert_eq!(customs[0]["sessionId"], goose_id);
        assert_eq!(customs[0]["update"]["sessionUpdate"], "usage_update");
        assert_eq!(customs[0]["update"]["contextLimit"], 4096);
        let (_, sessions, customs) =
            forward(true, (1, 2), vec![SessionLiveEvent::HistoryReplaced]).await;
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0]["update"]["sessionUpdate"], "usage_update");
        assert_eq!(sessions[0]["update"]["size"], 4096);
        assert_eq!(customs.len(), 2);
        assert_eq!(customs[0]["update"]["sessionUpdate"], "usage_update");
        assert_eq!(customs[1]["update"]["sessionUpdate"], "status_message");
        assert_eq!(customs[1]["update"]["status"]["type"], "notice");
        assert_eq!(
            customs[1]["update"]["status"]["message"],
            "Context compacted — earlier messages archived"
        );
        let (_, sessions, customs) = forward(
            false,
            (2, 0),
            vec![
                SessionLiveEvent::HistoryReplaced,
                SessionLiveEvent::ActiveRun(None),
            ],
        )
        .await;
        assert_eq!(sessions.len(), 2);
        assert_eq!(sessions[0]["update"]["sessionUpdate"], "usage_update");
        assert!(customs.is_empty());
    }

    #[tokio::test]
    async fn mcp_notifications_forward_tool_call_updates() {
        let notification =
            ServerNotification::ProgressNotification(rmcp::model::Notification::new(
                ProgressNotificationParam::new(
                    ProgressToken(NumberOrString::String(Arc::from("scan-repo"))),
                    3.0,
                )
                .with_total(10.0)
                .with_message("Scanned 3 of 10 directories"),
            ));
        let (_, sessions, _) = forward(
            false,
            (1, 0),
            vec![SessionLiveEvent::McpNotification((
                "call-1".into(),
                notification,
            ))],
        )
        .await;
        assert_eq!(sessions.len(), 1);
        let update = &sessions[0]["update"];
        assert_eq!(update["sessionUpdate"], "tool_call_update");
        assert_eq!(update["toolCallId"], "call-1");
        assert_eq!(update["status"], "in_progress");
        assert_eq!(update["_meta"]["toolNotification"]["type"], "progress");
        assert_eq!(
            update["_meta"]["toolNotification"]["params"]["progressToken"],
            "scan-repo"
        );
    }
}
