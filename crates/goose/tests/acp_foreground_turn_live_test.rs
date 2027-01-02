//! A foreground prompt streams to every connection that has the session open (the
//! desktop UI included) exactly once, in order: busy, chunks, idle.

#![recursion_limit = "256"]
#[allow(dead_code)]
#[path = "acp_common_tests/mod.rs"]
mod common_tests;

use std::sync::{Arc, LazyLock};
use std::time::Duration;

use agent_client_protocol::schema::v1::{ContentBlock, SessionNotification, SessionUpdate};
use common_tests::fixtures::server::AcpServerConnection;
use common_tests::fixtures::{
    run_test, Connection, OpenAiFixture, PermissionDecision, Session, SessionData,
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

/// The busy announcement, the streamed reply `"2"` and the idle announcement, in that
/// order, each exactly once, starting at `updates[before]`.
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

        // The starter creates the session and will prompt it.
        let SessionData { mut session, .. } = starter.new_session().await.unwrap();
        let session_id = session.session_id().0.to_string();

        // The watcher opens the same session, like the desktop UI following a session
        // that another client drives.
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

#[test]
#[serial]
fn a_steer_reaches_the_watcher_exactly_once_after_busy() {
    write_acp_global_config();
    run_test(async {
        let openai = OpenAiFixture::with_response_delay(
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
        .await;
        let (mut starter, mut watcher) =
            AcpServerConnection::new_pair(TestConnectionConfig::default(), openai).await;
        let SessionData { mut session, .. } = starter.new_session().await.unwrap();
        let session_id = session.session_id().0.to_string();
        watcher.load_session(&session_id, Vec::new()).await.unwrap();
        let before = updates_for(&watcher, &session_id).len();

        let services = starter.services();
        let prompt = tokio::spawn(async move {
            session
                .prompt("start work", PermissionDecision::Cancel)
                .await
        });
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        while !updates_for(&starter, &session_id)
            .iter()
            .any(|n| matches!(active_run_id(&n.update), Some(Some(_))))
        {
            assert!(tokio::time::Instant::now() < deadline, "no busy");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let steer = goose::conversation::message::Message::user().with_text("steer now");
        assert!(services.steer_if_active(&session_id, steer).await.unwrap());
        prompt.await.unwrap().unwrap();

        let updates = wait_for_idle(&watcher, &session_id, before).await;
        let busy = updates
            .iter()
            .position(|n| matches!(active_run_id(&n.update), Some(Some(_))));
        let steer: Vec<_> = updates
            .iter()
            .enumerate()
            .filter(|(_, n)| chunk_text(&n.update).as_deref() == Some("steer now"))
            .map(|(index, _)| index)
            .collect();
        assert_eq!(steer.len(), 1, "the watcher sees the steer exactly once");
        assert!(busy.is_some_and(|busy| busy < steer[0]), "busy first");
    });
}
