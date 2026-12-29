//! Restore's file half. A durable hold precedes live writes; only this invocation
//! may reverse those writes. Restart never interprets the inventory as work.
use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};

use anyhow::{ensure, Context, Result};
use cap_std::fs::MetadataExt;
use rusqlite::Transaction;
use serde::Serialize;
use tempfile::TempDir;
use xxhash_rust::xxh3::Xxh3;

use crate::{dirs::QumaDirs, server_transition::RESTORE_RECOVERY_FILE, spt::scoped::ScopedDir};

pub(super) struct FileChange {
    pub root: PathBuf,
    pub relative: PathBuf,
    pub backup_relative: Option<PathBuf>,
    pub keep_shared: bool,
}

impl FileChange {
    pub(super) fn target(&self) -> PathBuf {
        self.root.join(&self.relative)
    }
}

#[derive(Serialize)]
struct SavedFile {
    path: PathBuf,
    hash: String,
    size: i64,
}

#[derive(Serialize)]
struct Entry {
    destination: PathBuf,
    original: Option<SavedFile>,
    replacement: Option<SavedFile>,
    displaced: PathBuf,
}

#[derive(Default)]
struct Published {
    displaced: bool,
    installed: bool,
}

pub(super) struct RestoreFiles {
    installation: ScopedDir,
    backup_id: i64,
    entries: Vec<Entry>,
    new_directories: BTreeSet<PathBuf>,
    retired_directories: BTreeSet<PathBuf>,
    staging: BTreeMap<PathBuf, TempDir>,
    files: BTreeMap<PathBuf, (String, i64)>,
}

impl RestoreFiles {
    pub(super) fn prepare(
        dirs: &QumaDirs,
        backup_id: i64,
        backup: &ScopedDir,
        changes: Vec<FileChange>,
    ) -> Result<Self> {
        let installation = ScopedDir::open(&dirs.root)?;
        let changes = distinct_changes(dirs, backup, changes)?;
        let mut plan = Self {
            installation,
            backup_id,
            entries: Vec::new(),
            new_directories: BTreeSet::new(),
            retired_directories: BTreeSet::new(),
            staging: BTreeMap::new(),
            files: BTreeMap::new(),
        };
        for (destination, change) in changes {
            plan.stage(dirs, backup, destination, change)?;
        }
        Ok(plan)
    }

    /// Source of file hashes for SQL bookkeeping: the exact staged payload.
    pub(super) fn file(&self, root: &Path, relative: &Path) -> Result<(&str, i64)> {
        let (hash, size) = self
            .files
            .get(&root.join(relative))
            .context("restore payload not prepared")?;
        Ok((hash, *size))
    }

    fn workspace(&mut self, dirs: &QumaDirs, root: &Path) -> Result<PathBuf> {
        use std::os::unix::fs::PermissionsExt;

        let mut scope = root.strip_prefix(&dirs.root)?.to_owned();
        while !scope.as_os_str().is_empty() {
            match self.installation.entry_type(&scope)? {
                Some(kind) if kind.is_dir() => break,
                Some(_) => anyhow::bail!("restore root is not a directory"),
                None => {
                    scope.pop();
                }
            }
        }
        let work = match self.staging.entry(scope.clone()) {
            std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::btree_map::Entry::Vacant(entry) => entry.insert(
                tempfile::Builder::new()
                    .prefix(".quma-restore-files-")
                    .permissions(std::fs::Permissions::from_mode(0o700))
                    .tempdir_in(dirs.root.join(&scope))?,
            ),
        };
        Ok(work.path().strip_prefix(&dirs.root)?.to_owned())
    }

    fn stage(
        &mut self,
        dirs: &QumaDirs,
        backup: &ScopedDir,
        destination: PathBuf,
        change: FileChange,
    ) -> Result<()> {
        self.installation
            .require_unaliased_directories(&destination)?;
        let has_original = match self.installation.entry_type(&destination)? {
            Some(kind) if kind.is_file() => true,
            Some(_) => anyhow::bail!(
                "restore destination is not a regular file: {}",
                destination.display()
            ),
            None => false,
        };
        if change.backup_relative.is_none() && (!has_original || change.keep_shared) {
            return Ok(());
        }
        let work = self.workspace(dirs, &change.root)?;
        let index = self.entries.len();
        let original = has_original
            .then(|| {
                copy_payload(
                    &self.installation,
                    &destination,
                    &self.installation,
                    work.join(format!("original-{index}")),
                )
            })
            .transpose()?;
        let replacement = change
            .backup_relative
            .as_ref()
            .map(|path| {
                copy_payload(
                    backup,
                    path,
                    &self.installation,
                    work.join(format!("replacement-{index}")),
                )
            })
            .transpose()?;
        if let Some(file) = &replacement {
            self.files
                .insert(change.target(), (file.hash.clone(), file.size));
        }
        if change.keep_shared {
            ensure!(
                original.as_ref().zip(replacement.as_ref()).is_some_and(|(a,b)| a.hash == b.hash && a.size == b.size),
                "restore would replace a different file still owned by another installed mod or addon: {}", destination.display()
            );
            // Shared, byte-identical files don't need publication. Remove their
            // staging files so the next entry can reuse this inventory index.
            for file in original.iter().chain(&replacement) {
                self.installation.remove_file(&file.path)?;
            }
            return Ok(());
        }
        if replacement.is_some() {
            for directory in destination
                .ancestors()
                .skip(1)
                .filter(|path| !path.as_os_str().is_empty())
            {
                if let Some(kind) = self.installation.entry_type(directory)? {
                    ensure!(
                        kind.is_dir(),
                        "restore parent is not a directory: {}",
                        directory.display()
                    );
                    break;
                }
                self.new_directories.insert(directory.to_owned());
            }
        } else {
            let root = change.root.strip_prefix(&dirs.root)?;
            self.retired_directories.extend(
                destination
                    .ancestors()
                    .skip(1)
                    .take_while(|directory| *directory != root)
                    .map(Path::to_owned),
            );
        }
        self.entries.push(Entry {
            destination,
            original,
            replacement,
            displaced: work.join(format!("displaced-{index}")),
        });
        Ok(())
    }

    fn arm(&mut self, dirs: &QumaDirs) -> Result<Vec<PathBuf>> {
        let workspaces: Vec<_> = self
            .staging
            .values()
            .map(|work| Ok(work.path().strip_prefix(&dirs.root)?.to_owned()))
            .collect::<Result<_>>()?;
        for work in &workspaces {
            self.installation.sync_directory(work)?;
            self.installation.sync_directory(parent(work))?;
        }
        let inventory = serde_json::to_vec_pretty(&serde_json::json!({
            "version": 1,
            "backup_id": self.backup_id,
            "entries": self.entries,
            "originally_absent_directories": self.new_directories,
            "workspaces": workspaces,
        }))?;
        let mut marker = self
            .installation
            .create_private_file(Path::new(RESTORE_RECOVERY_FILE))?;
        // From here on even a panic, failed flush or failed reversal must not
        // make TempDir drop the only recovery inventory.
        for work in std::mem::take(&mut self.staging).into_values() {
            let _ = work.keep();
        }
        marker.write_all(&inventory)?;
        marker.sync_all()?;
        self.installation.sync_directory(Path::new(""))?;
        Ok(workspaces)
    }

    fn disarm(&self, workspaces: Vec<PathBuf>) -> Result<()> {
        self.installation
            .remove_file(Path::new(RESTORE_RECOVERY_FILE))?;
        self.installation.sync_directory(Path::new(""))?;
        for path in workspaces {
            if let Err(error) = self.installation.remove_restore_workspace(&path) {
                tracing::warn!(err = %error, workspace = %path.display(), "Restore settled but private workspace cleanup failed");
            }
        }
        Ok(())
    }

    /// `reversed` is true only when SQL explicitly rolled back, file undo
    /// succeeded, and the operator hold was retired. A caller may reconcile
    /// the publication to its verified prior state only in that case.
    pub(super) fn publish_and_commit(
        self,
        dirs: &QumaDirs,
        tx: Transaction<'_>,
        committed: &mut bool,
        reversed: &mut bool,
    ) -> Result<()> {
        self.publish_with_status(dirs, tx, committed, reversed, |_| Ok(()))
    }

    #[cfg(test)]
    fn publish_with(
        self,
        dirs: &QumaDirs,
        tx: Transaction<'_>,
        checkpoint: impl FnMut(Checkpoint) -> Result<()>,
    ) -> Result<()> {
        let mut committed = false;
        let mut reversed = false;
        self.publish_with_status(dirs, tx, &mut committed, &mut reversed, checkpoint)
    }

    fn publish_with_status(
        mut self,
        dirs: &QumaDirs,
        tx: Transaction<'_>,
        committed: &mut bool,
        reversed: &mut bool,
        mut checkpoint: impl FnMut(Checkpoint) -> Result<()>,
    ) -> Result<()> {
        if self.entries.is_empty() {
            tx.commit()?;
            *committed = true;
            return Ok(());
        }
        let synchronous: i64 = tx.pragma_query_value(None, "synchronous", |row| row.get(0))?;
        ensure!(
            synchronous >= 2,
            "Restore requires durable SQLite commits (synchronous FULL or EXTRA)"
        );
        let recovery = || {
            format!(
                "Restore recovery required; retain {} and its private workspaces",
                RESTORE_RECOVERY_FILE
            )
        };
        let workspaces = self.arm(dirs).with_context(|| {
            format!("could not prepare durable Restore recovery; if present retain {RESTORE_RECOVERY_FILE}")
        })?;
        let mut done: Vec<Published> = (0..self.entries.len())
            .map(|_| Published::default())
            .collect();
        let mut created = Vec::new();
        let live = self.publish(&mut done, &mut created, &mut checkpoint);
        let error = match live {
            Ok(()) => match tx.execute_batch("COMMIT") {
                Ok(()) => {
                    *committed = true;
                    self.prune_retired_directories();
                    return self
                        .disarm(workspaces)
                        .context("Restore committed; could not retire recovery inventory");
                }
                Err(error) if tx.is_autocommit() => return Err(error).with_context(recovery),
                Err(error) => {
                    anyhow::Error::from(error).context("failed to commit Restore database changes")
                }
            },
            Err(error) => error,
        };
        // A COMMIT that returned an error with the transaction already closed
        // is ambiguous. Only reverse files after an explicit verified rollback.
        tx.rollback().with_context(recovery)?;
        self.undo(&done, &created, &mut checkpoint)
            .with_context(|| format!("{}; initial failure: {error:#}", recovery()))?;
        self.disarm(workspaces)
            .context("Restore rolled back; could not retire recovery inventory")?;
        *reversed = true;
        Err(error)
    }

    fn publish(
        &self,
        done: &mut [Published],
        created: &mut Vec<PathBuf>,
        checkpoint: &mut impl FnMut(Checkpoint) -> Result<()>,
    ) -> Result<()> {
        // BTreeSet path order puts directories before their descendants.
        for path in &self.new_directories {
            self.installation.create_directory(path)?;
            created.push(path.clone());
            self.installation.sync_directory(parent(path))?;
        }
        for (entry, progress) in self.entries.iter().zip(done) {
            self.installation
                .require_unaliased_directories(&entry.destination)?;
            if entry.original.is_some() {
                self.installation
                    .rename_entry(&entry.destination, &entry.displaced)?;
                progress.displaced = true;
            } else {
                ensure!(
                    self.installation.entry_type(&entry.destination)?.is_none(),
                    "restore destination appeared during preparation"
                );
            }
            if let Some(file) = &entry.replacement {
                self.installation
                    .rename_entry(&file.path, &entry.destination)?;
                progress.installed = true;
            }
            self.sync_entry(entry)?;
            checkpoint(Checkpoint::Published)?;
        }
        Ok(())
    }

    fn undo(
        &self,
        done: &[Published],
        created: &[PathBuf],
        checkpoint: &mut impl FnMut(Checkpoint) -> Result<()>,
    ) -> Result<()> {
        for (entry, progress) in self.entries.iter().zip(done).rev() {
            if !progress.displaced && !progress.installed {
                continue;
            }
            checkpoint(Checkpoint::Undoing)?;
            self.installation
                .require_unaliased_directories(&entry.destination)?;
            if progress.displaced {
                self.installation
                    .rename_entry(&entry.displaced, &entry.destination)?;
            } else {
                self.installation.remove_file(&entry.destination)?;
            }
            self.sync_entry(entry)?;
        }
        for path in created.iter().rev() {
            self.installation.remove_empty_directory(path)?;
            self.installation.sync_directory(parent(path))?;
        }
        Ok(())
    }

    fn prune_retired_directories(&self) {
        // Best-effort, after commit only. Never remove a directory that still
        // holds someone else's files, and no directory removal needs undo.
        for path in self.retired_directories.iter().rev() {
            if self.installation.remove_empty_directory(path).is_err() {
                continue;
            }
            if let Err(error) = self.installation.sync_directory(parent(path)) {
                tracing::warn!(err = %error, "could not sync empty directory cleanup after Restore");
            }
        }
    }

    fn sync_entry(&self, entry: &Entry) -> Result<()> {
        self.installation
            .sync_directory(parent(&entry.destination))?;
        self.installation.sync_directory(parent(&entry.displaced))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Checkpoint {
    Published,
    Undoing,
}

fn parent(path: &Path) -> &Path {
    path.parent().unwrap_or_else(|| Path::new(""))
}

fn distinct_changes(
    dirs: &QumaDirs,
    backup: &ScopedDir,
    changes: Vec<FileChange>,
) -> Result<BTreeMap<PathBuf, FileChange>> {
    let mut result = BTreeMap::<PathBuf, FileChange>::new();
    for change in changes {
        let target = change.target();
        let path = target.strip_prefix(&dirs.root)?.to_owned();
        let first = path
            .iter()
            .next()
            .and_then(|name| name.to_str())
            .context("missing or invalid Restore destination")?;
        ensure!(
            !first.starts_with(".quma-restore-")
                && !matches!(
                    first,
                    ".quma-server-transition.lock"
                        | "quartermaster.db"
                        | "quartermaster.db-wal"
                        | "quartermaster.db-shm"
                        | "quartermaster.db-journal"
                ),
            "refusing to restore an installation control file"
        );
        match result.entry(path) {
            std::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert(change);
            }
            std::collections::btree_map::Entry::Occupied(mut entry) => {
                let previous = entry.get_mut();
                if let Some(source) = change.backup_relative {
                    if let Some(other) = &previous.backup_relative {
                        ensure!(
                            other == &source || same_payload(backup, other, &source)?,
                            "ambiguous Restore sources for {}",
                            target.display()
                        );
                    } else {
                        previous.backup_relative = Some(source);
                    }
                }
                previous.keep_shared |= change.keep_shared;
            }
        }
    }
    for (from, to) in result.keys().zip(result.keys().skip(1)) {
        ensure!(
            !to.starts_with(from),
            "overlapping Restore file destinations"
        );
    }
    Ok(result)
}

fn same_payload(scope: &ScopedDir, a: &Path, b: &Path) -> Result<bool> {
    let a = source_file(scope, a)?;
    let b = source_file(scope, b)?;
    if a.metadata()?.permissions() != b.metadata()?.permissions() {
        return Ok(false);
    }
    let mut a = BufReader::new(a);
    let mut b = BufReader::new(b);
    loop {
        let left = a.fill_buf()?;
        let right = b.fill_buf()?;
        let common = left.len().min(right.len());
        if common == 0 {
            return Ok(left.is_empty() && right.is_empty());
        }
        if left[..common] != right[..common] {
            return Ok(false);
        }
        a.consume(common);
        b.consume(common);
    }
}

pub(super) fn source_file(source: &ScopedDir, path: &Path) -> Result<std::fs::File> {
    source.require_unaliased_directories(path)?;
    let metadata = source
        .entry_metadata(path)
        .with_context(|| format!("read Restore input {}", path.display()))?;
    // Don't open a database inode aliased into a file tree while SQLite owns
    // its POSIX locks. Restore inputs must be independent regular files.
    ensure!(
        metadata.is_file() && metadata.nlink() == 1,
        "Restore input must be a regular file with one link: {}",
        path.display()
    );
    source.read_file(path)
}

fn copy_payload(
    source: &ScopedDir,
    from: &Path,
    target: &ScopedDir,
    path: PathBuf,
) -> Result<SavedFile> {
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt};
    let mut input = source_file(source, from)?;
    let mode = input.metadata()?.mode();
    let mut output = target.create_private_file(&path)?;
    let mut hash = Xxh3::new();
    let mut size = 0i64;
    let mut buffer = [0u8; 16 * 1024];
    loop {
        let read = input.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        output.write_all(&buffer[..read])?;
        hash.update(&buffer[..read]);
        size = size
            .checked_add(i64::try_from(read)?)
            .context("Restore file too large")?;
    }
    output.set_permissions(std::fs::Permissions::from_mode(mode & 0o777))?;
    output.sync_all()?;
    Ok(SavedFile {
        path,
        hash: format!("{:032x}", hash.digest128()),
        size,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server_transition::TransitionGuard;

    fn seed(dirs: &QumaDirs) {
        std::fs::create_dir(dirs.root.join("source")).unwrap();
        std::fs::write(dirs.root.join("source/replacement"), "new payload").unwrap();
        std::fs::write(dirs.root.join("watched"), "original payload").unwrap();
    }

    fn fixture(dirs: &QumaDirs) -> RestoreFiles {
        let source = ScopedDir::open(&dirs.root.join("source")).unwrap();
        let changes = ["watched", "z/absent"].map(|relative| FileChange {
            root: dirs.root.clone(),
            relative: relative.into(),
            backup_relative: Some("replacement".into()),
            keep_shared: false,
        });
        RestoreFiles::prepare(dirs, 12, &source, changes.into()).unwrap()
    }

    fn verify_recovery_custody(dirs: &QumaDirs) {
        use std::os::unix::fs::PermissionsExt;
        let marker = dirs.root.join(RESTORE_RECOVERY_FILE);
        let inventory: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&marker).unwrap()).unwrap();
        assert_eq!(
            std::fs::metadata(&marker).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let entries = inventory["entries"].as_array().unwrap();
        assert_eq!(entries[0]["destination"], "watched");
        assert_eq!(entries[1]["destination"], "z/absent");
        assert!(entries[1]["original"].is_null());
        let original = dirs
            .root
            .join(entries[0]["original"]["path"].as_str().unwrap());
        assert_eq!(std::fs::read(original).unwrap(), b"original payload");
        let workspace = dirs.root.join(inventory["workspaces"][0].as_str().unwrap());
        assert_eq!(
            std::fs::metadata(workspace).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert!(TransitionGuard::try_acquire(dirs)
            .unwrap_err()
            .to_string()
            .contains("Restore recovery"));
    }

    #[test]
    fn late_file_error_reverses_publication_and_clears_hold_only_if_undo_succeeds() {
        for undo_error in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let dirs = QumaDirs::from_legacy(root.path().into());
            seed(&dirs);
            let guard = TransitionGuard::try_acquire(&dirs).unwrap();
            let mut db = rusqlite::Connection::open_in_memory().unwrap();
            db.execute_batch("CREATE TABLE probe (value TEXT); INSERT INTO probe VALUES('old');")
                .unwrap();
            let tx = db.transaction().unwrap();
            tx.execute("UPDATE probe SET value = 'new'", []).unwrap();
            let error = fixture(&dirs)
                .publish_with(&dirs, tx, |point| match point {
                    Checkpoint::Published => {
                        Err(std::io::Error::other("fixture late write error").into())
                    }
                    Checkpoint::Undoing if undo_error => {
                        Err(std::io::Error::other("fixture reversal error").into())
                    }
                    Checkpoint::Undoing => Ok(()),
                })
                .unwrap_err();
            assert!(format!("{error:#}").contains("fixture late write error"));
            assert_eq!(
                db.query_row::<String, _, _>("SELECT value FROM probe", [], |row| row.get(0))
                    .unwrap(),
                "old"
            );
            drop(guard);
            if undo_error {
                assert_eq!(
                    std::fs::read(dirs.root.join("watched")).unwrap(),
                    b"new payload"
                );
                verify_recovery_custody(&dirs);
            } else {
                assert_eq!(
                    std::fs::read(dirs.root.join("watched")).unwrap(),
                    b"original payload"
                );
                assert!(!dirs.root.join("z").exists());
                assert!(!dirs.root.join(RESTORE_RECOVERY_FILE).exists());
                assert!(TransitionGuard::try_acquire(&dirs).is_ok());
            }
        }
    }

    #[test]
    fn abruptly_exited_restore_retains_its_inventory_and_blocks_new_ownership() {
        let root = tempfile::tempdir().unwrap();
        let dirs = QumaDirs::from_legacy(root.path().into());
        seed(&dirs);
        let db = crate::db::Database::open(&dirs.db_path()).unwrap();
        db.conn()
            .execute_batch(
                "CREATE TABLE restore_probe (value TEXT); INSERT INTO restore_probe VALUES('old');",
            )
            .unwrap();
        drop(db);
        let exit = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "backup::restore_files::tests::exit_after_first_publication",
                "--ignored",
            ])
            .env("QUMA_TEST_OWNED_RESTORE_ROOT", &dirs.root)
            .status()
            .unwrap();
        assert_eq!(exit.code(), Some(77));
        assert_eq!(
            std::fs::read(dirs.root.join("watched")).unwrap(),
            b"new payload"
        );
        assert!(!dirs.root.join("z/absent").exists());
        let db = crate::db::Database::open(&dirs.db_path()).unwrap();
        assert_eq!(
            db.conn()
                .query_row::<String, _, _>("SELECT value FROM restore_probe", [], |row| row.get(0))
                .unwrap(),
            "old"
        );
        verify_recovery_custody(&dirs);
    }

    #[test]
    #[ignore = "child of the owned, disposable Restore interruption test"]
    fn exit_after_first_publication() {
        let dirs = QumaDirs::from_legacy(
            std::env::var_os("QUMA_TEST_OWNED_RESTORE_ROOT")
                .unwrap()
                .into(),
        );
        let _guard = TransitionGuard::try_acquire(&dirs).unwrap();
        let db = crate::db::Database::open(&dirs.db_path()).unwrap();
        let tx = db.conn().unchecked_transaction().unwrap();
        tx.execute("UPDATE restore_probe SET value = 'new'", [])
            .unwrap();
        fixture(&dirs)
            .publish_with(&dirs, tx, |point| {
                assert!(point == Checkpoint::Published);
                std::process::exit(77); // No SQLite/Rust destructors; parent checks recovery custody.
            })
            .unwrap();
    }
}
