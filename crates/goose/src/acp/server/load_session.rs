use super::message_meta::{
    content_chunk_for_message, merge_message_meta, populate_output_token_limit_content,
};
use super::tool_calls::conversion::{
    build_initial_tool_call_with_message_meta, tool_call_update_fields_from_response,
    tool_response_meta,
};
use super::tool_calls::enrichment::tool_chain_summary;
use super::*;
use crate::output_token_limit::OutputTokenLimit;
use agent_client_protocol::schema::v1::ToolCall;

fn replay_audience_annotations(audience: &[Role]) -> Annotations {
    Annotations::new().audience(
        audience
            .iter()
            .map(|role| match role {
                Role::Assistant => agent_client_protocol::schema::v1::Role::Assistant,
                Role::User => agent_client_protocol::schema::v1::Role::User,
            })
            .collect::<Vec<_>>(),
    )
}

fn messages_for_acp_replay(conversation: &Conversation) -> Vec<Message> {
    messages_for_acp_replay_messages(conversation.messages())
}

pub(super) fn messages_for_acp_replay_messages(messages: &[Message]) -> Vec<Message> {
    let mut output_limit = OutputTokenLimitTracker::default();
    messages
        .iter()
        .filter_map(|message| {
            let limit = output_limit.observe(message);
            if !message.is_user_visible() {
                return None;
            }
            let mut message = message.user_visible_content();
            populate_output_token_limit_content(&mut message, limit);
            add_redacted_limit_fallback(&mut message);
            message_produces_replay_output(&message).then_some(message)
        })
        .collect()
}

pub(super) fn message_produces_replay_output(message: &Message) -> bool {
    (message.metadata.usage.is_some() && !message.content.is_empty())
        || message.content.iter().any(|content| {
            matches!(
                content,
                MessageContent::Text(_)
                    | MessageContent::Image(_)
                    | MessageContent::ToolRequest(_)
                    | MessageContent::ToolResponse(_)
                    | MessageContent::Thinking(_)
                    | MessageContent::Error(_)
                    | MessageContent::AgentMessage(_)
            )
        })
        || (message.role == Role::Assistant
            && message.metadata.output_token_limit_reached
            && (message.content.is_empty()
                || message.content.iter().any(|content| {
                    matches!(
                        content,
                        MessageContent::RedactedThinking(thinking) if !thinking.data.is_empty()
                    )
                })))
}

fn add_redacted_limit_fallback(message: &mut Message) {
    let redacted_limit = message.role == Role::Assistant
        && message.metadata.output_token_limit_reached
        && !message.content.is_empty()
        && message
            .content
            .iter()
            .all(|content| matches!(content, MessageContent::RedactedThinking(_)));
    if redacted_limit {
        let mut fallback = Message::assistant();
        populate_output_token_limit_content(&mut fallback, Some(OutputTokenLimit::Partial));
        message.content.extend(fallback.content);
    }
}

fn resumed_turn_footer_notification(
    acp_session_id: &SessionId,
    stream_result: &Result<AgentStreamOutcome, agent_client_protocol::Error>,
    usage_result: &Result<(Session, usize, u64), agent_client_protocol::Error>,
) -> Option<SessionNotification> {
    let outcome = stream_result.as_ref().ok()?;
    let (_, context_limit, used_tokens) = usage_result.as_ref().ok()?;
    context_footer_notification_for_outcome(acp_session_id, outcome, *used_tokens, *context_limit)
}

enum ReplaySink<'a> {
    Client {
        cx: &'a ConnectionTo<Client>,
        supports_goose_custom_notifications: bool,
    },
    Collect {
        notifications: &'a mut Vec<serde_json::Value>,
    },
}

impl ReplaySink<'_> {
    fn supports_goose(&self) -> bool {
        matches!(
            self,
            Self::Collect { .. }
                | Self::Client {
                    supports_goose_custom_notifications: true,
                    ..
                }
        )
    }

    fn send_session(
        &mut self,
        notification: SessionNotification,
    ) -> std::result::Result<(), agent_client_protocol::Error> {
        match self {
            Self::Client { cx, .. } => cx.send_notification(notification),
            Self::Collect { notifications } => {
                notifications.push(serde_json::to_value(&notification).map_err(|error| {
                    agent_client_protocol::Error::internal_error().data(error.to_string())
                })?);
                Ok(())
            }
        }
    }

    fn send_goose(
        &mut self,
        notification: GooseSessionNotification,
    ) -> std::result::Result<(), agent_client_protocol::Error> {
        match self {
            Self::Client {
                cx,
                supports_goose_custom_notifications: true,
            } => cx.send_notification(notification),
            Self::Collect { notifications } => {
                notifications.push(serde_json::to_value(&notification).map_err(|error| {
                    agent_client_protocol::Error::internal_error().data(error.to_string())
                })?);
                Ok(())
            }
            _ => Ok(()),
        }
    }
}

fn send_replay_content_chunk(
    sink: &mut ReplaySink,
    session_id: &SessionId,
    message: &Message,
    content: ContentBlock,
) -> std::result::Result<(), agent_client_protocol::Error> {
    let chunk = content_chunk_for_message(message, content);
    let update = match message.role {
        Role::User => SessionUpdate::UserMessageChunk(chunk),
        Role::Assistant => SessionUpdate::AgentMessageChunk(chunk),
    };
    sink.send_session(SessionNotification::new(session_id.clone(), update))
}

fn build_replayed_tool_call(
    tool_request: &ToolRequest,
    message: &Message,
    client_requests_tool_call_label_enrichment: bool,
) -> ToolCall {
    let mut tool_call = build_initial_tool_call_with_message_meta(
        tool_request,
        message,
        client_requests_tool_call_label_enrichment,
    );

    if !client_requests_tool_call_label_enrichment {
        return tool_call;
    }

    let Some(chain_summary) = tool_request.generated_chain_summary() else {
        return tool_call;
    };
    let goose_meta = tool_call
        .meta
        .get_or_insert_default()
        .entry("goose".to_string())
        .or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()));
    if !goose_meta.is_object() {
        *goose_meta = serde_json::Value::Object(serde_json::Map::new());
    }
    goose_meta
        .as_object_mut()
        .expect("goose metadata was initialized as an object")
        .extend([tool_chain_summary(&chain_summary)]);

    tool_call
}

/// Where to start replaying so that at most roughly `tail` trailing messages
/// are sent without splitting a turn: walk backwards from `len - tail` to the
/// nearest turn boundary (a visible user message that is not a tool response),
/// so tool request/response pairs are never separated. Returns 0 (full
/// replay) when the history is short enough or no boundary exists.
const MAX_REPLAY_TAIL: usize = 2_000;
const MAX_REPLAY_SCAN_MESSAGES: usize = MAX_REPLAY_TAIL * 2 + 64;

fn has_earlier_history(exhausted: bool, replayed_from: usize) -> bool {
    !exhausted || replayed_from > 0
}

struct TailWindow {
    messages: Vec<Message>,
    exhausted: bool,
    capped: bool,
}

async fn load_recent_messages_for_tail(
    session_manager: &SessionManager,
    session_id: &str,
    tail: usize,
    max_messages: usize,
) -> Result<TailWindow, agent_client_protocol::Error> {
    let mut limit = (tail.saturating_mul(4).saturating_add(64)).min(max_messages);
    let mut before = None;
    let mut messages = Vec::new();
    loop {
        let (older, exhausted, cursor) = session_manager
            .get_recent_messages(session_id, limit, before)
            .await
            .internal_err_ctx("Failed to load recent session messages")?;
        let mut combined = older;
        combined.extend(messages);
        messages = combined;
        let replay = messages_for_acp_replay_messages(&messages);
        if tail_window_is_complete(&replay, tail, exhausted) {
            return Ok(TailWindow {
                messages,
                exhausted,
                capped: false,
            });
        }
        if messages.len() >= max_messages {
            // The scan cap was reached without a turn boundary. Replaying from the
            // middle of a turn could orphan tool responses, so leave the window empty
            // and let the client use full history instead.
            return Ok(TailWindow {
                messages: Vec::new(),
                exhausted: false,
                capped: true,
            });
        }
        let Some(cursor) = cursor else {
            return Ok(TailWindow {
                messages,
                exhausted,
                capped: false,
            });
        };
        before = Some(cursor);
        limit = limit
            .saturating_mul(2)
            .min(max_messages.saturating_sub(messages.len()));
    }
}

const DEFAULT_REPLAY_PAGE: usize = 400;

struct EarlierPage {
    messages: Vec<Message>,
    has_earlier: bool,
}

fn replay_page_starts_at_turn(messages: &[Message], limit: usize, exhausted: bool) -> bool {
    if exhausted {
        return true;
    }
    if messages.len() <= limit {
        return false;
    }
    replay_start_index(messages, limit) > 0
        || messages
            .first()
            .is_some_and(|message| message.role == Role::User && !message.is_tool_response())
}

async fn load_earlier_replay_page(
    session_manager: &SessionManager,
    session_id: &str,
    mut before: (i64, i64),
    limit: usize,
) -> Result<EarlierPage, agent_client_protocol::Error> {
    let max_scan = limit
        .saturating_mul(8)
        .saturating_add(256)
        .min(MAX_REPLAY_SCAN_MESSAGES)
        .max(limit);
    let mut raw_messages = Vec::new();
    let mut exhausted = false;
    loop {
        let remaining = max_scan.saturating_sub(raw_messages.len());
        if remaining == 0 {
            break;
        }
        let batch = (limit.saturating_mul(2).saturating_add(64)).min(remaining);
        let (older, exhausted_now, cursor) = session_manager
            .get_recent_messages(session_id, batch, Some(before))
            .await
            .internal_err_ctx("Failed to load earlier session messages")?;
        let mut combined = older;
        combined.extend(raw_messages);
        raw_messages = combined;
        exhausted = exhausted_now;
        let replay = messages_for_acp_replay_messages(&raw_messages);
        if replay_page_starts_at_turn(&replay, limit, exhausted) {
            break;
        }
        let Some(cursor) = cursor else {
            exhausted = true;
            break;
        };
        before = cursor;
    }
    let replay = messages_for_acp_replay_messages(&raw_messages);
    if !exhausted && !replay_page_starts_at_turn(&replay, limit, false) {
        return Ok(EarlierPage {
            messages: Vec::new(),
            has_earlier: true,
        });
    }
    let start = if replay.len() > limit {
        replay_start_index(&replay, limit)
    } else {
        0
    };
    Ok(EarlierPage {
        messages: replay[start..].to_vec(),
        has_earlier: start > 0 || !exhausted,
    })
}

async fn confirmation_state(
    session_manager: &SessionManager,
    session_id: &str,
    session: &Session,
    capped: bool,
) -> Result<(Vec<ToolConfirmationRequest>, bool), agent_client_protocol::Error> {
    let full_session;
    let conversation = if capped {
        full_session = session_manager
            .get_session(session_id, true)
            .await
            .internal_err_ctx("Failed to load session conversation for pending confirmations")?;
        full_session.conversation.as_ref()
    } else {
        session.conversation.as_ref()
    };
    let pending = conversation
        .map(pending_tool_confirmations)
        .unwrap_or_default();
    let awaiting =
        !pending.is_empty() || conversation.is_some_and(has_unapplied_tool_confirmation_response);
    Ok((pending, awaiting))
}

fn tail_window_is_complete(replay: &[Message], tail: usize, exhausted: bool) -> bool {
    exhausted
        || (replay.len() > tail
            && replay[..=replay.len() - tail]
                .iter()
                .any(|message| message.role == Role::User && !message.is_tool_response()))
}

fn replay_start_index(messages: &[Message], tail: usize) -> usize {
    if tail == 0 || messages.len() <= tail {
        return 0;
    }
    let candidate = messages.len() - tail;
    messages[..=candidate]
        .iter()
        .rposition(|message| message.role == Role::User && !message.is_tool_response())
        .unwrap_or(0)
}

fn replay_tail_from_meta(meta: Option<&Meta>) -> Option<usize> {
    meta.and_then(|m| m.get("replayTail"))
        .and_then(|v| v.as_u64())
        .map(|v| v.min(MAX_REPLAY_TAIL as u64) as usize)
}

fn latest_inference_conversation(message: Option<Message>) -> Option<Conversation> {
    message.map(|message| Conversation::new_unvalidated(vec![message]))
}

fn replay_messages(
    sink: &mut ReplaySink,
    session_id: &SessionId,
    messages: &[Message],
    client_requests_tool_call_label_enrichment: bool,
) -> Result<(), agent_client_protocol::Error> {
    let mut replay_tool_requests = HashMap::new();

    for message in messages {
        for content_item in &message.content {
            match content_item {
                MessageContent::Text(text) => {
                    let mut tc = TextContent::new(text.text.clone());
                    if let Some(audience) =
                        text.annotations.as_ref().and_then(|a| a.audience.as_ref())
                    {
                        tc = tc.annotations(replay_audience_annotations(audience));
                    }
                    send_replay_content_chunk(sink, session_id, message, ContentBlock::Text(tc))?;
                }
                MessageContent::Image(image) => {
                    let mut image_content =
                        ImageContent::new(image.data.clone(), image.mime_type.clone());
                    if let Some(audience) =
                        image.annotations.as_ref().and_then(|a| a.audience.as_ref())
                    {
                        image_content =
                            image_content.annotations(replay_audience_annotations(audience));
                    }
                    send_replay_content_chunk(
                        sink,
                        session_id,
                        message,
                        ContentBlock::Image(image_content),
                    )?;
                }
                MessageContent::ToolRequest(tool_request) => {
                    replay_tool_requests.insert(tool_request.id.clone(), tool_request.clone());

                    let tool_call = build_replayed_tool_call(
                        tool_request,
                        message,
                        client_requests_tool_call_label_enrichment,
                    );
                    sink.send_session(SessionNotification::new(
                        session_id.clone(),
                        SessionUpdate::ToolCall(tool_call),
                    ))?;
                }
                MessageContent::ToolResponse(tool_response) => {
                    let fields = tool_call_update_fields_from_response(
                        tool_response,
                        replay_tool_requests.get(&tool_response.id),
                    );
                    let meta = tool_response_meta(tool_response).unwrap_or_default();

                    let update =
                        ToolCallUpdate::new(ToolCallId::new(tool_response.id.clone()), fields)
                            .meta(merge_message_meta(meta, message));
                    sink.send_session(SessionNotification::new(
                        session_id.clone(),
                        SessionUpdate::ToolCallUpdate(update),
                    ))?;
                }
                MessageContent::Thinking(thinking) => {
                    sink.send_session(SessionNotification::new(
                        session_id.clone(),
                        SessionUpdate::AgentThoughtChunk(content_chunk_for_message(
                            message,
                            ContentBlock::Text(TextContent::new(thinking.thinking.clone())),
                        )),
                    ))?;
                }
                MessageContent::Error(error) => {
                    send_replay_content_chunk(
                        sink,
                        session_id,
                        message,
                        ContentBlock::Text(TextContent::new(error.message.clone())),
                    )?;
                }
                MessageContent::AgentMessage(agent) => {
                    send_replay_content_chunk(
                        sink,
                        session_id,
                        message,
                        ContentBlock::Text(TextContent::new(agent.to_model_text())),
                    )?;
                }
                MessageContent::SystemNotification(_) => {}
                _ => {}
            }
        }

        if sink.supports_goose() {
            if let Some(usage) = &message.metadata.usage {
                sink.send_goose(GooseSessionNotification {
                    session_id: session_id.0.to_string(),
                    update: GooseSessionUpdate::MessageUsage(message_usage_update(
                        message.id.clone(),
                        usage,
                    )),
                })?;
            }
        }
    }

    Ok(())
}

pub(super) fn collect_replay_notifications(
    session_id: &SessionId,
    messages: &[Message],
    client_requests_tool_call_label_enrichment: bool,
) -> Result<Vec<serde_json::Value>, agent_client_protocol::Error> {
    let mut notifications = Vec::new();
    {
        let mut sink = ReplaySink::Collect {
            notifications: &mut notifications,
        };
        replay_messages(
            &mut sink,
            session_id,
            messages,
            client_requests_tool_call_label_enrichment,
        )?;
    }
    Ok(notifications)
}

fn replay_conversation_to_client(
    cx: &ConnectionTo<Client>,
    session: &Session,
    supports_goose_custom_notifications: bool,
    client_requests_tool_call_label_enrichment: bool,
    replay_tail: Option<usize>,
) -> Result<usize, agent_client_protocol::Error> {
    let session_id = SessionId::new(session.id.clone());
    let messages = session
        .conversation
        .as_ref()
        .map(messages_for_acp_replay)
        .unwrap_or_default();
    let skipped = replay_tail
        .map(|tail| replay_start_index(&messages, tail))
        .unwrap_or(0);
    let mut sink = ReplaySink::Client {
        cx,
        supports_goose_custom_notifications,
    };
    replay_messages(
        &mut sink,
        &session_id,
        &messages[skipped..],
        client_requests_tool_call_label_enrichment,
    )?;

    Ok(skipped)
}

impl AcpConnection {
    fn resend_pending_tool_permissions(
        &self,
        cx: &ConnectionTo<Client>,
        session_id: &str,
        requests: &[ToolConfirmationRequest],
        cancel_token: Option<CancellationToken>,
    ) -> Result<(), agent_client_protocol::Error> {
        let acp_session_id = SessionId::new(session_id.to_string());
        for request in requests {
            self.handle_tool_permission_request(
                cx,
                &acp_session_id,
                PendingToolPermission {
                    request_id: request.id.clone(),
                    tool_name: request.tool_name.clone(),
                    arguments: request.arguments.clone(),
                    prompt: request.prompt.clone(),
                },
                SessionTarget {
                    session_id: session_id.to_string(),
                    cancel_token: cancel_token.clone(),
                },
            )?;
        }

        Ok(())
    }

    async fn start_resumed_state_machine_turn(
        self: &Arc<Self>,
        cx: &ConnectionTo<Client>,
        session_id: &str,
        requests: &[ToolConfirmationRequest],
    ) -> Result<(), agent_client_protocol::Error> {
        let run_id = format!("resume_{}", Uuid::new_v4());
        let cancel_token = CancellationToken::new();
        self.start_active_run(session_id, run_id.clone(), cancel_token.clone())
            .await?;

        let acp_session_id = SessionId::new(session_id.to_string());
        if let Err(error) = Self::send_active_run_update(cx, &acp_session_id, Some(&run_id)) {
            self.clear_active_run(session_id, &run_id).await;
            return Err(error);
        }

        let session_config = SessionConfig {
            id: session_id.to_string(),
            schedule_id: None,
            max_turns: None,
        };
        let stream = match self
            .services
            .resume_turn(session_config, cancel_token.clone())
            .await
        {
            Ok(Some(stream)) => stream,
            Ok(None) => {
                self.clear_active_run(session_id, &run_id).await;
                Self::send_active_run_update(cx, &acp_session_id, None)?;
                return Ok(());
            }
            Err(error) => {
                self.clear_active_run(session_id, &run_id).await;
                let _ = Self::send_active_run_update(cx, &acp_session_id, None);
                return Err(agent_client_protocol::Error::internal_error().data(format!(
                    "Failed to resume pending tool confirmation: {error}"
                )));
            }
        };

        let server = Arc::clone(self);
        let task_cx = cx.clone();
        let task_session_id = session_id.to_string();
        let task_run_id = run_id.clone();
        let task_cancel_token = cancel_token.clone();
        let task_acp_session_id = acp_session_id.clone();
        if let Err(error) = cx.spawn(async move {
            let _run_guard = ActiveRunDropGuard {
                services: Arc::clone(&server.services),
                session_id: task_session_id.clone(),
                run_id: task_run_id.clone(),
                cancel_token: task_cancel_token.clone(),
            };
            let result = server
                .forward_agent_stream(
                    &task_cx,
                    &task_acp_session_id,
                    &task_session_id,
                    &task_cancel_token,
                    stream,
                    None,
                )
                .await;
            let usage_result = server
                .send_session_usage_updates(
                    &task_cx,
                    &task_acp_session_id,
                    &task_session_id,
                    &mut None,
                    &mut None,
                )
                .await;
            if let Err(error) = &usage_result {
                warn!(
                    session_id = task_session_id,
                    ?error,
                    "Failed to update usage after resumed ACP turn"
                );
            }
            server
                .clear_active_run(&task_session_id, &task_run_id)
                .await;
            if let Err(error) = Self::send_active_run_update(&task_cx, &task_acp_session_id, None) {
                warn!(
                    session_id = task_session_id,
                    ?error,
                    "Failed to clear resumed ACP run status"
                );
            }
            if let Some(notification) =
                resumed_turn_footer_notification(&task_acp_session_id, &result, &usage_result)
            {
                if let Err(error) = task_cx.send_notification(notification) {
                    warn!(
                        session_id = task_session_id,
                        ?error,
                        "Failed to send context footer after resumed ACP turn"
                    );
                }
            }
            if let Err(error) = result {
                warn!(
                    session_id = task_session_id,
                    ?error,
                    "Resumed ACP state-machine turn failed"
                );
            }
            Ok(())
        }) {
            cancel_token.cancel();
            self.clear_active_run(session_id, &run_id).await;
            let _ = Self::send_active_run_update(cx, &SessionId::new(session_id), None);
            return Err(error);
        }

        if let Err(error) = self.resend_pending_tool_permissions(
            cx,
            session_id,
            requests,
            Some(cancel_token.clone()),
        ) {
            cancel_token.cancel();
            self.clear_active_run(session_id, &run_id).await;
            let _ = Self::send_active_run_update(cx, &acp_session_id, None);
            return Err(error);
        }

        Ok(())
    }

    pub(super) async fn on_load_earlier_messages(
        &self,
        _cx: &ConnectionTo<Client>,
        request: LoadEarlierMessagesRequest,
    ) -> Result<LoadEarlierMessagesResponse, agent_client_protocol::Error> {
        let limit = request
            .limit
            .map(|value| value as usize)
            .unwrap_or(DEFAULT_REPLAY_PAGE)
            .clamp(1, MAX_REPLAY_TAIL);
        let Some(before) = self
            .services
            .session_manager
            .get_message_cursor(&request.session_id, &request.before_message_id)
            .await
            .internal_err_ctx("Failed to resolve session message cursor")?
        else {
            return Ok(LoadEarlierMessagesResponse {
                notifications: Vec::new(),
                has_earlier: false,
                earliest_cursor: None,
            });
        };
        let page = load_earlier_replay_page(
            &self.services.session_manager,
            &request.session_id,
            before,
            limit,
        )
        .await?;
        let session_id = SessionId::new(request.session_id);
        let notifications = collect_replay_notifications(
            &session_id,
            &page.messages,
            self.requests_tool_call_label_enrichment(),
        )?;
        let earliest_cursor = page.messages.first().and_then(|message| message.id.clone());
        Ok(LoadEarlierMessagesResponse {
            notifications,
            has_earlier: page.has_earlier,
            earliest_cursor,
        })
    }

    pub(super) async fn handle_load_session(
        self: &Arc<Self>,
        cx: &ConnectionTo<Client>,
        args: LoadSessionRequest,
    ) -> Result<LoadSessionResponse, agent_client_protocol::Error> {
        debug!(?args, "load session request");

        let session_id_str = args.session_id.0.to_string();
        let replay_tail = replay_tail_from_meta(args.meta.as_ref()).filter(|&tail| tail > 0);
        let include_messages = replay_tail.is_none();

        let mut session = self
            .services
            .session_manager
            .get_session(&session_id_str, include_messages)
            .await
            .map_err(|_| {
                agent_client_protocol::Error::resource_not_found(Some(session_id_str.clone()))
                    .data(format!("Session not found: {}", session_id_str))
            })?;

        let cwd = effective_session_cwd(self.session_cwd.as_deref(), &args.cwd);
        validate_absolute_cwd(&cwd)?;

        session = self
            .prepare_session_for_activation(session, cwd, args.mcp_servers, include_messages)
            .await?;

        let mut resume_conversation = None;
        let mut replay_exhausted = true;
        let mut tail_capped = false;
        if let Some(tail) = replay_tail {
            let window = load_recent_messages_for_tail(
                &self.services.session_manager,
                &session_id_str,
                tail,
                MAX_REPLAY_SCAN_MESSAGES,
            )
            .await?;
            replay_exhausted = window.exhausted;
            tail_capped = window.capped;
            session.conversation = Some(Conversation::new_unvalidated(window.messages));
            let latest = self
                .services
                .session_manager
                .get_latest_inference_message(&session_id_str)
                .await
                .internal_err_ctx("Failed to load latest session inference metadata")?;
            resume_conversation = latest_inference_conversation(latest);
        }
        let replayed_from = replay_conversation_to_client(
            cx,
            &session,
            self.supports_goose_custom_notifications(),
            self.requests_tool_call_label_enrichment(),
            replay_tail,
        )?;
        let has_earlier =
            replay_tail.is_some() && has_earlier_history(replay_exhausted, replayed_from);
        let earliest_cursor = if has_earlier {
            session.conversation.as_ref().and_then(|conversation| {
                messages_for_acp_replay(conversation)
                    .get(replayed_from)
                    .and_then(|message| message.id.clone())
            })
        } else {
            None
        };
        let (pending_confirmations, awaiting_confirmation) = confirmation_state(
            &self.services.session_manager,
            &session_id_str,
            &session,
            tail_capped,
        )
        .await?;
        let extension_results = self.prepare_acp_session(cx, &session).await?;
        self.register_acp_session(session_id_str.clone()).await;
        let provider = self
            .services
            .provider(&session.id)
            .await
            .internal_err_ctx("Failed to get provider while loading ACP session")?;
        let model_name = effective_agent_model_name(&self.services, &session.id).await;
        let conversation = if replay_tail.is_some() {
            resume_conversation.as_ref()
        } else {
            session.conversation.as_ref()
        };
        resume_saved_provider_session(&provider, conversation, &model_name).await;
        session = self
            .services
            .session_manager
            .get_session(&session_id_str, false)
            .await
            .internal_err_ctx("Failed to reload session")?;

        let (mode_state, config_options) = build_session_setup_config(
            &self.provider_inventory,
            &session,
            &agent_thinking_effort_support(&self.services, &session.id).await,
        )
        .await?;

        let mut response = LoadSessionResponse::new().modes(mode_state);
        if let Some(co) = config_options {
            response = response.config_options(co);
        }

        let is_subagent = session.session_type == SessionType::SubAgent;
        let already_running = self.runs().agent_run_id(&session_id_str).is_some();
        if awaiting_confirmation && !is_subagent && !already_running {
            self.start_resumed_state_machine_turn(cx, &session_id_str, &pending_confirmations)
                .await?;
        }

        let active_run_id = self.runs().agent_run_id(&session_id_str);
        let mut meta = session_response_meta(&session, &extension_results);
        meta.insert(
            "hasEarlier".to_string(),
            serde_json::Value::Bool(has_earlier),
        );
        if let Some(cursor) = earliest_cursor {
            meta.insert(
                "earliestCursor".to_string(),
                serde_json::Value::String(cursor),
            );
        }
        meta.extend(active_run_meta(active_run_id.as_deref()));
        response = response.meta(meta);

        self.closed_session_ids.lock().await.remove(&session_id_str);
        Ok(response)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conversation::message::InferenceMetadata;
    use oi_kit_providers::thinking::{
        ThinkingEffortCapability, ThinkingEffortOption, ThinkingEffortSupport,
    };
    use rmcp::model::CallToolRequestParams;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[derive(Debug)]
    struct ResumeEffortProvider {
        resumed: AtomicBool,
    }

    #[async_trait::async_trait]
    impl Provider for ResumeEffortProvider {
        fn get_name(&self) -> &str {
            "claude-acp"
        }

        async fn resume(&self, session_id: &str) -> std::result::Result<(), ProviderError> {
            assert_eq!(session_id, "saved-inner-session");
            self.resumed.store(true, Ordering::Release);
            Ok(())
        }

        fn thinking_effort_support(&self) -> ThinkingEffortSupport {
            let value = if self.resumed.load(Ordering::Acquire) {
                "high"
            } else {
                "low"
            };
            ThinkingEffortSupport::Options(ThinkingEffortCapability {
                option_id: "effort".to_string(),
                values: vec![ThinkingEffortOption {
                    value: value.to_string(),
                    label: value.to_string(),
                }],
                current: Some(value.to_string()),
            })
        }

        async fn stream(
            &self,
            _model_config: &oi_kit_providers::model::ModelConfig,
            _system: &str,
            _messages: &[Message],
            _tools: &[rmcp::model::Tool],
        ) -> std::result::Result<crate::providers::base::MessageStream, ProviderError> {
            Ok(Box::pin(futures::stream::empty()))
        }
    }

    #[tokio::test]
    async fn saved_provider_session_is_resumed_before_effort_snapshot() {
        let provider = Arc::new(ResumeEffortProvider {
            resumed: AtomicBool::new(false),
        });
        let conversation = Conversation::new_unvalidated([Message::assistant().with_inference(
            InferenceMetadata {
                provider: "claude-acp".to_string(),
                requested_model: "current".to_string(),
                resolved_model: None,
                provider_session_id: Some("saved-inner-session".to_string()),
            },
        )]);

        let provider_dyn: Arc<dyn Provider> = provider.clone();
        resume_saved_provider_session(&provider_dyn, Some(&conversation), "current").await;

        let ThinkingEffortSupport::Options(capability) = provider.thinking_effort_support() else {
            panic!("expected resumed effort capability");
        };
        assert_eq!(capability.current.as_deref(), Some("high"));
    }

    #[tokio::test]
    async fn bounded_load_resumes_provider_from_latest_inference_message() {
        let provider = Arc::new(ResumeEffortProvider {
            resumed: AtomicBool::new(false),
        });
        let tail = Conversation::new_unvalidated([Message::assistant().with_text("tail")]);
        assert!(crate::agents::latest_provider_session_id(
            tail.messages(),
            "claude-acp",
            "current"
        )
        .is_none());
        let resume = latest_inference_conversation(Some(Message::assistant().with_inference(
            InferenceMetadata {
                provider: "claude-acp".to_string(),
                requested_model: "current".to_string(),
                resolved_model: None,
                provider_session_id: Some("saved-inner-session".to_string()),
            },
        )));
        let provider_dyn: Arc<dyn Provider> = provider.clone();
        resume_saved_provider_session(&provider_dyn, resume.as_ref(), "current").await;
        assert!(provider.resumed.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn saved_provider_session_is_not_resumed_for_a_different_model() {
        let provider = Arc::new(ResumeEffortProvider {
            resumed: AtomicBool::new(false),
        });
        let conversation = Conversation::new_unvalidated([Message::assistant().with_inference(
            InferenceMetadata {
                provider: "claude-acp".to_string(),
                requested_model: "previous".to_string(),
                resolved_model: None,
                provider_session_id: Some("saved-inner-session".to_string()),
            },
        )]);

        let provider_dyn: Arc<dyn Provider> = provider.clone();
        resume_saved_provider_session(&provider_dyn, Some(&conversation), "current").await;

        assert!(!provider.resumed.load(Ordering::SeqCst));
        let ThinkingEffortSupport::Options(capability) = provider.thinking_effort_support() else {
            panic!("expected effort capability");
        };
        assert_eq!(capability.current.as_deref(), Some("low"));
    }

    #[test]
    fn replay_start_index_short_history_replays_everything() {
        let messages = vec![
            Message::user().with_text("q1"),
            Message::assistant().with_text("a1"),
        ];
        assert_eq!(replay_start_index(&messages, 10), 0);
        assert_eq!(replay_start_index(&messages, 2), 0);
    }

    #[test]
    fn replay_start_index_zero_tail_replays_everything() {
        let messages = vec![
            Message::user().with_text("q1"),
            Message::assistant().with_text("a1"),
        ];
        assert_eq!(replay_start_index(&messages, 0), 0);
    }

    #[test]
    fn replay_start_index_starts_at_turn_boundary() {
        let messages = vec![
            Message::user().with_text("q1"),
            Message::assistant().with_text("a1"),
            Message::user().with_text("q2"),
            Message::assistant().with_text("a2"),
            Message::user().with_text("q3"),
            Message::assistant().with_text("a3"),
        ];
        // tail=3 → candidate index 3 (a2); nearest user boundary at or before is q2 (index 2)
        assert_eq!(replay_start_index(&messages, 3), 2);
        // tail=1 → candidate index 5 (a3); boundary is q3 (index 4)
        assert_eq!(replay_start_index(&messages, 1), 4);
    }

    #[test]
    fn replay_start_index_never_splits_tool_call_pairs() {
        let tool_request = Message::assistant()
            .with_tool_request("tool_1", Ok(CallToolRequestParams::new("developer__shell")));
        let tool_response = Message::user()
            .with_tool_response("tool_1", Ok(rmcp::model::CallToolResult::success(vec![])));
        let messages = vec![
            Message::user().with_text("q1"),
            tool_request,
            tool_response,
            Message::assistant().with_text("a1"),
        ];
        // tail=2 → candidate is the tool response; it is not a turn boundary,
        // so we walk back to q1 (index 0) rather than splitting the pair.
        assert_eq!(replay_start_index(&messages, 2), 0);
    }

    #[test]
    fn replay_start_index_no_boundary_replays_everything() {
        let messages = vec![
            Message::assistant().with_text("a1"),
            Message::assistant().with_text("a2"),
            Message::assistant().with_text("a3"),
        ];
        assert_eq!(replay_start_index(&messages, 1), 0);
    }

    #[test]
    fn acp_replay_populates_only_empty_marked_assistant_messages() {
        let visible_message = Message::assistant()
            .with_text("visible")
            .with_id("msg_visible");
        let empty_message = Message::assistant().with_id("msg_empty");

        let mut marked_message = Message::assistant().with_id("msg_limited");
        marked_message.metadata.output_token_limit_reached = true;

        let mut marked_user_message = Message::user().with_id("msg_user");
        marked_user_message.metadata.output_token_limit_reached = true;

        let mut hidden_marked_message = Message::assistant()
            .with_id("msg_hidden")
            .with_visibility(false, false);
        hidden_marked_message.metadata.output_token_limit_reached = true;

        let conversation = Conversation::new_unvalidated([
            visible_message,
            empty_message,
            marked_message,
            marked_user_message,
            hidden_marked_message,
        ]);

        let messages = messages_for_acp_replay(&conversation);

        assert_eq!(
            messages
                .iter()
                .filter_map(|message| message.id.as_deref())
                .collect::<Vec<_>>(),
            vec!["msg_visible", "msg_limited"]
        );
        assert_eq!(
            messages[1].as_concat_text(),
            "Response reached the model's output-token limit and may be incomplete."
        );
        assert!(messages[1].metadata.output_token_limit_reached);
        assert!(conversation.messages()[2].content.is_empty());
    }

    #[test]
    fn acp_replay_classifies_whitespace_only_output_as_empty() {
        let mut conversation = Conversation::empty();
        conversation.push(Message::assistant().with_id("msg_limited").with_text(" \n"));
        let mut marker = Message::assistant().with_id("msg_limited");
        marker.metadata.output_token_limit_reached = true;
        conversation.push(marker);

        let messages = messages_for_acp_replay(&conversation);
        assert_eq!(messages.len(), 1);
        let text = messages[0].as_concat_text();
        assert_eq!(
            text,
            "Response stopped because the model reached its output-token limit."
        );
        let chunk =
            content_chunk_for_message(&messages[0], ContentBlock::Text(TextContent::new(text)));
        assert_eq!(
            chunk
                .meta
                .as_ref()
                .and_then(|meta| meta.get("goose"))
                .and_then(|goose| goose.get("outputTokenLimitKind")),
            Some(&serde_json::json!("empty")),
        );
        assert_eq!(conversation.messages()[0].as_concat_text(), " \n");
    }

    #[test]
    fn acp_replay_sends_the_model_that_produced_each_message() {
        let conversation = Conversation::new_unvalidated([Message::assistant()
            .with_text("answer")
            .with_id("msg_replayed")
            .with_inference(InferenceMetadata {
                provider: "anthropic".to_string(),
                requested_model: "claude-sonnet-4-5".to_string(),
                resolved_model: None,
                provider_session_id: None,
            })]);

        let messages = messages_for_acp_replay(&conversation);
        let chunk =
            content_chunk_for_message(&messages[0], ContentBlock::Text(TextContent::new("answer")));

        assert_eq!(
            chunk
                .meta
                .as_ref()
                .and_then(|meta| meta.get("goose"))
                .and_then(|goose| goose.get("inference")),
            Some(&serde_json::json!({
                "provider": "anthropic",
                "requestedModel": "claude-sonnet-4-5",
            })),
        );
    }

    fn persisted_enriched_tool_request() -> ToolRequest {
        ToolRequest {
            id: "req_first".to_string(),
            tool_call: Ok(CallToolRequestParams::new("developer__shell")),
            metadata: None,
            tool_meta: Some(serde_json::json!({
                (crate::conversation::message::TOOL_META_TITLE_KEY): "applied dark mode polish",
                (crate::conversation::message::TOOL_META_CHAIN_SUMMARY_KEY): {
                    "summary": "applied dark mode polish",
                    "count": 3,
                },
            })),
        }
    }

    #[test]
    fn replay_includes_persisted_enrichment_when_requested() {
        let mut message =
            Message::new(Role::Assistant, 1_700_000_000, vec![]).with_id("msg_replay");
        message.metadata.output_token_limit_reached = true;
        let tool_call =
            build_replayed_tool_call(&persisted_enriched_tool_request(), &message, true);
        let goose = tool_call
            .meta
            .as_ref()
            .and_then(|meta| meta.get("goose"))
            .expect("valid initial tool call should contain goose metadata");

        assert_eq!(tool_call.title, "applied dark mode polish");
        assert_eq!(
            goose,
            &serde_json::json!({
                "created": 1_700_000_000,
                "messageId": "msg_replay",
                "outputTokenLimitReached": true,
                "toolCall": {
                    "toolName": "developer__shell",
                    "extensionName": "developer",
                },
                "toolChainSummary": {
                    "summary": "applied dark mode polish",
                    "count": 3,
                },
            }),
        );
    }

    #[test]
    fn replay_omits_persisted_enrichment_when_not_requested() {
        let message = Message::new(Role::Assistant, 1_700_000_000, vec![]).with_id("msg_replay");
        let tool_call =
            build_replayed_tool_call(&persisted_enriched_tool_request(), &message, false);
        let goose = tool_call
            .meta
            .as_ref()
            .and_then(|meta| meta.get("goose"))
            .expect("valid initial tool call should contain goose metadata");

        assert_eq!(tool_call.title, "developer: shell");
        assert_eq!(
            goose,
            &serde_json::json!({
                "created": 1_700_000_000,
                "messageId": "msg_replay",
                "toolCall": {
                    "toolName": "developer__shell",
                    "extensionName": "developer",
                },
            }),
        );
    }

    #[test]
    fn pending_permissions_are_limited_to_the_active_turn() {
        let approval = |id: &str| {
            Message::assistant().with_action_required(
                id,
                "tool".to_string(),
                Default::default(),
                None,
            )
        };
        let conversation = Conversation::new_unvalidated([
            Message::user().with_text("old turn"),
            approval("old"),
            Message::user().with_text("current turn"),
            approval("current"),
        ]);

        let approval_ids = pending_tool_confirmations(&conversation)
            .into_iter()
            .map(|request| request.id)
            .collect::<Vec<_>>();
        assert_eq!(approval_ids, ["current"]);

        let no_kickoff = Conversation::new_unvalidated([approval("orphan")]);
        assert_eq!(pending_tool_confirmations(&no_kickoff).len(), 1);
    }

    #[test]
    fn earlier_history_flag_uses_exhaustion_and_replay_boundary() {
        assert!(!has_earlier_history(true, 0));
        assert!(has_earlier_history(true, 5));
        assert!(has_earlier_history(false, 0));
    }

    #[tokio::test]
    async fn tail_loader_pages_to_turn_boundary_and_drops_partial_cap() {
        let root = tempfile::tempdir().unwrap();
        let manager = SessionManager::new(root.path().to_path_buf());
        let session = manager
            .create_session(
                root.path().to_path_buf(),
                "tail".to_string(),
                SessionType::Acp,
                GooseMode::Auto,
            )
            .await
            .unwrap();
        for i in 1..=73 {
            let role = if i == 1 { Role::User } else { Role::Assistant };
            let message = Message::new(
                role,
                1_700_000_000 + i,
                vec![MessageContent::text(format!("m{i}"))],
            );
            manager.add_message(&session.id, &message).await.unwrap();
        }
        let full = load_recent_messages_for_tail(&manager, &session.id, 2, 100)
            .await
            .unwrap();
        assert_eq!(full.messages.len(), 73);
        assert_eq!(full.messages[0].role, Role::User);
        assert!(full.exhausted);
        assert!(!full.capped);
        let bounded = load_recent_messages_for_tail(&manager, &session.id, 1, 10)
            .await
            .unwrap();
        assert!(bounded.messages.is_empty());
        assert!(!bounded.exhausted);
        assert!(bounded.capped);
    }

    #[tokio::test]
    async fn earlier_page_loads_previous_turn_and_cursor() {
        let root = tempfile::tempdir().unwrap();
        let manager = SessionManager::new(root.path().to_path_buf());
        let session = manager
            .create_session(
                root.path().to_path_buf(),
                "earlier".to_string(),
                SessionType::Acp,
                GooseMode::Auto,
            )
            .await
            .unwrap();
        let messages = [
            ("u1", Role::User, "u1"),
            ("a1", Role::Assistant, "a1"),
            ("u2", Role::User, "u2"),
            ("a2", Role::Assistant, "a2"),
            ("u3", Role::User, "u3"),
            ("a3", Role::Assistant, "a3"),
        ];
        for (index, (id, role, text)) in messages.into_iter().enumerate() {
            let mut message = Message::new(
                role,
                1_700_000_000 + index as i64,
                vec![MessageContent::text(text)],
            );
            message.id = Some(id.to_string());
            if id == "a2" {
                message.metadata.usage =
                    Some(Box::new(crate::conversation::message::MessageUsage {
                        input_tokens: Some(120),
                        output_tokens: Some(30),
                        total_tokens: Some(150),
                        ..Default::default()
                    }));
            }
            manager.add_message(&session.id, &message).await.unwrap();
        }
        let cursor = manager
            .get_message_cursor(&session.id, "u3")
            .await
            .unwrap()
            .unwrap();
        let page = load_earlier_replay_page(&manager, &session.id, cursor, 2)
            .await
            .unwrap();
        let ids: Vec<_> = page
            .messages
            .iter()
            .filter_map(|message| message.id.as_deref())
            .collect();
        assert_eq!(ids, ["u2", "a2"]);
        assert!(page.has_earlier);
        let notifications = collect_replay_notifications(
            &SessionId::new(session.id.clone()),
            &page.messages,
            false,
        )
        .unwrap();
        assert!(notifications
            .iter()
            .any(|n| n["update"]["sessionUpdate"] == "message_usage"
                && n["update"]["messageId"] == "a2"));
        let next = manager
            .get_message_cursor(&session.id, "u2")
            .await
            .unwrap()
            .unwrap();
        let older = load_earlier_replay_page(&manager, &session.id, next, 2)
            .await
            .unwrap();
        let ids: Vec<_> = older
            .messages
            .iter()
            .filter_map(|message| message.id.as_deref())
            .collect();
        assert_eq!(ids, ["u1", "a1"]);
        assert!(!older.has_earlier);
    }

    #[tokio::test]
    async fn capped_tail_keeps_pending_confirmation_detection() {
        let root = tempfile::tempdir().unwrap();
        let manager = SessionManager::new(root.path().to_path_buf());
        let session = manager
            .create_session(
                root.path().to_path_buf(),
                "capped".to_string(),
                SessionType::Acp,
                GooseMode::Auto,
            )
            .await
            .unwrap();
        manager
            .add_message(&session.id, &Message::user().with_text("go"))
            .await
            .unwrap();
        let approval = Message::assistant().with_action_required(
            "pending",
            "tool".to_string(),
            Default::default(),
            None,
        );
        manager.add_message(&session.id, &approval).await.unwrap();
        for i in 1..=15 {
            manager
                .add_message(
                    &session.id,
                    &Message::assistant().with_text(format!("a{i}")),
                )
                .await
                .unwrap();
        }
        let window = load_recent_messages_for_tail(&manager, &session.id, 1, 10)
            .await
            .unwrap();
        assert!(window.capped);
        let mut limited = manager.get_session(&session.id, false).await.unwrap();
        limited.conversation = Some(Conversation::new_unvalidated(window.messages));
        let (pending, awaiting) =
            confirmation_state(&manager, &session.id, &limited, window.capped)
                .await
                .unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].id, "pending");
        assert!(awaiting);
    }

    #[test]
    fn replay_tail_from_meta_is_capped() {
        let mut meta = Meta::new();
        meta.insert("replayTail".to_string(), serde_json::json!(u64::MAX));
        assert_eq!(replay_tail_from_meta(Some(&meta)), Some(MAX_REPLAY_TAIL));
    }

    #[test]
    fn tail_window_waits_for_a_turn_boundary_with_enough_history() {
        let assistant_only = vec![
            Message::assistant().with_text("a1"),
            Message::assistant().with_text("a2"),
        ];
        assert!(!tail_window_is_complete(&assistant_only, 1, false));
        assert!(tail_window_is_complete(&assistant_only, 1, true));

        let messages = vec![
            Message::user().with_text("q1"),
            Message::assistant().with_text("a1"),
            Message::user().with_text("q2"),
            Message::assistant().with_text("a2"),
        ];
        assert!(!tail_window_is_complete(&messages, 4, false));
        assert!(tail_window_is_complete(&messages, 3, false));
        use rmcp::model::{Annotations as McpAnnotations, TextContent as McpTextContent};
        let hidden =
            Message::user().with_content(crate::conversation::message::MessageContentBlock::Text(
                McpTextContent::new("hidden").with_annotations(
                    McpAnnotations::default().with_audience(vec![rmcp::model::Role::Assistant]),
                ),
            ));
        let raw = vec![
            Message::assistant().with_text("a1"),
            hidden,
            Message::assistant().with_text("a2"),
        ];
        let filtered = messages_for_acp_replay_messages(&raw);
        assert!(!tail_window_is_complete(&filtered, 1, false));
    }

    #[test]
    fn usage_with_filtered_content_is_not_replayable() {
        let hidden = crate::conversation::message::MessageContentBlock::Text(
            RmcpTextContent::new("hidden")
                .with_annotations(RmcpAnnotations::default().with_audience(vec![Role::Assistant])),
        );
        let mut message = Message::assistant().with_content(hidden);
        message.metadata.usage = Some(Box::default());
        assert!(messages_for_acp_replay_messages(&[message]).is_empty());
    }

    #[test]
    fn usage_bearing_redacted_messages_produce_replay_usage() {
        let mut message = Message::assistant()
            .with_redacted_thinking("x")
            .with_id("m");
        message.metadata.usage = Some(Box::default());
        let filtered = messages_for_acp_replay_messages(&[message]);
        assert_eq!(filtered.len(), 1);
        let notifications =
            collect_replay_notifications(&SessionId::new("s"), &filtered, false).unwrap();
        assert!(notifications
            .iter()
            .any(|n| n["update"]["sessionUpdate"] == "message_usage"
                && n["update"]["messageId"] == "m"));
    }

    #[test]
    fn resumed_turn_footer_notification_uses_effective_usage_after_completion() {
        let acp_session_id = SessionId::new("session-1");
        let completed: Result<AgentStreamOutcome, agent_client_protocol::Error> =
            Ok(AgentStreamOutcome {
                was_cancelled: false,
                output_token_limit_reached: false,
            });
        let usage: Result<(Session, usize, u64), agent_client_protocol::Error> =
            Ok((Session::default(), 200_000, 70_000));

        let notification = resumed_turn_footer_notification(&acp_session_id, &completed, &usage)
            .expect("completed resumed turn should deliver a context footer");
        assert_eq!(notification.session_id, acp_session_id);
        let SessionUpdate::AgentMessageChunk(chunk) = notification.update else {
            panic!("expected an agent message chunk");
        };
        let ContentBlock::Text(text) = chunk.content else {
            panic!("expected footer text");
        };
        assert!(
            text.text
                .starts_with("\n\nContext window: 70k tokens out of "),
            "unexpected footer: {}",
            text.text
        );
        assert!(text.text.contains("; ~"));
        assert!(text.text.ends_with(" remaining)"));
        assert_eq!(
            chunk
                .meta
                .as_ref()
                .and_then(|meta| meta.get("goose"))
                .and_then(|goose| goose.get("contextFooter"))
                .and_then(serde_json::Value::as_bool),
            Some(true)
        );

        let cancelled: Result<AgentStreamOutcome, agent_client_protocol::Error> =
            Ok(AgentStreamOutcome {
                was_cancelled: true,
                output_token_limit_reached: false,
            });
        assert!(resumed_turn_footer_notification(&acp_session_id, &cancelled, &usage).is_none());

        let failed: Result<AgentStreamOutcome, agent_client_protocol::Error> =
            Err(agent_client_protocol::Error::internal_error().data("stream failed"));
        assert!(resumed_turn_footer_notification(&acp_session_id, &failed, &usage).is_none());

        let missing_usage: Result<(Session, usize, u64), agent_client_protocol::Error> =
            Err(agent_client_protocol::Error::internal_error().data("usage failed"));
        assert!(
            resumed_turn_footer_notification(&acp_session_id, &completed, &missing_usage).is_none()
        );
    }
}
