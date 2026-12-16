use serde_json::{json, Value};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::providers::utils::LogDir;

const MAX_EVENT_LOG_BYTES: u64 = 5 * 1024 * 1024;
static WRITE_LOCK: Mutex<()> = Mutex::new(());

pub(crate) fn record_cache_event(event: &str, details: Value) {
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs_f64())
        .unwrap_or_default();
    let line = json!({
        "timestamp": timestamp,
        "session_id": crate::session_context::current_session_id().unwrap_or_default(),
        "event": event,
        "details": details,
    })
    .to_string();
    let _guard = WRITE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let _ = LogDir::open_private()
        .and_then(|dir| dir.append_line("cache_events.jsonl", &line, MAX_EVENT_LOG_BYTES));
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use serial_test::serial;
    use std::fs;
    use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
    use std::path::Path;

    fn mode(path: &Path) -> u32 {
        fs::symlink_metadata(path).unwrap().mode() & 0o777
    }

    fn with_path_root(test: impl FnOnce(&Path)) {
        let root = tempfile::tempdir().unwrap();
        let _env = env_lock::lock_env([("GOOSE_PATH_ROOT", Some(root.path().to_str().unwrap()))]);
        test(root.path());
    }

    #[test]
    #[serial]
    fn events_are_written_to_owner_only_log_files() {
        with_path_root(|root| {
            record_cache_event("daemon_started", json!({"ok": true}));

            let logs_dir = root.join("state/logs");
            let event_file = logs_dir.join("cache_events.jsonl");
            assert_eq!(mode(&logs_dir), 0o700);
            assert_eq!(mode(&event_file), 0o600);
            let text = fs::read_to_string(event_file).unwrap();
            assert!(text.contains("\"event\":\"daemon_started\""), "{text}");
        });
    }

    #[test]
    #[serial]
    fn permissive_existing_event_log_is_tightened_and_kept() {
        with_path_root(|root| {
            let logs_dir = root.join("state/logs");
            fs::create_dir_all(&logs_dir).unwrap();
            fs::set_permissions(&logs_dir, fs::Permissions::from_mode(0o755)).unwrap();
            let event_file = logs_dir.join("cache_events.jsonl");
            fs::write(&event_file, "old\n").unwrap();
            fs::set_permissions(&event_file, fs::Permissions::from_mode(0o644)).unwrap();

            record_cache_event("compaction_summary", json!({"ok": true}));

            assert_eq!(mode(&logs_dir), 0o700);
            assert_eq!(mode(&event_file), 0o600);
            assert!(fs::read_to_string(event_file).unwrap().starts_with("old\n"));
        });
    }

    #[test]
    #[serial]
    fn symlinked_log_directory_is_refused_and_its_target_is_untouched() {
        with_path_root(|root| {
            let outside = tempfile::tempdir().unwrap();
            fs::set_permissions(outside.path(), fs::Permissions::from_mode(0o755)).unwrap();
            fs::create_dir_all(root.join("state")).unwrap();
            symlink(outside.path(), root.join("state/logs")).unwrap();

            record_cache_event("daemon_started", json!({}));

            assert_eq!(mode(outside.path()), 0o755);
            assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 0);
        });
    }

    #[test]
    #[serial]
    fn symlinked_event_log_is_refused_and_its_target_is_untouched() {
        with_path_root(|root| {
            let logs_dir = root.join("state/logs");
            fs::create_dir_all(&logs_dir).unwrap();
            let outside = root.join("outside.txt");
            fs::write(&outside, "secret").unwrap();
            fs::set_permissions(&outside, fs::Permissions::from_mode(0o644)).unwrap();
            symlink(&outside, logs_dir.join("cache_events.jsonl")).unwrap();

            record_cache_event("daemon_started", json!({}));

            assert_eq!(mode(&outside), 0o644);
            assert_eq!(fs::read_to_string(&outside).unwrap(), "secret");
        });
    }

    #[test]
    #[serial]
    fn hard_linked_event_log_is_refused_and_left_unchanged() {
        with_path_root(|root| {
            let logs_dir = root.join("state/logs");
            fs::create_dir_all(&logs_dir).unwrap();
            let outside = root.join("outside.txt");
            fs::write(&outside, "secret").unwrap();
            fs::hard_link(&outside, logs_dir.join("cache_events.jsonl")).unwrap();

            record_cache_event("daemon_started", json!({}));

            assert_eq!(fs::metadata(&outside).unwrap().nlink(), 2);
            assert_eq!(fs::read_to_string(&outside).unwrap(), "secret");
        });
    }
}
