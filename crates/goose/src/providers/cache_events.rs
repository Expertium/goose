use serde_json::{json, Value};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::config::paths::Paths;

const MAX_EVENT_LOG_BYTES: u64 = 5 * 1024 * 1024;

pub(crate) fn record_cache_event(event: &str, details: Value) {
    let path = Paths::in_state_dir("logs").join("cache_events.jsonl");
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if path
        .metadata()
        .map(|metadata| metadata.len() > MAX_EVENT_LOG_BYTES)
        .unwrap_or(false)
    {
        let rotated = path.with_file_name("cache_events.1.jsonl");
        let _ = fs::remove_file(&rotated);
        let _ = fs::rename(&path, &rotated);
    }
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs_f64())
        .unwrap_or_default();
    let line = json!({
        "timestamp": timestamp,
        "session_id": crate::session_context::current_session_id().unwrap_or_default(),
        "event": event,
        "details": details,
    });
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(&path) {
        let _ = writeln!(file, "{line}");
    }
}
