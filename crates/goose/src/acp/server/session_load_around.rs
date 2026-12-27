use super::load_session::{collect_replay_notifications, messages_for_acp_replay_messages};
use super::*;
use crate::conversation::message::Message;
use crate::session::SessionManager;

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
    let anchor_replay = messages_for_acp_replay_messages(std::slice::from_ref(&anchor_message));
    if anchor_replay.is_empty() {
        return Err(invalid_anchor());
    }

    let (window_before, has_earlier) = scan_before(
        session_manager,
        &request.session_id,
        anchor_cursor,
        anchor_replay,
        before,
    )
    .await?;
    let (window_after, has_later) =
        scan_after(session_manager, &request.session_id, anchor_cursor, after).await?;

    let mut window = window_before;
    window.extend(window_after);
    let earliest_cursor = window.first().and_then(|message| message.id.clone());
    let latest_cursor = window.last().and_then(|message| message.id.clone());
    let notifications = collect_replay_notifications(
        &SessionId::new(request.session_id),
        &window,
        client_requests_tool_call_label_enrichment,
    )?;

    Ok(LoadMessagesAroundResponse {
        notifications,
        has_earlier,
        earliest_cursor,
        has_later,
        latest_cursor,
    })
}

async fn scan_before(
    session_manager: &SessionManager,
    session_id: &str,
    anchor_cursor: (i64, i64),
    anchor_replay: Vec<Message>,
    before: usize,
) -> Result<(Vec<Message>, bool), agent_client_protocol::Error> {
    let scan_limit = scan_limit_for(before);
    let mut window_with_anchor = anchor_replay;
    let mut scan_cursor = Some(anchor_cursor);
    let mut raw_scanned = 0usize;
    let mut exhausted = false;

    loop {
        let anchor_pos = window_with_anchor.len() - 1;
        let candidate = anchor_pos.saturating_sub(before);
        let boundary = window_with_anchor[..=candidate]
            .iter()
            .rposition(is_turn_boundary);
        let capped = raw_scanned >= scan_limit;
        let exact = boundary.is_some_and(|index| index > 0);
        if exhausted || capped || (anchor_pos >= before && exact) {
            let start = boundary.unwrap_or(0);
            let has_earlier = start > 0 || (capped && !exhausted);
            return Ok((window_with_anchor[start..].to_vec(), has_earlier));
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
        let older_replay = messages_for_acp_replay_messages(&older);
        if !older_replay.is_empty() {
            let mut combined = older_replay;
            combined.extend(window_with_anchor);
            window_with_anchor = combined;
        }
    }
}

async fn scan_after(
    session_manager: &SessionManager,
    session_id: &str,
    anchor_cursor: (i64, i64),
    after: usize,
) -> Result<(Vec<Message>, bool), agent_client_protocol::Error> {
    let scan_limit = scan_limit_for(after);
    let mut replay_after = Vec::new();
    let mut scan_cursor = Some(anchor_cursor);
    let mut raw_scanned = 0usize;
    let mut exhausted = false;

    loop {
        let enough = replay_after.len() > after;
        let capped = raw_scanned >= scan_limit;
        if enough || exhausted || capped {
            let take = after.min(replay_after.len());
            let has_later = enough || (capped && !exhausted);
            return Ok((replay_after[..take].to_vec(), has_later));
        }
        let Some(cursor) = scan_cursor else {
            exhausted = true;
            continue;
        };
        let (newer, exhausted_now, next_cursor) = session_manager
            .get_messages_after(session_id, LOAD_AROUND_SCAN_BATCH, Some(cursor))
            .await
            .map_err(storage_error)?;
        if newer.is_empty() {
            exhausted = true;
            continue;
        }
        raw_scanned += newer.len();
        exhausted = exhausted_now;
        scan_cursor = next_cursor;
        replay_after.extend(messages_for_acp_replay_messages(&newer));
    }
}

fn context_count(value: Option<u32>) -> usize {
    value
        .map(|value| value as usize)
        .unwrap_or(DEFAULT_LOAD_AROUND_CONTEXT)
        .min(MAX_LOAD_AROUND_CONTEXT)
}

fn scan_limit_for(context: usize) -> usize {
    context
        .saturating_mul(8)
        .saturating_add(256)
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

    async fn manager_with_turns() -> (tempfile::TempDir, SessionManager) {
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
        let messages = [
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
        ];
        for message in messages {
            manager.add_message("s1", &message).await.unwrap();
        }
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
    }

    #[tokio::test]
    async fn reports_edges_and_limits_the_context_budget() {
        let (_dir, manager) = manager_with_turns().await;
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
    async fn rejects_a_missing_or_unreplayable_anchor() {
        let (_dir, manager) = manager_with_turns().await;
        let missing = load_messages_around(&manager, request("missing", None, None), false)
            .await
            .unwrap_err();
        assert_eq!(
            missing.data.as_ref().and_then(|value| value.as_str()),
            Some("anchorMessageId was not found in this session")
        );
        let hidden = Message::user().with_text("hidden").with_id("hidden");
        let mut hidden = hidden;
        hidden.metadata.user_visible = false;
        manager.add_message("s1", &hidden).await.unwrap();
        let hidden = load_messages_around(&manager, request("hidden", None, None), false)
            .await
            .unwrap_err();
        assert_eq!(
            hidden.data.as_ref().and_then(|value| value.as_str()),
            Some("anchorMessageId was not found in this session")
        );
    }
}
