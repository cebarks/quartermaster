pub mod addons;
pub mod backups;
pub mod convoy;
#[allow(dead_code)]
pub(crate) mod headless_publication;
pub mod headless_stats;
pub(crate) mod lock_audit;
pub mod logs;
pub mod mods;
pub mod notes;
pub(crate) mod queue_admission;
pub(crate) mod queue_claims;
pub mod queue_review;
pub mod raids;
pub mod rbac;
pub mod requests;
pub mod schema;
pub mod users;

use std::path::Path;

use rusqlite::Connection;

pub struct Database {
    conn: Connection,
    // Device/inode identity captured when the SQLite connection was opened.
    // This complements HasMoved, whose Unix VFS check compares inode only.
    identity: Option<(u64, u64)>,
    in_memory: bool,
}

static PARKED: std::sync::OnceLock<parking_lot::Mutex<Vec<std::fs::File>>> =
    std::sync::OnceLock::new();

pub(crate) fn parked_descriptor_count() -> usize {
    PARKED.get().map(|parked| parked.lock().len()).unwrap_or(0)
}

/// Raw validation descriptors bypass SQLite's deferred-close bookkeeping.
/// Park on every exit: closing any descriptor for an inode cancels all of
/// this process's POSIX locks on it, including live SQLite connections' locks.
struct ParkOnDrop(Option<std::fs::File>);

impl ParkOnDrop {
    fn file(&self) -> &std::fs::File {
        self.0
            .as_ref()
            .expect("validation file is parked only on drop")
    }

    fn file_mut(&mut self) -> &mut std::fs::File {
        self.0
            .as_mut()
            .expect("validation file is parked only on drop")
    }
}

impl Drop for ParkOnDrop {
    fn drop(&mut self) {
        if let Some(file) = self.0.take() {
            PARKED.get_or_init(Default::default).lock().push(file);
        }
    }
}

impl Database {
    /// Share a single SQLite read view across metadata queries, including concurrent writers.
    #[allow(dead_code)] // Convoy v2 mounts only in the ephemeral service for now.
    pub(crate) fn read_snapshot<T>(
        &self,
        capture: impl FnOnce() -> rusqlite::Result<T>,
    ) -> rusqlite::Result<T> {
        let transaction = self.conn.unchecked_transaction()?;
        let captured = capture()?;
        transaction.commit()?;
        Ok(captured)
    }

    /// SQL-readonly reader: no migrations, RBAC, payload or sidecar creation.
    /// WAL requires BOTH existing WAL and SHM. Native SQLite reader-lock/SHM
    /// bookkeeping is allowed. The database namespace must remain stable while
    /// this connection is in use (ordinary SQLite concurrent writers are fine).
    /// Missing sidecars, rollback journals and aliased/unsafe namespaces refuse.
    /// The raw MAIN descriptor is parked for process lifetime, even on errors:
    /// closing it would cancel this process's live SQLite POSIX locks. Sidecars
    /// are never raw-opened; validated lstat identities are checked before and
    /// after SQLite opens. This is startup/offline-only, not a per-request API.
    pub fn open_read_only(path: &Path) -> rusqlite::Result<Self> {
        use std::io::Read;
        use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
        let invalid = || rusqlite::Error::InvalidPath(path.to_owned());
        let io_error = |e| rusqlite::Error::ToSqlConversionFailure(Box::new(e));
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let absolute = std::path::absolute(parent).map_err(io_error)?;
        let mut probe = std::path::PathBuf::new();
        for component in absolute.components() {
            probe.push(component);
            if std::fs::symlink_metadata(&probe)
                .map_err(io_error)?
                .file_type()
                .is_symlink()
            {
                return Err(invalid());
            }
        }
        let directory = std::fs::metadata(parent).map_err(io_error)?;
        // SAFETY: geteuid has no memory preconditions.
        if directory.uid() != unsafe { libc::geteuid() } || directory.mode() & 0o022 != 0 {
            return Err(invalid());
        }
        let validate = |m: &std::fs::Metadata| -> rusqlite::Result<()> {
            // SAFETY: geteuid has no memory preconditions.
            if !m.is_file()
                || m.nlink() != 1
                || m.uid() != unsafe { libc::geteuid() }
                || m.mode() & 0o022 != 0
            {
                return Err(invalid());
            }
            Ok(())
        };
        let mut main = ParkOnDrop(Some(
            std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(path)
                .map_err(io_error)?,
        ));
        let metadata = main.file().metadata().map_err(io_error)?;
        validate(&metadata)?;
        let identity = (metadata.dev(), metadata.ino());
        let mut header = [0u8; 20];
        main.file_mut().read_exact(&mut header).map_err(io_error)?;
        if &header[..16] != b"SQLite format 3\0" {
            return Err(invalid());
        }
        let sidecar = |suffix: &str| {
            let mut name = path.as_os_str().to_os_string();
            name.push(suffix);
            std::path::PathBuf::from(name)
        };
        let exists = |p: &Path| -> rusqlite::Result<bool> {
            match std::fs::symlink_metadata(p) {
                Ok(_) => Ok(true),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
                Err(e) => Err(io_error(e)),
            }
        };
        if exists(&sidecar("-journal"))? {
            return Err(invalid());
        }
        let mut inspected = vec![(path.to_owned(), metadata)];
        if header[18] == 2 || header[19] == 2 {
            for suffix in ["-wal", "-shm"] {
                let name = sidecar(suffix);
                let metadata = std::fs::symlink_metadata(&name).map_err(io_error)?;
                validate(&metadata)?;
                inspected.push((name, metadata));
            }
        } else if exists(&sidecar("-wal"))? || exists(&sidecar("-shm"))? {
            return Err(invalid());
        }
        let conn = Connection::open_with_flags(
            path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        // Join the real WAL before comparing the descriptor-pinned MAIN and
        // both sidecar snapshots against their current namespace identities.
        conn.query_row("PRAGMA schema_version", [], |r| r.get::<_, i64>(0))?;
        for (name, before) in inspected {
            let current = std::fs::symlink_metadata(name).map_err(io_error)?;
            if before.dev() != current.dev() || before.ino() != current.ino() {
                return Err(invalid());
            }
        }
        let current = std::fs::metadata(parent).map_err(io_error)?;
        if current.dev() != directory.dev() || current.ino() != directory.ino() {
            return Err(invalid());
        }
        Ok(Self {
            conn,
            identity: Some(identity),
            in_memory: false,
        })
    }

    /// Open an existing database for guarded recovery without creating files or
    /// applying migrations. The caller must already hold the installation T.
    pub(crate) fn open_existing_without_migration(path: &Path) -> rusqlite::Result<Self> {
        let conn = Connection::open_with_flags(
            path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        let identity = std::fs::symlink_metadata(path)
            .map(|metadata| {
                use std::os::unix::fs::MetadataExt;
                (metadata.dev(), metadata.ino())
            })
            .map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?;
        Ok(Self {
            conn,
            identity: Some(identity),
            in_memory: false,
        })
    }

    /// Open a blocking worker connection only after binding it to this live
    /// application connection. The worker never creates or migrates a database:
    /// it must be the same stationary, unaliased installation inode as `self`.
    /// The application mutex is held only while this check and open complete.
    #[cfg(unix)]
    pub(crate) fn open_worker_from(&self, expected_path: &Path) -> rusqlite::Result<Self> {
        use std::os::unix::fs::MetadataExt;

        let invalid = || rusqlite::Error::InvalidPath(expected_path.to_owned());
        let expected = std::path::absolute(expected_path)
            .map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?;
        let connection_path = self
            .conn
            .path()
            .filter(|path| !path.is_empty())
            .ok_or_else(invalid)?;
        let opened = std::path::absolute(connection_path)
            .map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?;
        if opened != expected {
            return Err(invalid());
        }

        let validate_parent = |path: &Path| -> rusqlite::Result<()> {
            let parent = path.parent().unwrap_or(Path::new("."));
            let absolute_parent = std::path::absolute(parent)
                .map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?;
            let mut current = std::path::PathBuf::new();
            for component in absolute_parent.components() {
                current.push(component);
                if std::fs::symlink_metadata(&current)
                    .map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?
                    .file_type()
                    .is_symlink()
                {
                    return Err(invalid());
                }
            }
            Ok(())
        };
        validate_parent(&expected)?;

        let identity = |path: &Path| -> rusqlite::Result<(u64, u64)> {
            let metadata = std::fs::symlink_metadata(path)
                .map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?;
            if !metadata.file_type().is_file()
                || metadata.nlink() != 1
                || metadata.uid() != unsafe { libc::geteuid() }
                || metadata.mode() & 0o022 != 0
            {
                return Err(invalid());
            }
            Ok((metadata.dev(), metadata.ino()))
        };
        let original_before = identity(&expected)?;
        if self.identity != Some(original_before) {
            return Err(invalid());
        }

        let mut original_moved = -1;
        self.conn.file_control(
            rusqlite::DEFAULT_NAME,
            rusqlite::FileControl::HasMoved(&mut original_moved),
        )?;
        if original_moved != 0 {
            return Err(invalid());
        }

        let worker = Self::open_existing_without_migration(&expected)?;
        worker.conn.pragma_update(None, "foreign_keys", "ON")?;
        let foreign_keys: i64 = worker
            .conn
            .pragma_query_value(None, "foreign_keys", |row| row.get(0))?;
        let busy_timeout: i64 = worker
            .conn
            .pragma_query_value(None, "busy_timeout", |row| row.get(0))?;
        if foreign_keys != 1 || busy_timeout != 5000 {
            return Err(invalid());
        }

        let mut worker_moved = -1;
        worker.conn.file_control(
            rusqlite::DEFAULT_NAME,
            rusqlite::FileControl::HasMoved(&mut worker_moved),
        )?;
        let worker_path = worker
            .conn
            .path()
            .filter(|path| !path.is_empty())
            .ok_or_else(invalid)
            .and_then(|path| {
                std::path::absolute(path)
                    .map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))
            })?;
        let worker_after = identity(&expected)?;
        let original_after = identity(&expected)?;
        if worker_moved != 0
            || worker_path != expected
            || worker.identity != Some(worker_after)
            || self.identity != Some(original_after)
            || original_before != worker_after
            || original_before != original_after
        {
            return Err(invalid());
        }

        let mut original_moved_after = -1;
        self.conn.file_control(
            rusqlite::DEFAULT_NAME,
            rusqlite::FileControl::HasMoved(&mut original_moved_after),
        )?;
        if original_moved_after != 0 {
            return Err(invalid());
        }

        Ok(worker)
    }

    /// In-memory and unsupported non-POSIX connections cannot be safely bound
    /// to a path-based worker. Keep direct in-memory APIs on their original
    /// connection instead of accepting an unverified replacement.
    #[cfg(not(unix))]
    pub(crate) fn open_worker_from(&self, expected_path: &Path) -> rusqlite::Result<Self> {
        Err(rusqlite::Error::InvalidPath(expected_path.to_owned()))
    }

    /// Open a file-backed database, configure pragmas, and run migrations.
    pub fn open(path: &Path) -> rusqlite::Result<Self> {
        let conn = Connection::open(path)?;
        Self::configure_and_migrate(conn)
    }

    #[allow(dead_code)] // used by integration tests
    pub fn open_in_memory() -> rusqlite::Result<Self> {
        let conn = Connection::open_in_memory()?;
        let mut database = Self::configure_and_migrate(conn)?;
        database.in_memory = true;
        Ok(database)
    }

    pub fn begin_transaction(&self) -> rusqlite::Result<rusqlite::Transaction<'_>> {
        self.conn.unchecked_transaction()
    }

    #[allow(dead_code)] // used by integration tests
    pub fn conn(&self) -> &Connection {
        &self.conn
    }

    pub(crate) fn is_in_memory(&self) -> bool {
        self.in_memory
    }

    fn configure_and_migrate(conn: Connection) -> rusqlite::Result<Self> {
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "busy_timeout", 5000)?;
        conn.pragma_update(None, "foreign_keys", "ON")?;

        schema::run_migrations(&conn)?;
        rbac::sync_builtin_role_permissions(&conn)?;

        let identity = conn
            .path()
            .filter(|path| !path.is_empty())
            .map(Path::new)
            .map(std::fs::symlink_metadata)
            .transpose()
            .map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?
            .map(|metadata| {
                use std::os::unix::fs::MetadataExt;
                (metadata.dev(), metadata.ino())
            });
        Ok(Self {
            conn,
            identity,
            in_memory: false,
        })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod lock_regressions;

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests;

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod exclusion_regressions {
    use super::Database;

    #[test]
    fn exclusion_omitted_group_member_is_ungrouped() {
        let db = Database::open_in_memory().unwrap();
        let id = db
            .insert_mod(None, None, "EternalCycle", None, "1", "local", None, None)
            .unwrap();
        db.save_groups_atomic(&[(
            "No Headless".into(),
            "no-headless".into(),
            "optional".into(),
            true,
            vec![id],
        )])
        .unwrap();
        assert!(crate::ops::is_excluded_from_headless(&db, id));
        db.save_groups_atomic(&[(
            "No Headless".into(),
            "no-headless".into(),
            "optional".into(),
            true,
            vec![],
        )])
        .unwrap();
        assert_eq!(db.get_mod(id).unwrap().unwrap().group_id, None);
        assert!(!crate::ops::is_excluded_from_headless(&db, id));
    }

    #[test]
    fn wal_crash_fixture_child() {
        if let Some(path) = std::env::var_os("QUMA_TEST_WAL_CRASH_PATH") {
            let db = Database::open(std::path::Path::new(&path)).unwrap();
            db.conn()
                .execute("CREATE TABLE crash_probe(value INTEGER)", [])
                .unwrap();
            db.conn()
                .execute("INSERT INTO crash_probe VALUES (19)", [])
                .unwrap();
            std::process::exit(0); // deliberately leave real committed WAL/SHM
        }
    }

    #[test]
    fn read_only_crashed_wal_and_missing_sidecar_states() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("crash.db");
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "db::exclusion_regressions::wal_crash_fixture_child",
            ])
            .env("QUMA_TEST_WAL_CRASH_PATH", &path)
            .output()
            .unwrap();
        assert!(child.status.success());
        let before = std::fs::read(&path).unwrap();
        let wal = tmp.path().join("crash.db-wal");
        let wal_before = std::fs::read(&wal).unwrap();
        let reader = Database::open_read_only(&path).unwrap();
        assert_eq!(
            reader
                .conn()
                .query_row("SELECT value FROM crash_probe", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            19
        );
        drop(reader);
        assert_eq!(std::fs::read(&path).unwrap(), before);
        assert_eq!(std::fs::read(&wal).unwrap(), wal_before);
        std::fs::remove_file(tmp.path().join("crash.db-shm")).unwrap();
        assert!(Database::open_read_only(&path).is_err());
        assert!(!tmp.path().join("crash.db-shm").exists());
        std::fs::remove_file(wal).unwrap();
        assert!(Database::open_read_only(&path).is_err());
        assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 1);
    }

    #[test]
    fn read_only_refuses_missing_wal_sidecars_before_creation() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("wal.db");
        let writer = Database::open(&path).unwrap();
        writer
            .conn()
            .execute("CREATE TABLE wal_read_probe(value INTEGER)", [])
            .unwrap();
        writer
            .conn()
            .execute("INSERT INTO wal_read_probe VALUES (7)", [])
            .unwrap();
        let shm = path.with_file_name("wal.db-shm");
        // Disposable fixture only: keep the writer's inode alive but remove its name.
        std::fs::remove_file(&shm).unwrap();
        assert!(Database::open_read_only(&path).is_err());
        assert!(!shm.exists());
    }

    #[test]
    fn read_only_live_wal_sees_commits_and_never_creates_sidecars() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("wal.db");
        let writer = Database::open(&path).unwrap();
        writer
            .conn()
            .execute("CREATE TABLE wal_read_probe(value INTEGER)", [])
            .unwrap();
        writer
            .conn()
            .execute("INSERT INTO wal_read_probe VALUES (7)", [])
            .unwrap();
        let before: Vec<_> = std::fs::read_dir(tmp.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        let reader = Database::open_read_only(&path).unwrap();
        let tx = reader.begin_transaction().unwrap();
        assert_eq!(
            reader
                .conn()
                .query_row("SELECT SUM(value) FROM wal_read_probe", [], |r| r
                    .get::<_, i64>(0))
                .unwrap(),
            7
        );
        writer
            .conn()
            .execute("INSERT INTO wal_read_probe VALUES (8)", [])
            .unwrap();
        assert_eq!(
            reader
                .conn()
                .query_row("SELECT SUM(value) FROM wal_read_probe", [], |r| r
                    .get::<_, i64>(0))
                .unwrap(),
            7
        );
        tx.commit().unwrap();
        assert_eq!(
            reader
                .conn()
                .query_row("SELECT SUM(value) FROM wal_read_probe", [], |r| r
                    .get::<_, i64>(0))
                .unwrap(),
            15
        );
        let after: Vec<_> = std::fs::read_dir(tmp.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(before, after);
    }

    #[test]
    fn exclusion_read_only_open_does_not_migrate_or_sync_rbac() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("old.db");
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch("CREATE TABLE sentinel(value TEXT); INSERT INTO sentinel VALUES ('untouched'); PRAGMA user_version=1;").unwrap();
        drop(conn);
        let before = std::fs::read(&path).unwrap();
        let db = Database::open_read_only(&path).unwrap();
        let version: i64 = db
            .conn()
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        assert_eq!(version, 1);
        assert!(db
            .conn()
            .execute("INSERT INTO sentinel VALUES ('write')", [])
            .is_err());
        drop(db);
        assert_eq!(std::fs::read(&path).unwrap(), before);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }
}
