use std::collections::HashSet;
use std::fs::{self, File};
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};

use crate::db::Database;
use crate::dirs::QumaDirs;
use crate::spt::scoped::{relative_path, ScopedDir};

#[cfg(test)]
static AFTER_READ: parking_lot::Mutex<
    std::collections::BTreeMap<std::path::PathBuf, Box<dyn FnOnce() + Send>>,
> = parking_lot::Mutex::new(std::collections::BTreeMap::new());

/// Trust current bytes for selected queued legacy hashes; unavailable files remain pending.
pub(crate) fn rebaseline_selected_hashes(
    db: &Database,
    dirs: &QumaDirs,
    selected: &[i64],
    transition: &crate::server_transition::TransitionGuard,
) -> Result<usize> {
    transition.validate(dirs)?;
    anyhow::ensure!(!selected.is_empty(), "select at least one pending file");
    let selected_ids: std::collections::BTreeSet<_> = selected.iter().copied().collect();
    anyhow::ensure!(
        selected_ids.len() == selected.len(),
        "duplicate selected file ID"
    );
    anyhow::ensure!(
        db.certification_dirty_reason()?.is_none(),
        "dirty publication state blocks legacy hash rebaselining"
    );
    let mut expected = db.headless_publication()?.stamp;
    let pending = db.pending_file_rehashes()?;
    let selected_pending: Vec<_> = pending
        .into_iter()
        .filter(|(file, _)| selected_ids.contains(&file.id))
        .collect();
    anyhow::ensure!(
        selected_pending.len() == selected.len(),
        "selected file is no longer a pending legacy record"
    );
    for (file, _) in &selected_pending {
        anyhow::ensure!(
            db.pending_rehash_owner_is_valid(file.id)?,
            "selected file {} has missing or ambiguous ownership",
            file.id
        );
    }
    let mut rebaselined = 0;
    for (file, disabled) in selected_pending {
        let recovered = (|| -> Result<_> {
            let relative = relative_path(&file.file_path)?;
            let mut source = open_visible_file(dirs, &relative, disabled)?;
            let before = source.metadata()?;
            use std::os::unix::fs::MetadataExt;
            anyhow::ensure!(
                before.is_file() && before.nlink() == 1,
                "source is not a single-link regular file"
            );
            let size = i64::try_from(before.len()).context("file size exceeds SQLite range")?;
            let hash = crate::spt::mods::compute_reader_hash(&mut source)?;
            #[cfg(test)]
            if let Some(hook) = AFTER_READ.lock().remove(&dirs.spt_server.join(&relative)) {
                hook();
            }
            anyhow::ensure!(
                same_identity(&before, &source.metadata()?),
                "source changed while hashing"
            );
            let mut current = open_visible_file(dirs, &relative, disabled)?;
            anyhow::ensure!(
                same_identity(&before, &current.metadata()?),
                "source changed after hashing"
            );
            anyhow::ensure!(
                crate::spt::mods::compute_reader_hash(&mut current)? == hash,
                "source bytes changed after hashing"
            );
            anyhow::ensure!(
                same_identity(&before, &current.metadata()?),
                "source changed during verification"
            );
            Ok((hash, size))
        })();
        match recovered {
            Ok((hash, size)) => {
                if let Some((lineage, revision)) = db
                    .complete_file_rehash(&file, disabled, &hash, Some(size), &expected)
                    .context("failed to complete pending file rehash")?
                {
                    anyhow::ensure!(
                        lineage == expected.lineage,
                        "source lineage changed during rebaseline"
                    );
                    expected.revision = revision;
                    rebaselined += 1;
                }
            }
            Err(error) => {
                tracing::warn!(
                    file_id = file.id,
                    path = %file.file_path,
                    err = %error,
                    "legacy file hash remains pending"
                );
            }
        }
    }
    if rebaselined > 0 {
        tracing::info!(
            files = rebaselined,
            "rebaselined legacy file hashes from current files"
        );
    }
    Ok(rebaselined)
}

fn same_identity(a: &std::fs::Metadata, b: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    (
        a.dev(),
        a.ino(),
        a.nlink(),
        a.len(),
        a.mtime(),
        a.mtime_nsec(),
        a.ctime(),
        a.ctime_nsec(),
    ) == (
        b.dev(),
        b.ino(),
        b.nlink(),
        b.len(),
        b.mtime(),
        b.mtime_nsec(),
        b.ctime(),
        b.ctime_nsec(),
    )
}

#[cfg(test)]
fn rebaseline_pending_hashes(db: &Database, dirs: &QumaDirs) -> Result<usize> {
    let ids: Vec<_> = db
        .pending_file_rehashes()?
        .iter()
        .map(|(file, _)| file.id)
        .collect();
    if ids.is_empty() {
        return Ok(0);
    }
    let transition = crate::server_transition::TransitionGuard::try_acquire(dirs)?;
    rebaseline_selected_hashes(db, dirs, &ids, &transition)
}

#[cfg(test)]
fn rebaseline_selected_for_test(db: &Database, dirs: &QumaDirs, ids: &[i64]) -> Result<usize> {
    let transition = crate::server_transition::TransitionGuard::try_acquire(dirs)?;
    rebaseline_selected_hashes(db, dirs, ids, &transition)
}

fn is_not_found(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<std::io::Error>()
        .is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound)
}

#[derive(Default)]
struct ProtectedDatabaseSources {
    paths: HashSet<PathBuf>,
    inodes: HashSet<(u64, u64)>,
}

impl ProtectedDatabaseSources {
    fn load(dirs: &QumaDirs) -> Result<Self> {
        use std::os::unix::fs::MetadataExt;

        let db_path = dirs.db_path();
        let parent = db_path
            .parent()
            .context("database path has no parent")?
            .canonicalize()?;
        let name = db_path
            .file_name()
            .context("database path has no filename")?;
        let mut protected = Self::default();
        for suffix in ["", "-shm", "-wal"] {
            let mut component = name.to_os_string();
            component.push(suffix);
            let path = parent.join(component);
            protected.paths.insert(path.clone());
            match fs::metadata(&path) {
                Ok(metadata) => {
                    protected.inodes.insert((metadata.dev(), metadata.ino()));
                    if let Ok(canonical) = fs::canonicalize(&path) {
                        protected.paths.insert(canonical);
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
        Ok(protected)
    }

    fn contains(&self, path: &Path, metadata: &fs::Metadata) -> bool {
        use std::os::unix::fs::MetadataExt;
        self.paths.contains(path) || self.inodes.contains(&(metadata.dev(), metadata.ino()))
    }
}

enum LayerSourceMetadata {
    Missing,
    Whiteout,
    Regular(fs::Metadata),
}

fn preflight_layer_source(
    root: &Path,
    layer: &ScopedDir,
    relative: &Path,
    protected_db: &ProtectedDatabaseSources,
) -> Result<LayerSourceMetadata> {
    use std::os::unix::fs::MetadataExt;

    let resolved = layer.resolve(relative)?;
    let scope_root = root.canonicalize()?;
    let candidate = scope_root.join(&resolved);
    if protected_db.paths.contains(&candidate) {
        bail!("tracked file aliases a protected SQLite database path");
    }
    let metadata = match fs::symlink_metadata(&candidate) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(LayerSourceMetadata::Missing)
        }
        Err(error) => return Err(error.into()),
    };
    if metadata.file_type().is_symlink() {
        bail!("tracked source changed during metadata preflight");
    }
    if protected_db.contains(&candidate, &metadata) {
        bail!("tracked file aliases a protected SQLite database inode");
    }
    if !metadata.is_file() {
        if layer.is_native_whiteout(&resolved)? {
            return Ok(LayerSourceMetadata::Whiteout);
        }
        bail!("effective source is not a regular file");
    }
    anyhow::ensure!(metadata.nlink() == 1, "effective source is hard-linked");
    layer.verify_identity()?;
    Ok(LayerSourceMetadata::Regular(metadata))
}

fn open_visible_file(dirs: &QumaDirs, relative: &Path, disabled: bool) -> Result<File> {
    let protected_db = ProtectedDatabaseSources::load(dirs)?;
    let roots = if disabled {
        vec![dirs.disabled_dir()]
    } else if dirs.is_legacy() {
        vec![dirs.spt_server.clone()]
    } else {
        vec![
            dirs.runtime_upper(),
            dirs.mod_overlay(),
            dirs.spt_server.clone(),
        ]
    };
    for root in roots {
        let layer = match ScopedDir::open(&root) {
            Ok(layer) => layer,
            Err(error) if is_not_found(&error) => continue,
            Err(error) => return Err(error),
        };
        match preflight_layer_source(&root, &layer, relative, &protected_db)? {
            LayerSourceMetadata::Missing => {
                if layer.blocks_lower_layer(relative)? {
                    bail!("tracked file is hidden by an upper layer");
                }
            }
            LayerSourceMetadata::Whiteout => {
                bail!("tracked file is hidden by an overlay whiteout");
            }
            LayerSourceMetadata::Regular(expected) => match layer.read_overlay_file(relative) {
                Ok(Some(file)) => {
                    anyhow::ensure!(
                        same_identity(&expected, &file.metadata()?),
                        "source changed between metadata preflight and open"
                    );
                    return Ok(file);
                }
                Ok(None) => bail!("tracked file is hidden by an overlay whiteout"),
                Err(error) if is_not_found(&error) => {
                    if layer.blocks_lower_layer(relative)? {
                        bail!("tracked file is hidden by an upper layer");
                    }
                }
                Err(error) => return Err(error),
            },
        }
    }
    bail!("tracked file is unavailable")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::mods::InstalledFile;
    use crate::db::Database;
    use crate::dirs::QumaDirs;
    use std::path::{Path, PathBuf};

    struct Fixture {
        _temp: tempfile::TempDir,
        dirs: QumaDirs,
        db: Database,
        mod_id: i64,
        addon_id: i64,
    }

    impl Fixture {
        fn new(legacy: bool) -> Self {
            let temp = tempfile::tempdir().unwrap();
            let dirs = if legacy {
                QumaDirs::from_legacy(temp.path().to_path_buf())
            } else {
                QumaDirs::from_root(temp.path().to_path_buf())
            };
            std::fs::create_dir_all(&dirs.spt_server).unwrap();
            let db = Database::open(&dirs.db_path()).unwrap();
            let mod_id = db
                .insert_mod(
                    Some(7001),
                    Some(1),
                    "Recovery",
                    None,
                    "1.0",
                    "forge",
                    None,
                    None,
                )
                .unwrap();
            let addon_id = db
                .insert_addon(8001, mod_id, 1, "Addon", None, "1.0", None)
                .unwrap();
            Self {
                _temp: temp,
                dirs,
                db,
                mod_id,
                addon_id,
            }
        }

        fn pending(&self, path: &str, addon: bool) -> i64 {
            let id = if addon {
                self.db
                    .insert_addon_file(self.addon_id, path, None, None)
                    .unwrap()
            } else {
                self.db.insert_file(self.mod_id, path, None, None).unwrap()
            };
            self.db
                .conn()
                .execute(
                    "INSERT INTO pending_file_rehashes (file_id) VALUES (?1)",
                    [id],
                )
                .unwrap();
            id
        }

        fn file(&self, id: i64) -> InstalledFile {
            self.db
                .get_all_tracked_files()
                .unwrap()
                .into_iter()
                .find(|file| file.id == id)
                .unwrap()
        }

        fn remaining(&self) -> i64 {
            self.db
                .conn()
                .query_row("SELECT count(*) FROM pending_file_rehashes", [], |row| {
                    row.get(0)
                })
                .unwrap()
        }
    }

    fn write(root: &Path, relative: &str, content: &[u8]) -> PathBuf {
        let path = root.join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, content).unwrap();
        path
    }

    #[test]
    fn rebaselines_old_mod_and_addon_files_once_without_touching_other_hashes() {
        for legacy in [false, true] {
            let fixture = Fixture::new(legacy);
            let server = if legacy {
                "SPT/user/mods/Test/config.json"
            } else {
                "SPT_Runtime/user/mods/Test/config.json"
            };
            let mod_file = fixture.pending(server, false);
            let addon_file = fixture.pending("BepInEx/plugins/addon.dll", true);
            let path = write(&fixture.dirs.spt_server, server, b"hello");
            let addon_path = write(
                &fixture.dirs.spt_server,
                "BepInEx/plugins/addon.dll",
                b"legacy addon",
            );
            let times = std::fs::FileTimes::new()
                .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1));
            std::fs::File::open(path).unwrap().set_times(times).unwrap();
            std::fs::File::open(addon_path)
                .unwrap()
                .set_times(times)
                .unwrap();
            let current = fixture
                .db
                .insert_file(
                    fixture.mod_id,
                    "BepInEx/plugins/current.dll",
                    Some("1111111111111111"),
                    Some(99),
                )
                .unwrap();
            let unknown = fixture
                .db
                .insert_addon_file(fixture.addon_id, "BepInEx/plugins/unknown.dll", None, None)
                .unwrap();
            write(
                &fixture.dirs.spt_server,
                "BepInEx/plugins/current.dll",
                b"changed",
            );
            write(
                &fixture.dirs.spt_server,
                "BepInEx/plugins/unknown.dll",
                b"hello",
            );

            assert_eq!(
                rebaseline_pending_hashes(&fixture.db, &fixture.dirs).unwrap(),
                2
            );
            assert_eq!(
                fixture.file(mod_file).file_hash.as_deref(),
                Some("b5e9c1ad071b3e7fc779cfaa5e523818")
            );
            assert_eq!(fixture.file(mod_file).file_size, Some(5));
            assert_eq!(
                fixture.file(addon_file).file_hash.as_deref(),
                Some("3cdd8eceaad870d00a730e86e7b01817")
            );
            assert_eq!(fixture.file(addon_file).file_size, Some(12));
            assert_eq!(
                fixture.file(current).file_hash.as_deref(),
                Some("1111111111111111")
            );
            assert_eq!(fixture.file(current).file_size, Some(99));
            assert!(fixture.file(unknown).file_hash.is_none());
            assert_eq!(fixture.remaining(), 0);
            write(
                &fixture.dirs.spt_server,
                server,
                b"changed after rebaseline",
            );
            assert_eq!(
                rebaseline_pending_hashes(&fixture.db, &fixture.dirs).unwrap(),
                0
            );
            assert_eq!(
                fixture.file(mod_file).file_hash.as_deref(),
                Some("b5e9c1ad071b3e7fc779cfaa5e523818")
            );
        }
    }

    #[test]
    fn honors_runtime_then_mod_then_base_visibility() {
        let fixture = Fixture::new(false);
        for (path, layer) in [
            ("BepInEx/plugins/runtime.dll", fixture.dirs.runtime_upper()),
            ("BepInEx/plugins/mod.dll", fixture.dirs.mod_overlay()),
            ("BepInEx/plugins/base.dll", fixture.dirs.spt_server.clone()),
        ] {
            let id = fixture.pending(path, false);
            write(&fixture.dirs.spt_server, path, b"lower base");
            if layer != fixture.dirs.spt_server {
                write(&fixture.dirs.mod_overlay(), path, b"lower mod");
            }
            write(&layer, path, b"hello");
            assert_eq!(
                rebaseline_pending_hashes(&fixture.db, &fixture.dirs).unwrap(),
                1
            );
            assert_eq!(
                fixture.file(id).file_hash.as_deref(),
                Some("b5e9c1ad071b3e7fc779cfaa5e523818")
            );
        }
    }

    #[test]
    fn reads_disabled_mod_addon_and_disabled_parent_from_stash() {
        for case in 0..3 {
            let fixture = Fixture::new(false);
            let path = "BepInEx/plugins/disabled.dll";
            let id = fixture.pending(path, case != 0);
            if case == 1 {
                fixture
                    .db
                    .set_addon_disabled(fixture.addon_id, true)
                    .unwrap();
            } else {
                fixture.db.set_mod_disabled(fixture.mod_id, true).unwrap();
            }
            write(&fixture.dirs.spt_server, path, b"wrong enabled copy");
            write(&fixture.dirs.disabled_dir(), path, b"hello");
            assert_eq!(
                rebaseline_pending_hashes(&fixture.db, &fixture.dirs).unwrap(),
                1,
                "case {case}"
            );
            assert_eq!(
                fixture.file(id).file_hash.as_deref(),
                Some("b5e9c1ad071b3e7fc779cfaa5e523818")
            );
        }
    }

    #[test]
    fn missing_files_retry_after_database_reopen() {
        let mut fixture = Fixture::new(false);
        let path = "BepInEx/plugins/restored.dll";
        let id = fixture.pending(path, true);
        assert_eq!(
            rebaseline_pending_hashes(&fixture.db, &fixture.dirs).unwrap(),
            0
        );
        assert!(fixture.file(id).file_hash.is_none());
        assert_eq!(fixture.remaining(), 1);
        drop(fixture.db);
        fixture.db = Database::open(&fixture.dirs.db_path()).unwrap();
        write(&fixture.dirs.spt_server, path, b"hello");
        assert_eq!(
            rebaseline_pending_hashes(&fixture.db, &fixture.dirs).unwrap(),
            1
        );
        assert_eq!(fixture.remaining(), 0);
        assert_eq!(
            fixture.file(id).file_hash.as_deref(),
            Some("b5e9c1ad071b3e7fc779cfaa5e523818")
        );
    }

    #[test]
    fn rejects_escaping_paths_and_links_but_preserves_confined_links() {
        use std::os::unix::fs::symlink;
        let fixture = Fixture::new(false);
        let outside = tempfile::tempdir().unwrap();
        let outside_file = write(outside.path(), "outside.dll", b"hello");
        for path in [
            "../outside.dll",
            "..\\outside.dll",
            outside_file.to_str().unwrap(),
            "escaping.dll",
        ] {
            fixture.pending(path, false);
        }
        symlink(&outside_file, fixture.dirs.spt_server.join("escaping.dll")).unwrap();
        assert_eq!(
            rebaseline_pending_hashes(&fixture.db, &fixture.dirs).unwrap(),
            0
        );
        assert_eq!(fixture.remaining(), 4);
        assert!(fixture
            .db
            .get_all_tracked_files()
            .unwrap()
            .iter()
            .all(|file| file.file_hash.is_none()));
        write(&fixture.dirs.spt_server, "contained.dll", b"hello");
        symlink(
            fixture.dirs.spt_server.join("contained.dll"),
            fixture.dirs.spt_server.join("alias.dll"),
        )
        .unwrap();
        let alias = fixture.pending("alias.dll", false);
        assert_eq!(
            rebaseline_pending_hashes(&fixture.db, &fixture.dirs).unwrap(),
            1
        );
        assert_eq!(
            fixture.file(alias).file_hash.as_deref(),
            Some("b5e9c1ad071b3e7fc779cfaa5e523818")
        );
        assert_eq!(fixture.remaining(), 4);
    }

    #[test]
    fn hidden_and_shadowed_files_never_fall_back_to_lower_layers() {
        use std::os::unix::fs::symlink;
        let fixture = Fixture::new(false);
        for path in [
            "plugins/hidden.dll",
            "opaque/hidden.dll",
            "shadow/hidden.dll",
            "dangling.dll",
        ] {
            fixture.pending(path, false);
            write(&fixture.dirs.spt_server, path, b"hello");
        }
        write(&fixture.dirs.runtime_upper(), "plugins/.wh.hidden.dll", b"");
        write(&fixture.dirs.runtime_upper(), "opaque/.wh..wh..opq", b"");
        write(&fixture.dirs.runtime_upper(), "shadow", b"not a directory");
        symlink(
            "missing-target",
            fixture.dirs.runtime_upper().join("dangling.dll"),
        )
        .unwrap();
        assert_eq!(
            rebaseline_pending_hashes(&fixture.db, &fixture.dirs).unwrap(),
            0
        );
        assert_eq!(fixture.remaining(), 4);
        assert!(fixture
            .db
            .get_all_tracked_files()
            .unwrap()
            .iter()
            .all(|file| file.file_hash.is_none()));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn native_empty_whiteout_is_terminal_but_restored_data_is_visible() {
        use std::os::fd::AsRawFd;
        let fixture = Fixture::new(false);
        let path = "BepInEx/plugins/native.dll";
        let id = fixture.pending(path, false);
        write(&fixture.dirs.spt_server, path, b"lower");
        let upper = write(&fixture.dirs.runtime_upper(), path, b"");
        let file = std::fs::File::open(&upper).unwrap();
        // SAFETY: the descriptor and C attribute name are live; the value is one byte.
        assert_eq!(
            unsafe {
                libc::fsetxattr(
                    file.as_raw_fd(),
                    c"user.overlay.whiteout".as_ptr(),
                    b"y".as_ptr().cast(),
                    1,
                    0,
                )
            },
            0
        );
        assert_eq!(
            rebaseline_pending_hashes(&fixture.db, &fixture.dirs).unwrap(),
            0
        );
        assert_eq!(fixture.remaining(), 1);
        std::fs::write(upper, b"hello").unwrap();
        assert_eq!(
            rebaseline_pending_hashes(&fixture.db, &fixture.dirs).unwrap(),
            1
        );
        assert_eq!(
            fixture.file(id).file_hash.as_deref(),
            Some("b5e9c1ad071b3e7fc779cfaa5e523818")
        );
    }

    #[test]
    fn unreadable_files_remain_pending_without_blocking_other_files() {
        use std::os::unix::fs::PermissionsExt;
        let fixture = Fixture::new(false);
        let blocked = fixture.pending("blocked.dll", false);
        let readable = fixture.pending("readable.dll", false);
        let path = write(&fixture.dirs.spt_server, "blocked.dll", b"hello");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0)).unwrap();
        write(&fixture.dirs.spt_server, "readable.dll", b"hello");
        assert_eq!(
            rebaseline_pending_hashes(&fixture.db, &fixture.dirs).unwrap(),
            1
        );
        assert!(fixture.file(blocked).file_hash.is_none());
        assert_eq!(
            fixture.file(readable).file_hash.as_deref(),
            Some("b5e9c1ad071b3e7fc779cfaa5e523818")
        );
        assert_eq!(fixture.remaining(), 1);
    }

    #[test]
    fn changed_database_record_after_read_stays_pending() {
        let fixture = Fixture::new(false);
        let id = fixture.pending("old-name.dll", false);
        let path = write(&fixture.dirs.spt_server, "old-name.dll", b"abc");
        let db_path = fixture.dirs.db_path();
        AFTER_READ.lock().insert(
            path,
            Box::new(move || {
                rusqlite::Connection::open(db_path)
                    .unwrap()
                    .execute(
                        "UPDATE installed_files SET file_path = 'new-name.dll' WHERE id = ?1",
                        [id],
                    )
                    .unwrap();
            }),
        );
        assert_eq!(
            rebaseline_selected_for_test(&fixture.db, &fixture.dirs, &[id]).unwrap(),
            0
        );
        assert!(fixture.file(id).file_hash.is_none());
        assert_eq!(fixture.file(id).file_path, "new-name.dll");
        assert_eq!(fixture.remaining(), 1);
    }

    #[test]
    fn owner_drift_after_hash_keeps_the_selected_claim_pending() {
        let fixture = Fixture::new(false);
        let other_mod = fixture
            .db
            .insert_mod(
                Some(7002),
                Some(2),
                "Other",
                None,
                "1.0",
                "forge",
                None,
                None,
            )
            .unwrap();
        let id = fixture.pending("owner-drift.dll", false);
        let path = write(&fixture.dirs.spt_server, "owner-drift.dll", b"abc");
        let db_path = fixture.dirs.db_path();
        AFTER_READ.lock().insert(
            path,
            Box::new(move || {
                rusqlite::Connection::open(db_path)
                    .unwrap()
                    .execute(
                        "UPDATE installed_files SET mod_id = ?1 WHERE id = ?2",
                        rusqlite::params![other_mod, id],
                    )
                    .unwrap();
            }),
        );

        assert_eq!(
            rebaseline_selected_for_test(&fixture.db, &fixture.dirs, &[id]).unwrap(),
            0
        );
        assert!(fixture.file(id).file_hash.is_none());
        assert_eq!(fixture.file(id).mod_id, Some(other_mod));
        assert_eq!(fixture.remaining(), 1);
    }

    #[test]
    fn refuses_db_named_and_database_inode_sources_before_payload_open() {
        use crate::spt::scoped::PAYLOAD_OPEN_ATTEMPTS;

        for path in [
            "quartermaster.db",
            "quartermaster.db-shm",
            "quartermaster.db-wal",
        ] {
            let temp = tempfile::tempdir().unwrap();
            let install = temp.path().join("legacy-install");
            std::fs::create_dir_all(&install).unwrap();
            let dirs = QumaDirs::from_legacy(install.clone());
            let db = Database::open(&temp.path().join("separate-test-db.sqlite")).unwrap();
            let owner = db
                .insert_mod(
                    Some(7001),
                    Some(1),
                    "Legacy",
                    None,
                    "1",
                    "forge",
                    None,
                    None,
                )
                .unwrap();
            let id = db.insert_file(owner, path, None, None).unwrap();
            db.conn()
                .execute(
                    "INSERT INTO pending_file_rehashes(file_id) VALUES (?1)",
                    [id],
                )
                .unwrap();
            write(&install, path, b"inert synthetic database-named bytes");
            PAYLOAD_OPEN_ATTEMPTS.with(|count| count.set(0));
            let guard = crate::server_transition::TransitionGuard::try_acquire(&dirs).unwrap();

            assert_eq!(
                rebaseline_selected_hashes(&db, &dirs, &[id], &guard).unwrap(),
                0,
                "{path}"
            );
            PAYLOAD_OPEN_ATTEMPTS.with(|count| assert_eq!(count.get(), 0, "opened {path}"));
            assert!(
                db.get_all_tracked_files().unwrap()[0].file_hash.is_none(),
                "{path}"
            );
            assert_eq!(db.pending_file_rehashes().unwrap().len(), 1, "{path}");
        }

        let temp = tempfile::tempdir().unwrap();
        let install = temp.path().join("legacy-install");
        std::fs::create_dir_all(&install).unwrap();
        let dirs = QumaDirs::from_legacy(install.clone());
        let db = Database::open(&temp.path().join("separate-test-db.sqlite")).unwrap();
        let owner = db
            .insert_mod(
                Some(7001),
                Some(1),
                "Legacy",
                None,
                "1",
                "forge",
                None,
                None,
            )
            .unwrap();
        let id = db
            .insert_file(owner, "alias-to-db.dll", None, None)
            .unwrap();
        db.conn()
            .execute(
                "INSERT INTO pending_file_rehashes(file_id) VALUES (?1)",
                [id],
            )
            .unwrap();
        let inert_db_name = write(&install, "quartermaster.db", b"inert protected inode");
        std::fs::hard_link(inert_db_name, install.join("alias-to-db.dll")).unwrap();
        PAYLOAD_OPEN_ATTEMPTS.with(|count| count.set(0));
        let guard = crate::server_transition::TransitionGuard::try_acquire(&dirs).unwrap();

        assert_eq!(
            rebaseline_selected_hashes(&db, &dirs, &[id], &guard).unwrap(),
            0
        );
        PAYLOAD_OPEN_ATTEMPTS.with(|count| assert_eq!(count.get(), 0, "opened DB inode alias"));
        assert!(db.get_all_tracked_files().unwrap()[0].file_hash.is_none());
        assert_eq!(db.pending_file_rehashes().unwrap().len(), 1);
    }

    #[test]
    fn unsafe_upper_db_alias_does_not_fall_back_to_safe_lower_payload() {
        use crate::spt::scoped::PAYLOAD_OPEN_ATTEMPTS;

        let temp = tempfile::tempdir().unwrap();
        let dirs = QumaDirs::from_root(temp.path().join("install"));
        std::fs::create_dir_all(&dirs.spt_server).unwrap();
        std::fs::create_dir_all(dirs.runtime_upper()).unwrap();
        let db = Database::open(&temp.path().join("separate-test-db.sqlite")).unwrap();
        let owner = db
            .insert_mod(
                Some(7001),
                Some(1),
                "Legacy",
                None,
                "1",
                "forge",
                None,
                None,
            )
            .unwrap();
        let relative = "BepInEx/plugins/payload.dll";
        let id = db.insert_file(owner, relative, None, None).unwrap();
        db.conn()
            .execute(
                "INSERT INTO pending_file_rehashes(file_id) VALUES (?1)",
                [id],
            )
            .unwrap();
        let protected_main = write(&dirs.root, "quartermaster.db", b"inert synthetic DB bytes");
        let upper_alias = dirs.runtime_upper().join(relative);
        std::fs::create_dir_all(upper_alias.parent().unwrap()).unwrap();
        std::fs::hard_link(protected_main, &upper_alias).unwrap();
        write(&dirs.spt_server, relative, b"safe lower fallback");
        PAYLOAD_OPEN_ATTEMPTS.with(|count| count.set(0));
        let guard = crate::server_transition::TransitionGuard::try_acquire(&dirs).unwrap();

        assert_eq!(
            rebaseline_selected_hashes(&db, &dirs, &[id], &guard).unwrap(),
            0
        );
        PAYLOAD_OPEN_ATTEMPTS
            .with(|count| assert_eq!(count.get(), 0, "opened unsafe upper or lower fallback"));
        assert!(db.get_all_tracked_files().unwrap()[0].file_hash.is_none());
        assert_eq!(db.pending_file_rehashes().unwrap().len(), 1);
    }

    #[test]
    fn second_effective_source_pass_preflights_db_alias_before_payload_open() {
        use crate::spt::scoped::PAYLOAD_OPEN_ATTEMPTS;
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().unwrap();
        let install = temp.path().join("legacy-install");
        std::fs::create_dir_all(&install).unwrap();
        let dirs = QumaDirs::from_legacy(install.clone());
        let db = Database::open(&temp.path().join("separate-test-db.sqlite")).unwrap();
        let owner = db
            .insert_mod(
                Some(7001),
                Some(1),
                "Legacy",
                None,
                "1",
                "forge",
                None,
                None,
            )
            .unwrap();
        let id = db.insert_file(owner, "tracked.dll", None, None).unwrap();
        db.conn()
            .execute(
                "INSERT INTO pending_file_rehashes(file_id) VALUES (?1)",
                [id],
            )
            .unwrap();
        let source = write(&install, "tracked.dll", b"initial bytes");
        write(&install, "quartermaster.db", b"inert synthetic DB bytes");
        let source_path = source.clone();
        let protected_path = install.join("quartermaster.db");
        AFTER_READ.lock().insert(
            source,
            Box::new(move || {
                std::fs::remove_file(&source_path).unwrap();
                symlink(protected_path, source_path).unwrap();
            }),
        );
        PAYLOAD_OPEN_ATTEMPTS.with(|count| count.set(0));
        let guard = crate::server_transition::TransitionGuard::try_acquire(&dirs).unwrap();

        assert_eq!(
            rebaseline_selected_hashes(&db, &dirs, &[id], &guard).unwrap(),
            0
        );
        PAYLOAD_OPEN_ATTEMPTS
            .with(|count| assert_eq!(count.get(), 1, "second pass opened protected target"));
        assert!(db.get_all_tracked_files().unwrap()[0].file_hash.is_none());
        assert_eq!(db.pending_file_rehashes().unwrap().len(), 1);
    }

    #[test]
    fn refuses_hard_linked_effective_sources() {
        let fixture = Fixture::new(false);
        let id = fixture.pending("linked.dll", false);
        let source = write(&fixture.dirs.spt_server, "linked.dll", b"abc");
        std::fs::hard_link(&source, fixture.dirs.spt_server.join("alias.dll")).unwrap();

        assert_eq!(
            rebaseline_selected_for_test(&fixture.db, &fixture.dirs, &[id]).unwrap(),
            0
        );
        assert!(fixture.file(id).file_hash.is_none());
        assert_eq!(fixture.remaining(), 1);
    }

    #[test]
    fn changed_source_after_hash_stays_pending() {
        let fixture = Fixture::new(false);
        let id = fixture.pending("changed-during-read.dll", false);
        let path = write(&fixture.dirs.spt_server, "changed-during-read.dll", b"abc");
        let changed = path.clone();
        AFTER_READ.lock().insert(
            path,
            Box::new(move || std::fs::write(changed, b"def").unwrap()),
        );
        assert_eq!(
            rebaseline_selected_for_test(&fixture.db, &fixture.dirs, &[id]).unwrap(),
            0
        );
        assert!(fixture.file(id).file_hash.is_none());
        assert_eq!(fixture.remaining(), 1);
    }

    #[test]
    fn explicit_selection_rebaselines_only_requested_pending_files() {
        let fixture = Fixture::new(false);
        let before = fixture.db.headless_publication().unwrap().stamp;
        let selected = fixture.pending("chosen.dll", false);
        let other = fixture.pending("other.dll", false);
        write(&fixture.dirs.spt_server, "chosen.dll", b"abc");
        write(&fixture.dirs.spt_server, "other.dll", b"abc");
        assert_eq!(
            rebaseline_selected_for_test(&fixture.db, &fixture.dirs, &[selected]).unwrap(),
            1
        );
        assert_eq!(
            fixture.file(selected).file_hash.as_deref(),
            Some("06b05ab6733a618578af5f94892f3950")
        );
        assert!(fixture.file(other).file_hash.is_none());
        assert_eq!(fixture.remaining(), 1);
        let after = fixture.db.headless_publication().unwrap().stamp;
        assert_eq!(after.lineage, before.lineage);
        assert!(after.revision > before.revision);
    }

    #[test]
    fn selected_legacy_baseline_can_be_committed_without_discarding_other_pending_records() {
        let fixture = Fixture::new(false);
        let selected = fixture.pending("chosen.dll", false);
        let other = fixture.pending("other.dll", false);
        fixture
            .db
            .conn()
            .execute(
                "UPDATE installed_files SET file_hash = ?1 WHERE id = ?2",
                rusqlite::params!["78af5f94892f3950", selected],
            )
            .unwrap();
        fixture.db.conn().execute(
            "INSERT INTO legacy_file_hashes (file_id, algorithm, hash) VALUES (?1, 'xxh3_64', ?2)",
            rusqlite::params![selected, "78af5f94892f3950"],
        ).unwrap();
        let expected = fixture.db.headless_publication().unwrap().stamp;
        let completed = fixture
            .db
            .complete_file_rehash(
                &fixture.file(selected),
                false,
                "06b05ab6733a618578af5f94892f3950",
                Some(3),
                &expected,
            )
            .unwrap()
            .unwrap();
        assert_eq!(completed.0, expected.lineage);
        assert!(completed.1 > expected.revision);
        assert_eq!(
            fixture.file(selected).file_hash.as_deref(),
            Some("06b05ab6733a618578af5f94892f3950")
        );
        assert!(fixture.file(other).file_hash.is_none());
        assert_eq!(fixture.remaining(), 1);
        let legacy: String = fixture
            .db
            .conn()
            .query_row(
                "SELECT hash FROM legacy_file_hashes WHERE file_id = ?1",
                [selected],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(legacy, "78af5f94892f3950");
    }

    #[test]
    fn guarded_rebaseline_refuses_dirty_or_pending_update_state_without_effects() {
        for dirty in ["active", "orphan", "pending_update"] {
            let fixture = Fixture::new(false);
            let id = fixture.pending("guarded.dll", false);
            let path = write(&fixture.dirs.spt_server, "guarded.dll", b"payload");
            let stamp = fixture.db.headless_publication().unwrap().stamp;
            match dirty {
                "active" => {
                    fixture.db.conn().execute(
                        "UPDATE headless_publication SET active_id = 'stray', active_kind = 'mod' WHERE id = 1",
                        [],
                    ).unwrap();
                }
                "orphan" => {
                    fixture
                        .db
                        .conn()
                        .execute(
                            "INSERT INTO headless_publication_intents
                         (id, lineage, predecessor_revision, target_id, target_kind, phase,
                          before_facts, affected_facts, stage_path, final_path, stage_identity,
                          receipt_identity, receipt_sha256, metadata_before, metadata_after)
                         SELECT 'orphan', lineage, revision, 'orphan', 'mod', 'intent', '[]', '[]',
                                'stage', 'final', 'identity', 'receipt', 'digest', '{}', '{}'
                         FROM headless_publication WHERE id = 1",
                            [],
                        )
                        .unwrap();
                }
                "pending_update" => {
                    fixture
                        .db
                        .insert_pending_update(fixture.mod_id, 1, "2", "[]", "[]")
                        .unwrap();
                }
                _ => unreachable!(),
            }
            let before = std::fs::read(&path).unwrap();
            let result = rebaseline_selected_for_test(&fixture.db, &fixture.dirs, &[id]);

            assert!(result.is_err(), "{dirty}");
            assert_eq!(std::fs::read(&path).unwrap(), before, "{dirty}");
            assert!(fixture.file(id).file_hash.is_none(), "{dirty}");
            assert_eq!(fixture.remaining(), 1, "{dirty}");
            let after_revision: i64 = fixture
                .db
                .conn()
                .query_row(
                    "SELECT revision FROM headless_publication WHERE id = 1",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(after_revision, stamp.revision, "{dirty}");
        }
    }

    #[test]
    fn completion_preserves_a_newer_hash() {
        let fixture = Fixture::new(false);
        let id = fixture.pending("changed.dll", false);
        let captured = fixture.file(id);
        let expected = fixture.db.headless_publication().unwrap().stamp;
        fixture
            .db
            .update_file_hash(id, "1111111111111111", Some(99))
            .unwrap();
        assert!(fixture
            .db
            .complete_file_rehash(&captured, false, "9555e8555c62dcfd", Some(5), &expected)
            .unwrap()
            .is_none());
        assert_eq!(
            fixture.file(id).file_hash.as_deref(),
            Some("1111111111111111")
        );
        assert_eq!(fixture.file(id).file_size, Some(99));
        assert_eq!(fixture.remaining(), 1);
    }

    #[test]
    fn completion_rolls_back_hash_if_pending_removal_fails() {
        let fixture = Fixture::new(false);
        let id = fixture.pending("retry.dll", false);
        fixture
            .db
            .conn()
            .execute_batch(
                "CREATE TRIGGER refuse_completion BEFORE DELETE ON pending_file_rehashes
             BEGIN SELECT RAISE(ABORT, 'simulated interruption'); END;",
            )
            .unwrap();
        let expected = fixture.db.headless_publication().unwrap().stamp;
        assert!(fixture
            .db
            .complete_file_rehash(
                &fixture.file(id),
                false,
                "9555e8555c62dcfd",
                Some(5),
                &expected,
            )
            .is_err());
        assert!(fixture.file(id).file_hash.is_none());
        assert_eq!(fixture.remaining(), 1);
    }

    #[test]
    fn an_empty_queue_requires_no_installation_directories() {
        let temp = tempfile::tempdir().unwrap();
        let dirs = QumaDirs::from_root(temp.path().join("absent-installation"));
        let db = Database::open_in_memory().unwrap();
        assert_eq!(rebaseline_pending_hashes(&db, &dirs).unwrap(), 0);
        assert!(!dirs.root.exists());
    }
}
