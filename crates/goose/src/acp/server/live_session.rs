use super::*;
use crate::agents::SessionLiveEvent;

pub(super) fn spawn_live_session_forwarder(
    cx: ConnectionTo<Client>,
    services: Arc<StateMachineServices>,
    acp_session_id: SessionId,
    goose_session_id: String,
    supports_goose_custom_notifications: bool,
) -> mpsc::UnboundedSender<SessionLiveEvent> {
    let (tx, mut rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        let mut forwarder = LiveSessionForwarder {
            cx,
            services,
            acp_session_id,
            goose_session_id,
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
                AcpConnection::send_active_run_update(
                    &self.cx,
                    &self.acp_session_id,
                    run_id.as_deref(),
                )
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
                // Label enrichment needs a requesting client; use the default title.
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
            // ActionRequired is answered by the background turn itself.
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
