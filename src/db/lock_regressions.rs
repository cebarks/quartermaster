use super::{lock_audit, Database};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

fn writer_fixture() -> (tempfile::TempDir, PathBuf, Database) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("locks.db");
    let writer = Database::open(&path).unwrap();
    writer
        .conn()
        .execute_batch(
            "CREATE TABLE lock_probe(id INTEGER PRIMARY KEY); INSERT INTO lock_probe VALUES(1);",
        )
        .unwrap();
    (dir, path, writer)
}

fn sidecar(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(suffix);
    name.into()
}

fn rows(conn: &rusqlite::Connection) -> Vec<i64> {
    let mut statement = conn
        .prepare("SELECT id FROM lock_probe ORDER BY id")
        .unwrap();
    let result = statement.query_map([], |row| row.get(0)).unwrap();
    result.collect::<rusqlite::Result<Vec<i64>>>().unwrap()
}

fn identity(path: &Path) -> (u64, u64) {
    let metadata = std::fs::symlink_metadata(path).expect("live sidecar must remain named");
    (metadata.dev(), metadata.ino())
}

#[test]
fn read_only_open_preserves_process_locks() {
    let (_dir, path, writer) = writer_fixture();
    assert!(
        lock_audit::holds_sqlite_locks(&path),
        "healthy writer precondition"
    );
    let reader = Database::open_read_only(&path).unwrap();
    assert!(
        lock_audit::holds_sqlite_locks(&path),
        "opener released process locks"
    );
    drop(reader);
    assert!(
        lock_audit::holds_sqlite_locks(&path),
        "reader drop released writer locks"
    );
    drop(writer);
}

#[test]
fn hard_link_refusal_preserves_process_locks() {
    let (dir, path, _writer) = writer_fixture();
    std::fs::hard_link(&path, dir.path().join("alias.db")).unwrap();
    assert!(
        lock_audit::holds_sqlite_locks(&path),
        "healthy writer precondition"
    );
    assert!(
        Database::open_read_only(&path).is_err(),
        "aliased MAIN must refuse"
    );
    assert!(
        lock_audit::holds_sqlite_locks(&path),
        "metadata refusal released process locks"
    );
}

#[test]
fn missing_shm_refusal_preserves_main_lock() {
    let (_dir, path, _writer) = writer_fixture();
    let shm = sidecar(&path, "-shm");
    std::fs::remove_file(&shm).unwrap();
    assert!(
        !lock_audit::locks_held_on(&path).is_empty(),
        "healthy MAIN precondition"
    );
    assert!(
        Database::open_read_only(&path).is_err(),
        "missing SHM must refuse"
    );
    assert!(!shm.exists(), "refusal created a missing sidecar");
    assert!(
        !lock_audit::locks_held_on(&path).is_empty(),
        "sidecar refusal released MAIN locks"
    );
}

#[test]
fn sqlite_peer_child() {
    let Some(path) = std::env::var_os("QUMA_TEST_LOCK_PEER_PATH") else {
        return;
    };
    let (expected, next) = match std::env::var("QUMA_TEST_LOCK_PEER_MODE").unwrap().as_str() {
        "first" => (vec![1], 2),
        "second" => (vec![1, 2, 3], 4),
        mode => panic!("unexpected peer mode: {mode}"),
    };
    let conn = rusqlite::Connection::open(Path::new(&path)).unwrap();
    conn.busy_timeout(std::time::Duration::from_secs(3))
        .unwrap();
    assert_eq!(rows(&conn), expected, "peer must see prior committed rows");
    conn.execute_batch("BEGIN IMMEDIATE").unwrap();
    conn.execute("INSERT INTO lock_probe VALUES(?1)", [next])
        .unwrap();
    conn.execute_batch("COMMIT").unwrap();
    drop(conn);
    println!("PEER_COMMITTED={next}");
}

fn peer(path: &Path, mode: &str, committed: i64) {
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "db::lock_regressions::sqlite_peer_child",
            "--nocapture",
        ])
        .env("QUMA_TEST_LOCK_PEER_PATH", path)
        .env("QUMA_TEST_LOCK_PEER_MODE", mode)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "peer failed: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        String::from_utf8_lossy(&output.stdout).contains(&format!("PEER_COMMITTED={committed}"))
    );
}

#[test]
fn read_only_open_keeps_live_wal_against_peer_close() {
    let (_dir, path, writer) = writer_fixture();
    assert!(
        lock_audit::holds_sqlite_locks(&path),
        "healthy writer precondition"
    );
    let wal = sidecar(&path, "-wal");
    let shm = sidecar(&path, "-shm");
    let original_wal = identity(&wal);
    let original_shm = identity(&shm);
    let reader = Database::open_read_only(&path).unwrap();
    peer(&path, "first", 2);
    assert_eq!(identity(&wal), original_wal, "peer replaced the live WAL");
    assert_eq!(identity(&shm), original_shm, "peer replaced the live SHM");
    assert_eq!(rows(reader.conn()), vec![1, 2]);
    writer
        .conn()
        .execute("INSERT INTO lock_probe VALUES(3)", [])
        .unwrap();
    peer(&path, "second", 4);
    assert_eq!(rows(writer.conn()), vec![1, 2, 3, 4]);
    assert_eq!(rows(reader.conn()), vec![1, 2, 3, 4]);
    let checkpoint: (i64, i64, i64) = writer
        .conn()
        .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })
        .unwrap();
    assert_eq!(
        checkpoint,
        (0, 0, 0),
        "checkpoint must finish without busy readers"
    );
    drop(reader);
    drop(writer);
    let fresh = rusqlite::Connection::open(&path).unwrap();
    let integrity: Vec<String> = fresh
        .prepare("PRAGMA integrity_check")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(integrity, vec!["ok"]);
    assert_eq!(rows(&fresh), vec![1, 2, 3, 4]);
}

fn assert_sidecar_refusals(suffix: &str) {
    for (case, write_bits) in [
        ("symlink", 0),
        ("hardlink", 0),
        ("group-writable", 0o020),
        ("world-writable", 0o002),
        ("nonregular", 0),
    ] {
        let (dir, path, _writer) = writer_fixture();
        let target = sidecar(&path, suffix);
        let saved = dir.path().join("saved-sidecar");
        match case {
            "symlink" => {
                std::fs::rename(&target, &saved).unwrap();
                std::os::unix::fs::symlink(&saved, &target).unwrap();
            }
            "hardlink" => std::fs::hard_link(&target, &saved).unwrap(),
            "group-writable" | "world-writable" => {
                let mode = std::fs::metadata(&target).unwrap().mode();
                std::fs::set_permissions(
                    &target,
                    std::fs::Permissions::from_mode(mode | write_bits),
                )
                .unwrap();
            }
            "nonregular" => {
                std::fs::rename(&target, &saved).unwrap();
                std::fs::create_dir(&target).unwrap();
            }
            _ => unreachable!(),
        }
        assert!(
            Database::open_read_only(&path).is_err(),
            "must refuse {case} {suffix}"
        );
    }
}

#[test]
fn read_only_refuses_unsafe_wal() {
    assert_sidecar_refusals("-wal");
}

#[test]
fn read_only_refuses_unsafe_shm() {
    assert_sidecar_refusals("-shm");
}
