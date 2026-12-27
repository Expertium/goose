use super::load_session::{
    collect_replay_notifications, message_produces_replay_output, messages_for_acp_replay_messages,
};
use super::*;
use crate::conversation::message::{Message, MessageContent};
use crate::session::SessionManager;
use std::collections::HashSet;
const DEFAULT_LOAD_AROUND_CONTEXT: usize = 20;
const MAX_LOAD_AROUND_CONTEXT: usize = 200;
const LOAD_AROUND_SCAN_BATCH: usize = 64;
const LOAD_AROUND_SCAN_CAP: usize = 2048;
impl AcpConnection {
    pub(super) async fn on_load_messages_around(
        &self,
        request: LoadMessagesAroundRequest,
    ) -> Result<LoadMessagesAroundResponse, agent_client_protocol::Error> {
        load_messages_around(
            &self.services.session_manager,
            request,
            self.requests_tool_call_label_enrichment(),
        )
        .await
    }
}
struct BackwardScan {
    raw_before: Vec<Message>,
    has_earlier: bool,
}
struct AfterScan {
    messages: Vec<Message>,
    cursor: Option<(i64, i64)>,
    exhausted: bool,
    scanned: usize,
    limit: usize,
}
async fn load_messages_around(
    session_manager: &SessionManager,
    request: LoadMessagesAroundRequest,
    client_requests_tool_call_label_enrichment: bool,
) -> Result<LoadMessagesAroundResponse, agent_client_protocol::Error> {
    let before = context_count(request.before);
    let after = context_count(request.after);
    let Some(anchor_cursor) = session_manager
        .get_message_cursor(&request.session_id, &request.anchor_message_id)
        .await
        .map_err(storage_error)?
    else {
        return Err(invalid_anchor());
    };
    let Some(anchor_message) = session_manager
        .get_message_by_id(&request.session_id, &request.anchor_message_id)
        .await
        .map_err(storage_error)?
    else {
        return Err(invalid_anchor());
    };
    if !is_replayable_message(&anchor_message) {
        return Err(invalid_anchor());
    }
    let backward = scan_before_raw(
        session_manager,
        &request.session_id,
        anchor_cursor,
        &anchor_message,
        before,
    )
    .await?;
    let mut forward =
        scan_after_raw(session_manager, &request.session_id, anchor_cursor, after).await?;
    let mut window_raw = backward.raw_before;
    let mut pending = HashSet::new();
    for message in &window_raw {
        update_pending_tool_requests(message, &mut pending);
    }
    update_pending_tool_requests(&anchor_message, &mut pending);
    window_raw.push(anchor_message);
    let mut consumed = 0usize;
    let mut replay_count = 0usize;
    while consumed < forward.messages.len() && replay_count < after {
        if is_replayable_message(&forward.messages[consumed]) {
            replay_count += 1;
        }
        consumed += 1;
    }
    for message in &forward.messages[..consumed] {
        update_pending_tool_requests(message, &mut pending);
    }
    let has_later = extend_after_for_tool_pairs(
        session_manager,
        &request.session_id,
        &mut forward,
        &mut consumed,
        &mut pending,
    )
    .await?;
    window_raw.extend_from_slice(&forward.messages[..consumed]);
    let replay_window = messages_for_acp_replay_messages(&window_raw);
    let earliest_cursor = replay_window.first().and_then(|message| message.id.clone());
    let latest_cursor = replay_window.last().and_then(|message| message.id.clone());
    let notifications = collect_replay_notifications(
        &SessionId::new(request.session_id),
        &replay_window,
        client_requests_tool_call_label_enrichment,
    )?;
    Ok(LoadMessagesAroundResponse {
        notifications,
        has_earlier: backward.has_earlier,
        earliest_cursor,
        has_later,
        latest_cursor,
    })
}
async fn scan_before_raw(
    session_manager: &SessionManager,
    session_id: &str,
    anchor_cursor: (i64, i64),
    anchor: &Message,
    before: usize,
) -> Result<BackwardScan, agent_client_protocol::Error> {
    let scan_limit = scan_limit_for(before);
    let mut raw_before: Vec<Message> = Vec::new();
    let mut scan_cursor = Some(anchor_cursor);
    let mut raw_scanned = 0usize;
    let mut exhausted = false;
    loop {
        let anchor_pos = raw_before
            .iter()
            .filter(|message| is_replayable_message(message))
            .count();
        let candidate = anchor_pos.saturating_sub(before);
        let mut boundary = None;
        let mut replay_index = 0usize;
        for (raw_index, message) in raw_before.iter().enumerate() {
            if !is_replayable_message(message) {
                continue;
            }
            if replay_index > candidate {
                break;
            }
            if is_turn_boundary(message) {
                boundary = Some((raw_index, replay_index));
            }
            replay_index += 1;
        }
        if candidate == anchor_pos && is_turn_boundary(anchor) {
            boundary = Some((raw_before.len(), anchor_pos));
        }
        let capped = raw_scanned >= scan_limit;
        let exact = boundary.is_some_and(|(_, replay_index)| replay_index > 0);
        if exhausted || capped || (anchor_pos >= before && exact) {
            if capped && !exhausted && boundary.is_none() {
                raw_before
                    .iter_mut()
                    .for_each(|m| m.metadata.user_visible = false);
                return Ok(BackwardScan {
                    raw_before,
                    has_earlier: true,
                });
            }
            let start = boundary.map(|(raw_index, _)| raw_index).unwrap_or(0);
            let has_earlier =
                raw_before[..start].iter().any(is_replayable_message) || (capped && !exhausted);
            return Ok(BackwardScan {
                raw_before: raw_before.split_off(start),
                has_earlier,
            });
        }
        let Some(cursor) = scan_cursor else {
            exhausted = true;
            continue;
        };
        let (older, exhausted_now, next_cursor) = session_manager
            .get_recent_messages(session_id, LOAD_AROUND_SCAN_BATCH, Some(cursor))
            .await
            .map_err(storage_error)?;
        if older.is_empty() {
            exhausted = true;
            continue;
        }
        raw_scanned += older.len();
        exhausted = exhausted_now;
        scan_cursor = next_cursor;
        let mut combined = older;
        combined.append(&mut raw_before);
        raw_before = combined;
    }
}
async fn scan_after_raw(
    session_manager: &SessionManager,
    session_id: &str,
    anchor_cursor: (i64, i64),
    after: usize,
) -> Result<AfterScan, agent_client_protocol::Error> {
    let mut scan = AfterScan {
        messages: Vec::new(),
        cursor: Some(anchor_cursor),
        exhausted: false,
        scanned: 0,
        limit: scan_limit_for(after),
    };
    loop {
        let replayable = scan
            .messages
            .iter()
            .filter(|m| is_replayable_message(m))
            .count();
        if replayable > after || scan.exhausted || scan.scanned >= scan.limit {
            return Ok(scan);
        }
        fetch_after_batch(session_manager, session_id, &mut scan).await?;
    }
}
async fn fetch_after_batch(
    session_manager: &SessionManager,
    session_id: &str,
    scan: &mut AfterScan,
) -> Result<(), agent_client_protocol::Error> {
    if scan.exhausted || scan.scanned >= scan.limit {
        return Ok(());
    }
    let Some(cursor) = scan.cursor else {
        scan.exhausted = true;
        return Ok(());
    };
    let (batch, exhausted, next_cursor) = session_manager
        .get_messages_after(session_id, LOAD_AROUND_SCAN_BATCH, Some(cursor))
        .await
        .map_err(storage_error)?;
    if batch.is_empty() {
        scan.exhausted = true;
        scan.cursor = None;
        return Ok(());
    }
    scan.scanned += batch.len();
    scan.exhausted = exhausted;
    scan.cursor = next_cursor;
    scan.messages.extend(batch);
    Ok(())
}
async fn extend_after_for_tool_pairs(
    session_manager: &SessionManager,
    session_id: &str,
    forward: &mut AfterScan,
    consumed: &mut usize,
    pending: &mut HashSet<String>,
) -> Result<bool, agent_client_protocol::Error> {
    loop {
        let mut stopped_at_boundary = false;
        while !pending.is_empty() && *consumed < forward.messages.len() {
            let message = &forward.messages[*consumed];
            if is_replayable_turn_boundary(message) {
                stopped_at_boundary = true;
                break;
            }
            *consumed += 1;
            update_pending_tool_requests(message, pending);
        }
        if pending.is_empty() {
            if forward.messages[*consumed..]
                .iter()
                .any(is_replayable_message)
            {
                return Ok(true);
            }
            if forward.exhausted {
                return Ok(false);
            }
            if forward.scanned >= forward.limit {
                return Ok(true);
            }
            fetch_after_batch(session_manager, session_id, forward).await?;
            continue;
        }
        if stopped_at_boundary {
            return Ok(true);
        }
        if forward.exhausted {
            return Ok(false);
        }
        if forward.scanned >= forward.limit {
            return Ok(true);
        }
        fetch_after_batch(session_manager, session_id, forward).await?;
    }
}
fn update_pending_tool_requests(message: &Message, pending: &mut HashSet<String>) {
    if !message.is_user_visible() {
        return;
    }
    for content in message.user_visible_content().content {
        match content {
            MessageContent::ToolRequest(request) => {
                pending.insert(request.id);
            }
            MessageContent::ToolResponse(response) => {
                pending.remove(&response.id);
            }
            _ => {}
        }
    }
}
fn is_replayable_message(message: &Message) -> bool {
    message.is_user_visible() && message_produces_replay_output(&message.user_visible_content())
}
fn is_replayable_turn_boundary(message: &Message) -> bool {
    is_replayable_message(message) && is_turn_boundary(message)
}
fn context_count(value: Option<u32>) -> usize {
    value
        .map_or(DEFAULT_LOAD_AROUND_CONTEXT, |value| value as usize)
        .min(MAX_LOAD_AROUND_CONTEXT)
}
fn scan_limit_for(context: usize) -> usize {
    let limit = context.saturating_mul(8).saturating_add(256);
    limit
        .min(LOAD_AROUND_SCAN_CAP)
        .max(context.saturating_add(1))
}
fn is_turn_boundary(message: &Message) -> bool {
    message.role == Role::User && !message.is_tool_response()
}
fn invalid_anchor() -> agent_client_protocol::Error {
    agent_client_protocol::Error::invalid_params()
        .data("anchorMessageId was not found in this session")
}
fn storage_error(error: anyhow::Error) -> agent_client_protocol::Error {
    agent_client_protocol::Error::internal_error().data(error.to_string())
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::GooseMode;
    use crate::session::{SessionManager, SessionType};
    async fn manager_with_session() -> (tempfile::TempDir, SessionManager) {
        let dir = tempfile::tempdir().unwrap();
        let manager = SessionManager::new(dir.path().to_path_buf());
        manager
            .create_session_with_id(
                "s1",
                dir.path().to_path_buf(),
                "Test".to_string(),
                SessionType::User,
                GooseMode::Auto,
            )
            .await
            .unwrap();
        (dir, manager)
    }
    async fn add_messages(manager: &SessionManager, messages: impl IntoIterator<Item = Message>) {
        for message in messages {
            manager.add_message("s1", &message).await.unwrap();
        }
    }
    async fn manager_with_turns() -> (tempfile::TempDir, SessionManager) {
        let (dir, manager) = manager_with_session().await;
        add_messages(
            &manager,
            [
                Message::user().with_text("Turn one question").with_id("u1"),
                Message::assistant()
                    .with_text("Turn one reply")
                    .with_id("a1"),
                Message::user().with_text("Turn two question").with_id("u2"),
                Message::assistant()
                    .with_text("Turn two first assistant")
                    .with_id("a2a"),
                Message::assistant()
                    .with_text("Turn two second assistant")
                    .with_id("a2b"),
                Message::user()
                    .with_text("Turn three question")
                    .with_id("u3"),
                Message::assistant()
                    .with_text("Turn three reply")
                    .with_id("a3"),
            ],
        )
        .await;
        (dir, manager)
    }
    fn request(anchor: &str, before: Option<u32>, after: Option<u32>) -> LoadMessagesAroundRequest {
        LoadMessagesAroundRequest {
            session_id: "s1".to_string(),
            anchor_message_id: anchor.to_string(),
            before,
            after,
        }
    }
    fn assert_missing_anchor(error: agent_client_protocol::Error) {
        let data = error.data.as_ref().and_then(|value| value.as_str());
        assert_eq!(data, Some("anchorMessageId was not found in this session"));
    }
    fn chunk_message_ids(response: &LoadMessagesAroundResponse) -> Vec<&str> {
        response
            .notifications
            .iter()
            .filter(|n| n["update"].get("content").is_some())
            .filter_map(|n| n["update"]["messageId"].as_str())
            .collect()
    }
    #[tokio::test]
    async fn loads_window_expanded_to_turn_boundary_with_cursors() {
        let (_dir, manager) = manager_with_turns().await;
        let response = load_messages_around(&manager, request("a2b", Some(0), Some(0)), false)
            .await
            .unwrap();
        assert_eq!(chunk_message_ids(&response), ["u2", "a2a", "a2b"]);
        assert_eq!(response.earliest_cursor.as_deref(), Some("u2"));
        assert_eq!(response.latest_cursor.as_deref(), Some("a2b"));
        assert!(response.has_earlier);
        assert!(response.has_later);
        let first = load_messages_around(&manager, request("a1", Some(5), Some(0)), false)
            .await
            .unwrap();
        assert_eq!(chunk_message_ids(&first), ["u1", "a1"]);
        assert!(!first.has_earlier);
        assert!(first.has_later);
        assert_eq!(first.earliest_cursor.as_deref(), Some("u1"));
        let last = load_messages_around(&manager, request("a3", Some(0), Some(5)), false)
            .await
            .unwrap();
        assert_eq!(chunk_message_ids(&last), ["u3", "a3"]);
        assert!(last.has_earlier);
        assert!(!last.has_later);
        assert_eq!(last.latest_cursor.as_deref(), Some("a3"));
    }
    #[tokio::test]
    async fn keeps_tool_pairs_together_at_the_window_edge() {
        let (_dir, manager) = manager_with_session().await;
        add_messages(
            &manager,
            [
                Message::user().with_text("Question").with_id("q"),
                Message::assistant().with_id("request").with_tool_request(
                    "call-1",
                    Ok(rmcp::model::CallToolRequestParams::new("shell")),
                ),
                Message::user()
                    .with_id("response")
                    .with_tool_response("call-1", Ok(rmcp::model::CallToolResult::success(vec![]))),
                Message::assistant().with_text("Done").with_id("done"),
            ],
        )
        .await;
        let updates = |response: &LoadMessagesAroundResponse| {
            response
                .notifications
                .iter()
                .filter_map(|n| n["update"]["sessionUpdate"].as_str().map(str::to_owned))
                .collect::<Vec<_>>()
        };
        let from_question = load_messages_around(&manager, request("q", Some(0), Some(1)), false)
            .await
            .unwrap();
        assert_eq!(
            updates(&from_question),
            ["user_message_chunk", "tool_call", "tool_call_update"]
        );
        assert!(from_question.has_later);
        let from_request =
            load_messages_around(&manager, request("request", Some(1), Some(0)), false)
                .await
                .unwrap();
        assert_eq!(
            updates(&from_request),
            ["user_message_chunk", "tool_call", "tool_call_update"]
        );
    }
    #[tokio::test]
    async fn classifies_output_limit_marker_with_preceding_anchor_window() {
        let (_dir, manager) = manager_with_session().await;
        let mut marker = Message::assistant().with_id("marker");
        marker.metadata.output_token_limit_reached = true;
        add_messages(
            &manager,
            [
                Message::user().with_text("Question").with_id("q"),
                Message::assistant()
                    .with_thinking("used the whole budget", "")
                    .with_id("thinking"),
                marker,
            ],
        )
        .await;
        let response = load_messages_around(&manager, request("marker", Some(0), Some(0)), false)
            .await
            .unwrap();
        let json = serde_json::to_string(&response.notifications).unwrap();
        assert!(json.contains("Reasoning used the model's output-token budget"));
        assert!(json.contains("\"reasoning\""));
    }
    #[tokio::test]
    async fn ignores_non_emitting_messages_for_anchors_cursors_and_has_later() {
        let (_dir, manager) = manager_with_session().await;
        let note = Message::assistant()
            .with_id("note")
            .with_system_notification(
                crate::conversation::message::SystemNotificationType::InlineMessage,
                "nudge",
            );
        add_messages(
            &manager,
            [
                Message::user().with_text("Question").with_id("q"),
                Message::assistant().with_text("Answer").with_id("a"),
                note,
            ],
        )
        .await;
        let err = load_messages_around(&manager, request("note", None, None), false)
            .await
            .unwrap_err();
        assert_eq!(
            err.data.as_ref().and_then(|value| value.as_str()),
            Some("anchorMessageId was not found in this session")
        );
        let response = load_messages_around(&manager, request("a", Some(0), Some(0)), false)
            .await
            .unwrap();
        assert_eq!(chunk_message_ids(&response), ["q", "a"]);
        assert_eq!(response.earliest_cursor.as_deref(), Some("q"));
        assert_eq!(response.latest_cursor.as_deref(), Some("a"));
        assert!(!response.has_earlier);
        assert!(!response.has_later);
    }
    #[tokio::test]
    async fn capped_backward_scans_skip_truncated_turns_and_keep_exhausted_history() {
        let (_dir, manager) = manager_with_session().await;
        let mut messages = vec![Message::user().with_text("Long turn").with_id("q")];
        for index in 0..130 {
            messages.push(
                Message::assistant()
                    .with_id(format!("req-{index}"))
                    .with_tool_request(
                        format!("call-{index}"),
                        Ok(rmcp::model::CallToolRequestParams::new("shell")),
                    ),
            );
            messages.push(
                Message::user()
                    .with_id(format!("res-{index}"))
                    .with_tool_response(
                        format!("call-{index}"),
                        Ok(rmcp::model::CallToolResult::success(vec![])),
                    ),
            );
        }
        messages.push(
            Message::assistant()
                .with_thinking("used budget", "")
                .with_id("thinking"),
        );
        let mut marker = Message::assistant().with_id("anchor");
        marker.metadata.output_token_limit_reached = true;
        messages.push(marker);
        add_messages(&manager, messages).await;
        let response = load_messages_around(&manager, request("anchor", Some(0), Some(0)), false)
            .await
            .unwrap();
        assert_eq!(chunk_message_ids(&response), ["anchor"]);
        assert!(response.has_earlier);
        assert!(serde_json::to_string(&response.notifications)
            .unwrap()
            .contains("\"reasoning\""));
        assert!(!response
            .notifications
            .iter()
            .any(|n| n["update"]["sessionUpdate"] == "tool_call_update"));
        let (_dir, manager) = manager_with_session().await;
        let mut messages = (0..256)
            .map(|index| {
                Message::assistant()
                    .with_text("earlier")
                    .with_id(format!("m{index}"))
            })
            .collect::<Vec<_>>();
        messages.push(Message::assistant().with_text("anchor").with_id("anchor"));
        add_messages(&manager, messages).await;
        let exhausted = load_messages_around(&manager, request("anchor", Some(0), Some(0)), false)
            .await
            .unwrap();
        assert_eq!(exhausted.earliest_cursor.as_deref(), Some("m0"));
        assert!(!exhausted.has_earlier);
    }
    #[tokio::test]
    async fn handles_missing_hidden_document_and_redacted_anchors() {
        let (_dir, manager) = manager_with_turns().await;
        let missing = load_messages_around(&manager, request("missing", None, None), false)
            .await
            .unwrap_err();
        assert_missing_anchor(missing);
        let mut hidden = Message::user().with_text("hidden").with_id("hidden");
        hidden.metadata.user_visible = false;
        manager.add_message("s1", &hidden).await.unwrap();
        let hidden = load_messages_around(&manager, request("hidden", None, None), false)
            .await
            .unwrap_err();
        assert_missing_anchor(hidden);
        let doc = Message::user().with_document("d", "t", None).with_id("doc");
        let reply = Message::assistant().with_text("reply").with_id("reply");
        add_messages(&manager, [doc, reply]).await;
        let response = load_messages_around(&manager, request("reply", Some(0), Some(0)), false)
            .await
            .unwrap();
        assert_eq!(response.earliest_cursor.as_deref(), Some("doc"));
        let anchored = load_messages_around(&manager, request("doc", Some(0), Some(0)), false)
            .await
            .unwrap();
        assert_eq!(anchored.latest_cursor.as_deref(), Some("doc"));
        let mut marker = Message::assistant()
            .with_redacted_thinking("opaque")
            .with_id("anchor");
        marker.metadata.output_token_limit_reached = true;
        add_messages(
            &manager,
            [
                Message::user().with_text("Question").with_id("q"),
                Message::assistant()
                    .with_text("Visible answer")
                    .with_id("visible"),
                marker,
            ],
        )
        .await;
        let response = load_messages_around(&manager, request("anchor", Some(0), Some(0)), false)
            .await
            .unwrap();
        assert_eq!(response.latest_cursor.as_deref(), Some("anchor"));
    }
}
