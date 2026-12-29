#![allow(clippy::unwrap_used)]

use super::warn_if_locks_missing;
use crate::db::Database;
use parking_lot::Mutex;
use serde_json::Value;
use std::io::Write;
use std::path::Path;
use std::sync::Arc;

#[derive(Clone)]
struct LogBuffer(Arc<Mutex<Vec<u8>>>);

impl Write for LogBuffer {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn capture<T>(operation: impl FnOnce() -> T) -> (T, Vec<Value>) {
    let buffer = LogBuffer(Arc::new(Mutex::new(Vec::new())));
    let writer = buffer.clone();
    let subscriber = tracing_subscriber::fmt()
        .json()
        .without_time()
        .with_ansi(false)
        .with_max_level(tracing::Level::TRACE)
        .with_writer(move || writer.clone())
        .finish();
    let result = tracing::subscriber::with_default(subscriber, operation);
    let bytes = buffer.0.lock();
    let events = std::str::from_utf8(&bytes)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    (result, events)
}

fn audit_event<'a>(events: &'a [Value], path: &Path) -> &'a Value {
    events
        .iter()
        .find(|event| event["fields"]["db_path"] == path.display().to_string())
        .expect("database lock audit event must identify the database path")
}

#[test]
fn publisher_start_runs_the_database_lock_audit() {
    let fixture = crate::convoy::publisher::test_sync::Fixture::new();
    let path = fixture.dirs.db_path();
    let (publisher, events) = capture(|| fixture.publisher());
    let event = audit_event(&events, &path);
    assert_eq!(event["level"], "INFO");
    assert_eq!(event["fields"]["locks_present"], true);
    assert!(event["fields"]["parked_descriptors"].as_u64().unwrap() >= 2);
    assert!(crate::db::lock_audit::holds_sqlite_locks(&path));
    drop(publisher);
}

#[test]
fn tripwire_reports_live_holder_and_logs_descriptor_total() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("held.db");
    let _db = Database::open(&path).unwrap();
    let (healthy, events) = capture(|| warn_if_locks_missing(&path));
    assert!(
        healthy,
        "live WAL holder must have both inode locks; captured events: {events:#?}"
    );
    let event = audit_event(&events, &path);
    assert_eq!(event["level"], "INFO");
    assert_eq!(event["fields"]["locks_present"], true);
    assert!(event["fields"]["parked_descriptors"].is_u64());
}

#[test]
fn tripwire_logs_error_for_closed_and_absent_files() {
    let dir = tempfile::tempdir().unwrap();
    let closed = dir.path().join("closed.db");
    drop(Database::open(&closed).unwrap());
    for path in [closed, dir.path().join("absent.db")] {
        let (healthy, events) = capture(|| warn_if_locks_missing(&path));
        assert!(
            !healthy,
            "no holder must report missing locks without panicking"
        );
        let event = audit_event(&events, &path);
        assert_eq!(event["level"], "ERROR");
        assert_eq!(event["fields"]["locks_present"], false);
        assert_eq!(event["fields"]["main_locks"], "[]");
        assert_eq!(event["fields"]["shm_locks"], "[]");
    }
}
