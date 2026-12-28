//! Regression tests for live session updates on background turns.
//!
//! An agent message that wakes an idle chat runs without a requesting ACP connection.
//! The chat that has the recipient open must still see the incoming agent message, the
//! streamed reply and the busy/idle transition, exactly once per connection.

#![recursion_limit = "256"]
#[allow(dead_code)]
#[path = "acp_common_tests/mod.rs"]
mod common_tests;

use std::sync::{Arc, LazyLock};
use std::time::Duration;

use agent_client_protocol::schema::v1::{ContentBlock, SessionNotification, SessionUpdate};
use common_tests::fixtures::server::AcpServerConnection;
use common_tests::fixtures::{
    run_test, send_custom, Connection, OpenAiFixture, PermissionDecision, Session, SessionData,
    TestConnectionConfig,
};
use goose_test_support::IgnoreSessionId;
use serial_test::serial;

const INBOX_TITLE: &str = "Inbox Chat";
const SENDER_TITLE: &str = "Sender Chat";

static ACP_CONFIG_ROOT: LazyLock<tempfile::TempDir> =
    LazyLock::new(|| tempfile::tempdir().unwrap());

fn write_acp_global_config() {
    std::env::set_var("GOOSE_PATH_ROOT", ACP_CONFIG_ROOT.path());
    std::env::set_var("GOOSE_DISABLE_KEYRING", "1");
    let config_dir = goose::config::paths::Paths::config_dir();
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::write(
        config_dir.join(goose::config::base::CONFIG_YAML_NAME),
        "GOOSE_MODEL: gpt-4o\nGOOSE_PROVIDER: openai\nGOOSE_DISABLE_KEYRING: true\n",
    )
    .unwrap();
}

fn updates_for(connection: &AcpServerConnection, session_id: &str) -> Vec<SessionNotification> {
    connection
        .raw_updates()
        .into_iter()
        .filter(|notification| notification.session_id.0.as_ref() == session_id)
        .collect()
}

fn active_run_id(update: &SessionUpdate) -> Option<Option<String>> {
    let SessionUpdate::SessionInfoUpdate(info) = update else {
        return None;
    };
    let value = info.meta.as_ref()?.get("goose")?.get("activeRunId")?;
    Some(if value.is_null() {
        None
    } else {
        Some(value.as_str()?.to_string())
    })
}

fn chunk_text(update: &SessionUpdate) -> Option<String> {
    let (SessionUpdate::AgentMessageChunk(chunk) | SessionUpdate::UserMessageChunk(chunk)) = update
    else {
        return None;
    };
    match &chunk.content {
        ContentBlock::Text(text) => Some(text.text.clone()),
        _ => None,
    }
}

async fn rename_session(connection: &AcpServerConnection, session_id: &str, title: &str) {
    send_custom(
        connection.cx(),
        "_goose/unstable/session/rename",
        serde_json::json!({ "sessionId": session_id, "title": title }),
    )
    .await
    .expect("rename session");
}

async fn session_active_run_id(
    connection: &AcpServerConnection,
    session_id: &str,
) -> Option<String> {
    let info = send_custom(
        connection.cx(),
        "_goose/unstable/session/info",
        serde_json::json!({ "sessionId": session_id }),
    )
    .await
    .expect("session info");
    info["session"]["_meta"]["goose"]["activeRunId"]
        .as_str()
        .map(ToString::to_string)
}

async fn wait_for_inbox_idle(
    connection: &AcpServerConnection,
    session_id: &str,
    since: usize,
) -> Vec<SessionNotification> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    loop {
        let updates = updates_for(connection, session_id);
        if updates.get(since..).is_some_and(|received| {
            received
                .iter()
                .any(|notification| matches!(active_run_id(&notification.update), Some(None)))
        }) {
            return updates;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for {session_id} to become idle; updates since {since}: {:?}",
            updates
                .get(since..)
                .unwrap_or_default()
                .iter()
                .map(|notification| &notification.update)
                .collect::<Vec<_>>()
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[test]
#[serial]
fn background_agent_message_streams_to_open_chats_exactly_once() {
    write_acp_global_config();
    run_test(async {
        let openai = OpenAiFixture::new_unordered(
            vec![
                (
                    "wake up the inbox chat".to_string(),
                    include_str!("acp_test_data/openai_send_agent_message_tool_call.txt"),
                ),
                (
                    "Sent a message to 'Inbox Chat'.".to_string(),
                    include_str!("acp_test_data/openai_agent_message_sender_done.txt"),
                ),
                (
                    "BEGIN MESSAGE FROM AGENT".to_string(),
                    include_str!("acp_test_data/openai_agent_message_reply.txt"),
                ),
            ],
            Arc::new(IgnoreSessionId),
        )
        .await;
        let (mut starter, mut watcher) =
            AcpServerConnection::new_pair(TestConnectionConfig::default(), openai).await;

        // The sender chat sends the agent message.
        let SessionData {
            session: mut sender,
            ..
        } = starter.new_session().await.unwrap();
        let sender_id = sender.session_id().0.to_string();
        rename_session(&starter, &sender_id, SENDER_TITLE).await;

        // The inbox chat is created on the watcher and also opened on the starter, so
        // two connections watch the same recipient session.
        let SessionData { session: inbox, .. } = watcher.new_session().await.unwrap();
        let inbox_id = inbox.session_id().0.to_string();
        rename_session(&watcher, &inbox_id, INBOX_TITLE).await;
        starter.load_session(&inbox_id, Vec::new()).await.unwrap();

        // The prompt fixture clears the prompting connection's update buffer, so only the
        // watcher's pre-prompt baseline stays valid.
        let watcher_updates_before = updates_for(&watcher, &inbox_id).len();

        // The fixture's `prompt` output collects notifications from every session on the
        // connection, so it also shows the inbox chunks received on this connection.
        let output = sender
            .prompt("wake up the inbox chat", PermissionDecision::AllowOnce)
            .await
            .unwrap();
        assert!(
            output.text.contains("Message delivered."),
            "sender turn must finish, got {:?}",
            output.text
        );

        let (watcher_inbox, starter_inbox) = tokio::join!(
            wait_for_inbox_idle(&watcher, &inbox_id, watcher_updates_before),
            wait_for_inbox_idle(&starter, &inbox_id, 0),
        );

        for (all, before, label) in [
            (&watcher_inbox, watcher_updates_before, "watcher"),
            (&starter_inbox, 0, "starter"),
        ] {
            let updates = &all[before..];

            // Busy is announced before any chunk, and idle after the last chunk. Usage
            // updates from opening the session may still arrive just before the turn.
            let busy_index = updates
                .iter()
                .position(|notification| {
                    matches!(active_run_id(&notification.update), Some(Some(_)))
                })
                .unwrap_or_else(|| {
                    panic!(
                        "{label}: inbox run never announced busy, got {:?}",
                        updates.iter().map(|n| &n.update).collect::<Vec<_>>()
                    )
                });
            assert!(
                updates[..busy_index]
                    .iter()
                    .all(|notification| chunk_text(&notification.update).is_none()
                        && active_run_id(&notification.update) != Some(None)),
                "{label}: no chunk or idle may arrive before busy"
            );
            let idle_index = updates[busy_index..]
                .iter()
                .position(|notification| matches!(active_run_id(&notification.update), Some(None)))
                .map(|offset| busy_index + offset)
                .unwrap_or_else(|| panic!("{label}: inbox run never became idle"));
            assert!(
                updates[busy_index + 1..idle_index]
                    .iter()
                    .all(|notification| active_run_id(&notification.update).is_none()),
                "{label}: busy must be announced once, idle only at the end"
            );
            assert!(
                updates[idle_index + 1..]
                    .iter()
                    .all(|notification| chunk_text(&notification.update).is_none()),
                "{label}: idle must arrive after the final chunk"
            );

            let chunks: Vec<_> = updates[..idle_index]
                .iter()
                .filter_map(|notification| chunk_text(&notification.update))
                .collect();
            assert_eq!(
                chunks
                    .iter()
                    .filter(|chunk| chunk.contains("hello from sender"))
                    .count(),
                1,
                "{label}: incoming agent message must be shown exactly once, got {chunks:?}"
            );
            assert_eq!(
                chunks
                    .iter()
                    .filter(|chunk| chunk.as_str() == "Hello back from the inbox.")
                    .count(),
                1,
                "{label}: reply chunks must arrive exactly once, got {chunks:?}"
            );
            let message_index = chunks
                .iter()
                .position(|chunk| chunk.contains("hello from sender"))
                .unwrap();
            let reply_index = chunks
                .iter()
                .position(|chunk| chunk.as_str() == "Hello back from the inbox.")
                .unwrap();
            assert!(
                message_index < reply_index,
                "{label}: agent message must arrive before the reply"
            );
        }

        // The foreground turn in the sender chat still streams once through the
        // prompting connection only: its chunks are never duplicated on the watcher.
        let sender_chunks: Vec<_> = updates_for(&starter, &sender_id)
            .iter()
            .filter_map(|notification| chunk_text(&notification.update))
            .collect();
        assert_eq!(
            sender_chunks
                .iter()
                .filter(|chunk| chunk.as_str() == "Message delivered.")
                .count(),
            1,
            "foreground prompt must produce exactly one reply stream, got {sender_chunks:?}"
        );
        assert!(
            sender_chunks
                .iter()
                .all(|chunk| !chunk.contains("Hello back from the inbox.")),
            "background reply must not leak into the sender chat: {sender_chunks:?}"
        );
        assert!(
            updates_for(&watcher, &sender_id)
                .iter()
                .all(|notification| chunk_text(&notification.update).is_none()),
            "watcher must not receive updates for a session it does not have open"
        );

        // Idle means the run is gone from the shared registry too.
        for _ in 0..300 {
            if session_active_run_id(&watcher, &inbox_id).await.is_none() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("session info still reports the inbox chat as busy after idle");
    });
}
