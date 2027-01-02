//! A foreground prompt streams to every connection with the session open, exactly once.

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

fn busy_run_id(updates: &[SessionNotification]) -> Option<String> {
    updates.iter().find_map(|n| match active_run_id(&n.update) {
        Some(Some(id)) => Some(id),
        _ => None,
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

/// Texts of user chunks the server marked as a steer (`_meta.goose.steer`).
fn steer_texts(updates: &[SessionNotification]) -> Vec<String> {
    updates
        .iter()
        .filter_map(|notification| {
            let SessionUpdate::UserMessageChunk(chunk) = &notification.update else {
                return None;
            };
            let is_steer = chunk.meta.as_ref()?.get("goose")?.get("steer")?.as_bool()?;
            let ContentBlock::Text(text) = &chunk.content else {
                return None;
            };
            is_steer.then(|| text.text.clone())
        })
        .collect()
}

async fn wait_for_idle(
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
            "timed out waiting for {session_id} to become idle, since update {since}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn wait_for_busy(connection: &AcpServerConnection, session_id: &str) -> String {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        if let Some(run_id) = busy_run_id(&updates_for(connection, session_id)) {
            return run_id;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "run never went busy"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Busy, the streamed reply `"2"` and idle, each exactly once, from `updates[before]`.
fn assert_one_live_turn(updates: &[SessionNotification], before: usize, label: &str) {
    let updates = &updates[before..];
    let busy_index = updates
        .iter()
        .position(|notification| matches!(active_run_id(&notification.update), Some(Some(_))))
        .unwrap_or_else(|| panic!("{label}: foreground run never announced busy"));
    assert!(
        updates[..busy_index]
            .iter()
            .all(|notification| chunk_text(&notification.update).is_none()),
        "{label}: no chunk may arrive before busy"
    );
    let idle_index = updates[busy_index..]
        .iter()
        .position(|notification| matches!(active_run_id(&notification.update), Some(None)))
        .map(|offset| busy_index + offset)
        .unwrap_or_else(|| panic!("{label}: foreground run never became idle"));
    let count_run = |want_idle: bool| {
        updates
            .iter()
            .filter(|n| match active_run_id(&n.update) {
                Some(Some(_)) => !want_idle,
                Some(None) => want_idle,
                None => false,
            })
            .count()
    };
    assert_eq!(count_run(false), 1, "{label}: busy must be announced once");
    assert_eq!(count_run(true), 1, "{label}: idle must be announced once");

    let replies = updates[..idle_index]
        .iter()
        .filter_map(|notification| chunk_text(&notification.update))
        .filter(|chunk| chunk == "2")
        .count();
    assert_eq!(replies, 1, "{label}: reply must be streamed once");
    assert!(
        updates[idle_index + 1..]
            .iter()
            .filter_map(|notification| chunk_text(&notification.update))
            .all(|chunk| chunk.as_str() != "2"),
        "{label}: the reply must not be streamed again after idle"
    );
}

/// Busy, then the steer chunk exactly once, marked `_meta.goose.steer`.
fn assert_steer_once(updates: &[SessionNotification], label: &str) {
    let busy = updates
        .iter()
        .position(|n| matches!(active_run_id(&n.update), Some(Some(_))))
        .unwrap_or_else(|| panic!("{label}: run never announced busy"));
    let steers: Vec<_> = updates
        .iter()
        .enumerate()
        .filter(|(_, n)| chunk_text(&n.update).as_deref() == Some("steer now"))
        .collect();
    assert_eq!(steers.len(), 1, "{label}: the steer arrives exactly once");
    assert!(busy < steers[0].0, "{label}: busy comes before the steer");
    assert_eq!(
        steer_texts(updates),
        vec!["steer now".to_string()],
        "{label}: the steer is marked _meta.goose.steer"
    );
}

#[test]
#[serial]
fn foreground_prompt_streams_to_every_open_connection_exactly_once() {
    write_acp_global_config();
    run_test(async {
        let openai = OpenAiFixture::new_unordered(
            vec![(
                "what is 1+1".to_string(),
                include_str!("acp_test_data/openai_basic.txt"),
            )],
            Arc::new(IgnoreSessionId),
        )
        .await;
        let (mut starter, mut watcher) =
            AcpServerConnection::new_pair(TestConnectionConfig::default(), openai).await;

        let SessionData { mut session, .. } = starter.new_session().await.unwrap();
        let session_id = session.session_id().0.to_string();

        watcher.load_session(&session_id, Vec::new()).await.unwrap();
        let watcher_updates_before = updates_for(&watcher, &session_id).len();

        let output = session
            .prompt("what is 1+1", PermissionDecision::Cancel)
            .await
            .unwrap();
        assert!(
            output.text.contains("2"),
            "prompt must finish, got {:?}",
            output.text
        );

        let (watcher_updates, starter_updates) = tokio::join!(
            wait_for_idle(&watcher, &session_id, watcher_updates_before),
            wait_for_idle(&starter, &session_id, 0),
        );

        assert_one_live_turn(&watcher_updates, watcher_updates_before, "watcher");
        assert_one_live_turn(&starter_updates, 0, "prompting connection");
    });
}

async fn steer_fixture() -> OpenAiFixture {
    OpenAiFixture::with_response_delay(
        vec![
            (
                "start work".to_string(),
                include_str!("acp_test_data/openai_steer_first.txt"),
            ),
            (
                "steer now".to_string(),
                include_str!("acp_test_data/openai_steer_second.txt"),
            ),
        ],
        Arc::new(IgnoreSessionId),
        Duration::from_millis(500),
    )
    .await
}

#[derive(Clone, Copy)]
enum SteerVia {
    Service,
    Acp,
}

/// Starts a delayed turn on the starter, steers it through `via`, and checks that both
/// connections get busy, then the steer chunk once and marked, then idle.
async fn steer_turn(via: SteerVia) {
    let openai = steer_fixture().await;
    let (mut starter, mut watcher) =
        AcpServerConnection::new_pair(TestConnectionConfig::default(), openai).await;
    let SessionData { session: mut s, .. } = starter.new_session().await.unwrap();
    let session_id = s.session_id().0.to_string();
    watcher.load_session(&session_id, Vec::new()).await.unwrap();
    let before = updates_for(&watcher, &session_id).len();

    let prompt =
        tokio::spawn(async move { s.prompt("start work", PermissionDecision::Cancel).await });
    let run_id = wait_for_busy(&starter, &session_id).await;
    match via {
        SteerVia::Service => {
            let steer = goose::conversation::message::Message::user().with_text("steer now");
            assert!(starter
                .services()
                .steer_if_active(&session_id, steer)
                .await
                .unwrap());
        }
        SteerVia::Acp => {
            send_custom(
                starter.cx(),
                "_goose/unstable/session/steer",
                serde_json::json!({
                    "sessionId": session_id,
                    "expectedRunId": run_id,
                    "prompt": [{ "type": "text", "text": "steer now" }]
                }),
            )
            .await
            .unwrap();
        }
    }
    prompt.await.unwrap().unwrap();

    let watcher_updates = wait_for_idle(&watcher, &session_id, before).await;
    let starter_updates = wait_for_idle(&starter, &session_id, 0).await;
    assert_steer_once(&watcher_updates[before..], "watcher");
    assert_steer_once(&starter_updates, "prompting connection");
}

#[test]
#[serial]
fn a_service_steer_reaches_every_connection_once() {
    write_acp_global_config();
    run_test(steer_turn(SteerVia::Service));
}

#[test]
#[serial]
fn an_acp_steer_reaches_every_connection_once() {
    write_acp_global_config();
    run_test(steer_turn(SteerVia::Acp));
}
