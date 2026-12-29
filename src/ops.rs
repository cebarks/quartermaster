mod hash_recovery;
pub(crate) use hash_recovery::rebaseline_selected_hashes;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{bail, Context, Result};

use crate::db::{
    addons::InstalledAddon,
    mods::{InstalledFile, InstalledMod},
    Database,
};
use crate::dirs::QumaDirs;
use crate::spt::mods::ExtractedFile;

/// Derive a mod name from a URL by extracting the filename and stripping extensions.
pub fn derive_name_from_url(url: &str) -> String {
    let name = url
        .rsplit('/')
        .next()
        .and_then(|s| s.split('?').next())
        .filter(|s| !s.is_empty())
        .unwrap_or("unknown-mod")
        .trim_end_matches(".zip")
        .trim_end_matches(".7z");

    if name.is_empty() {
        "unknown-mod".to_string()
    } else {
        name.to_string()
    }
}

/// Derive a mod name from a file path by extracting the file stem.
pub fn derive_name_from_path(path: &Path) -> String {
    path.file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("unknown-mod")
        .to_string()
}

/// Create a staging tempdir on the same filesystem as `spt_dir` so that
/// `rename()` works instead of falling back to a byte-by-byte copy.
pub fn staging_tempdir(dirs: &QumaDirs) -> Result<tempfile::TempDir> {
    let staging_root = dirs.staging_dir();
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&staging_root)
        .with_context(|| format!("failed to create staging dir: {}", staging_root.display()))?;
    tempfile::Builder::new()
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir_in(&staging_root)
        .context("failed to create staging tempdir")
}

/// Own a staging directory for the whole blocking update worker. The owner is
/// deliberately moved into the worker rather than represented by a path clone.
pub struct OwnedStagingDir(tempfile::TempDir);

impl OwnedStagingDir {
    pub fn path(&self) -> &Path {
        self.0.path()
    }
}

pub fn owned_staging_tempdir(dirs: &QumaDirs) -> Result<OwnedStagingDir> {
    Ok(OwnedStagingDir(staging_tempdir(dirs)?))
}

/// An active install intent owns these bytes, including on error or unwind.
struct RecoverableInstallStage(Option<tempfile::TempDir>);

impl RecoverableInstallStage {
    fn path(&self) -> &Path {
        self.0
            .as_ref()
            .expect("install stage already completed")
            .path()
    }

    fn cleanup(
        mut self,
        dirs: &QumaDirs,
        reference: &crate::headless::publication::InstallStage,
    ) -> Result<()> {
        reference.verify(dirs)?;
        self.0
            .take()
            .context("install stage already completed")?
            .close()
            .context("installation sealed, but its staging cleanup failed")
    }
}

impl Drop for RecoverableInstallStage {
    fn drop(&mut self) {
        if let Some(stage) = self.0.take() {
            let _retained = stage.keep();
        }
    }
}

fn with_update_db<T>(
    db: &Arc<parking_lot::Mutex<Database>>,
    dirs: &QumaDirs,
    operation: impl FnOnce(&Database) -> Result<T>,
) -> Result<T> {
    let original = db.lock();
    if original.is_in_memory() {
        // Direct in-memory API tests intentionally retain their original
        // connection. File-backed production callers use the authenticated
        // worker below and never hold this shared mutex over bulk I/O.
        return operation(&original);
    }
    anyhow::ensure!(
        original.conn().path().is_some_and(|path| !path.is_empty()),
        "cannot authenticate a worker for a database without a usable path"
    );
    let worker = original.open_worker_from(&dirs.db_path())?;
    drop(original);
    operation(&worker)
}

#[cfg(test)]
struct TestBulkPause {
    entered: std::sync::mpsc::Sender<()>,
    release: std::sync::mpsc::Receiver<()>,
}

#[cfg(test)]
type TestBulkPauseKey = (PathBuf, &'static str);

#[cfg(test)]
static TEST_BULK_PAUSES: std::sync::OnceLock<
    parking_lot::Mutex<std::collections::HashMap<TestBulkPauseKey, TestBulkPause>>,
> = std::sync::OnceLock::new();

#[cfg(test)]
fn install_test_bulk_pause(
    root: &Path,
    phase: &'static str,
    entered: std::sync::mpsc::Sender<()>,
    release: std::sync::mpsc::Receiver<()>,
) {
    let previous = TEST_BULK_PAUSES
        .get_or_init(|| parking_lot::Mutex::new(std::collections::HashMap::new()))
        .lock()
        .insert(
            (root.to_path_buf(), phase),
            TestBulkPause { entered, release },
        );
    assert!(previous.is_none(), "duplicate test bulk pause registration");
}

#[cfg(test)]
fn pause_test_bulk_phase(root: &Path, phase: &'static str) {
    let pause = TEST_BULK_PAUSES
        .get_or_init(|| parking_lot::Mutex::new(std::collections::HashMap::new()))
        .lock()
        .remove(&(root.to_path_buf(), phase));
    if let Some(pause) = pause {
        pause.entered.send(()).unwrap();
        pause
            .release
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
    }
}

#[cfg(not(test))]
#[inline]
fn pause_test_bulk_phase(_root: &Path, _phase: &'static str) {}

/// Defer cleanup of unowned staging directories. Another process may still be
/// downloading before acquiring transition ownership, or need crash evidence.
/// Normal staging tempdirs clean themselves up when their owning job finishes.
pub fn cleanup_staging(_dirs: &QumaDirs) {}

/// A "client file" is anything that belongs in the game client install —
/// everything EXCEPT server-side mods (`SPT/user/mods/`) and BepInEx config
/// (per-client overlay).
pub fn is_client_file(path: &str) -> bool {
    !crate::spt::layout::is_server_path(path) && !path.starts_with("BepInEx/config/")
}

/// Check if a mod is in a convoy group with `exclude_headless = true`.
pub fn is_excluded_from_headless(db: &Database, mod_id: i64) -> bool {
    let Ok(Some(m)) = db.get_mod(mod_id) else {
        return false;
    };
    let Some(group_id) = m.group_id else {
        return false;
    };
    let Ok(Some(group)) = db.get_group(group_id) else {
        return false;
    };
    group.exclude_headless
}

fn record_extracted_files(db: &Database, mod_db_id: i64, files: &[ExtractedFile]) -> Result<()> {
    for file in files {
        db.insert_file(
            mod_db_id,
            &file.path,
            Some(&file.hash),
            Some(file.size as i64),
        )?;
    }
    Ok(())
}

fn record_extracted_addon_files(
    db: &Database,
    addon_db_id: i64,
    files: &[ExtractedFile],
) -> Result<()> {
    for file in files {
        db.insert_addon_file(
            addon_db_id,
            &file.path,
            Some(&file.hash),
            Some(file.size as i64),
        )?;
    }
    Ok(())
}

/// Move extracted files from a staging directory to the live SPT directory.
///
/// For each file, attempts `rename` first (fast, same-filesystem move), falling
/// back to `copy` if the staging dir is on a different mount.
fn move_staged_files(staging_dir: &Path, dest_root: &Path, files: &[ExtractedFile]) -> Result<()> {
    for file in files {
        #[cfg(test)]
        tests::b1_review_before_staged_move(staging_dir)?;
        let src = staging_dir.join(&file.path);
        let dst = dest_root.join(&file.path);
        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::rename(&src, &dst).or_else(|_| std::fs::copy(&src, &dst).map(|_| ()))?;
    }
    restore_selinux_context(dest_root, files);
    Ok(())
}

/// On SELinux-enabled systems, newly created files may not inherit the parent
/// directory's security context (e.g. `container_file_t` needed for Podman
/// bind mounts). Run `restorecon -R` on affected directories so the system
/// policy assigns the correct labels.
fn restore_selinux_context(dest_root: &Path, files: &[ExtractedFile]) {
    #[cfg(test)]
    if tests::b1_review_synthetic_install() {
        return;
    }
    let mut dirs: std::collections::BTreeSet<PathBuf> = std::collections::BTreeSet::new();
    for file in files {
        let dst = dest_root.join(&file.path);
        if let Some(parent) = dst.parent() {
            dirs.insert(parent.to_path_buf());
        }
    }

    // Deduplicate: if a parent is an ancestor of another, keep only the ancestor
    let dirs_vec: Vec<PathBuf> = dirs.into_iter().collect();
    let mut roots: Vec<&Path> = Vec::new();
    for dir in &dirs_vec {
        if !roots.iter().any(|r| dir.starts_with(r)) {
            roots.push(dir.as_path());
        }
    }

    for dir in roots {
        match std::process::Command::new("restorecon")
            .args(["-R", "-F"])
            .arg(dir)
            .output()
        {
            Ok(output) if !output.status.success() => {
                tracing::debug!(
                    dir = %dir.display(),
                    stderr = %String::from_utf8_lossy(&output.stderr).trim(),
                    "restorecon failed (SELinux may not be enabled)"
                );
            }
            Err(_) => {
                // restorecon not available — not an SELinux system
            }
            Ok(_) => {}
        }
    }
}

fn compute_stale_paths(old_paths: &[String], new_files: &[ExtractedFile]) -> Vec<String> {
    let new_paths: std::collections::HashSet<&str> =
        new_files.iter().map(|file| file.path.as_str()).collect();
    old_paths
        .iter()
        .filter(|path| !new_paths.contains(path.as_str()))
        .cloned()
        .collect()
}

fn remove_stale_files(
    root: &Path,
    old_paths: Vec<String>,
    new_files: &[ExtractedFile],
) -> Result<()> {
    let stale_paths = compute_stale_paths(&old_paths, new_files);
    remove_stale_files_known(root, &stale_paths, new_files)
}

/// Delete the already-computed stale paths and durably publish the replacement.
fn remove_stale_files_known(
    root: &Path,
    stale_paths: &[String],
    new_files: &[ExtractedFile],
) -> Result<()> {
    if !stale_paths.is_empty() {
        tracing::debug!(stale_count = stale_paths.len(), "removing stale files");
        crate::spt::mods::delete_mod_files(root, stale_paths)?;
    }
    sync_install_targets(root, new_files)?;
    sync_deleted_parents(root, stale_paths)?;
    Ok(())
}

/// Source of a mod installation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModSource {
    Forge,
    Url,
    File,
}

impl ModSource {
    pub fn as_str(&self) -> &'static str {
        match self {
            ModSource::Forge => "forge",
            ModSource::Url => "url",
            ModSource::File => "file",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "forge" => Some(ModSource::Forge),
            "url" => Some(ModSource::Url),
            "file" => Some(ModSource::File),
            _ => None,
        }
    }
}

/// Parameters for installing a mod from a downloaded archive.
pub struct InstallRequest<'a> {
    pub db: &'a Database,
    pub dirs: &'a QumaDirs,
    #[allow(dead_code)]
    pub config: &'a crate::config::Config,
    pub forge_mod_id: Option<i64>,
    pub version_id: Option<i64>,
    pub name: &'a str,
    pub slug: Option<&'a str>,
    pub version: &'a str,
    pub archive_path: &'a Path,
    pub source: ModSource,
    pub source_url: Option<&'a str>,
    pub guid: Option<&'a str>,
}

/// Parameters for installing an addon from a downloaded archive.
pub struct InstallAddonRequest<'a> {
    pub db: &'a Database,
    pub dirs: &'a QumaDirs,
    #[allow(dead_code)]
    pub config: &'a crate::config::Config,
    pub forge_addon_id: Option<i64>,
    pub parent_mod_id: i64,
    pub version_id: Option<i64>,
    pub name: &'a str,
    pub slug: Option<&'a str>,
    pub version: &'a str,
    pub mod_version_constraint: Option<&'a str>,
    pub archive_path: &'a Path,
    pub source: ModSource,
    #[allow(dead_code)] // addon source tracking deferred
    pub source_url: Option<&'a str>,
}

pub(crate) struct PreparedModInstall {
    staging_dir: tempfile::TempDir,
    extracted: Vec<ExtractedFile>,
    root_identity: (u64, u64),
    layout: crate::spt::layout::RuntimeLayout,
}

/// Extract and hash private bytes before taking installation-wide exclusion.
pub(crate) fn prepare_mod_install(dirs: &QumaDirs, archive: &Path) -> Result<PreparedModInstall> {
    use std::os::unix::fs::MetadataExt;
    let root = std::fs::metadata(&dirs.root)?;
    let staging_dir = staging_tempdir(dirs)?;
    let layout = crate::spt::layout::detect_layout(&dirs.spt_server)?;
    let extracted = crate::spt::mods::extract_mod_for_layout(archive, staging_dir.path(), layout)?;
    Ok(PreparedModInstall {
        staging_dir,
        extracted,
        root_identity: (root.dev(), root.ino()),
        layout,
    })
}

pub(crate) fn install_prepared_direct_mod(
    prepared: &crate::server_transition::PreparedUpdate,
    req: &InstallRequest<'_>,
    content: PreparedModInstall,
) -> Result<i64> {
    use std::os::unix::fs::MetadataExt;
    prepared.validate(req.dirs)?;
    let root = std::fs::metadata(&req.dirs.root)?;
    anyhow::ensure!(
        content.root_identity == (root.dev(), root.ino())
            && content.layout == crate::spt::layout::detect_layout(&req.dirs.spt_server)?,
        "installation layout changed during preparation; retry"
    );
    req.db
        .check_direct_mod(req.forge_mod_id, None, req.source_url, req.name)?;
    let db_id = install_mod_staged(
        prepared,
        req,
        content.staging_dir,
        content.extracted,
        content.layout,
    )?;
    if let Some(id) = req.forge_mod_id {
        req.db
            .fulfill_unlinked_requests(id, req.version_id, req.version)?;
    }
    Ok(db_id)
}

/// Reviewed execution leaves request and edge completion to the claimed transaction.
pub(crate) fn install_reviewed_mod(
    prepared: &crate::server_transition::PreparedUpdate,
    req: &InstallRequest<'_>,
) -> Result<i64> {
    install_mod_from_archive_under_transition(prepared, req)
}

pub(crate) fn ensure_url_install_name_available(db: &Database, name: &str) -> Result<()> {
    anyhow::ensure!(
        db.get_mod_by_name_or_slug(name)?.is_none(),
        "mod name already installed: {name}"
    );
    Ok(())
}

#[cfg(test)]
pub(crate) fn install_mod_from_archive(req: &InstallRequest<'_>) -> Result<i64> {
    let guard = crate::server_transition::TransitionGuard::try_acquire(req.dirs)?;
    let prepared = tokio::runtime::Runtime::new()?.block_on(
        crate::server_transition::prepare_update(guard, req.config, req.dirs, None, None),
    )?;
    install_mod_from_archive_prepared(&prepared, req)
}

pub fn install_mod_from_archive_prepared(
    prepared: &crate::server_transition::PreparedUpdate,
    req: &InstallRequest<'_>,
) -> Result<i64> {
    prepared.validate(req.dirs)?;
    #[cfg(test)]
    pause_test_bulk_phase(&req.dirs.root, "prepared-install");
    req.db
        .check_direct_mod(req.forge_mod_id, None, req.source_url, req.name)?;
    let db_id = install_mod_from_archive_under_transition(prepared, req)?;
    if let Some(id) = req.forge_mod_id {
        complete_matching_requests(req.db, id)?;
    }
    Ok(db_id)
}

pub(crate) fn complete_matching_requests(db: &Database, forge_mod_id: i64) -> Result<()> {
    let installed = db
        .get_mod_by_forge_id(forge_mod_id)?
        .context("installed request target disappeared")?;
    db.fulfill_unlinked_requests(forge_mod_id, installed.forge_version_id, &installed.version)?;
    Ok(())
}

fn publication_facts_for_paths(
    dirs: &QumaDirs,
    root: &Path,
    paths: &[String],
) -> Result<Vec<crate::headless::publication::SourceFact>> {
    if paths.is_empty() {
        return Ok(Vec::new());
    }
    let layer = if root == dirs.disabled_dir() {
        crate::headless::publication::SourceLayer::Disabled
    } else if root == dirs.runtime_upper() {
        crate::headless::publication::SourceLayer::RuntimeUpper
    } else if root == dirs.mod_overlay() {
        crate::headless::publication::SourceLayer::ModOverlay
    } else {
        crate::headless::publication::SourceLayer::Installed
    };
    paths
        .iter()
        .map(|path| {
            crate::headless::publication::source_fact_from_file_at_layer(dirs, layer.clone(), path)
        })
        .collect()
}

fn publication_absent_facts(
    paths: &[String],
) -> Result<Vec<crate::headless::publication::SourceFact>> {
    if paths.is_empty() {
        return Ok(Vec::new());
    }
    paths
        .iter()
        .map(|path| {
            crate::spt::scoped::relative_path(path)?;
            Ok(crate::headless::publication::source_fact_absent(path))
        })
        .collect()
}

fn publication_facts_for_extracted(
    staging: &Path,
    extracted: &[ExtractedFile],
    layer: crate::headless::publication::SourceLayer,
) -> Result<Vec<crate::headless::publication::SourceFact>> {
    extracted
        .iter()
        .map(|file| {
            crate::spt::scoped::relative_path(&file.path)?;
            crate::headless::publication::source_fact_from_staged_file(
                staging,
                &file.path,
                layer.clone(),
            )
        })
        .collect()
}

fn sync_install_stage(staging: &Path) -> Result<()> {
    crate::spt::scoped::ScopedDir::open(staging)?.sync_tree()
}

fn sync_install_targets(root: &Path, files: &[ExtractedFile]) -> Result<()> {
    let root = root.canonicalize()?;
    for file in files {
        let target = root.join(&file.path);
        anyhow::ensure!(
            target.starts_with(&root),
            "install target escapes destination root"
        );
        std::fs::File::open(&target)
            .with_context(|| format!("sync installed target {}", target.display()))?
            .sync_all()?;
        let mut parent = target.parent().context("install target has no parent")?;
        loop {
            crate::spt::scoped::ScopedDir::open(parent)
                .with_context(|| format!("sync install parent {}", parent.display()))?
                .sync_all()?;
            if parent == root {
                break;
            }
            parent = parent
                .parent()
                .context("install parent escaped destination root")?;
        }
    }
    Ok(())
}

fn install_before_facts(
    dirs: &QumaDirs,
    extracted: &[ExtractedFile],
) -> Result<Vec<crate::headless::publication::SourceFact>> {
    use crate::headless::publication::{
        source_fact_absent, source_fact_from_file_at_layer, SourceFact, SourceLayer,
    };

    let layers = [
        (dirs.runtime_upper(), SourceLayer::RuntimeUpper),
        (dirs.mod_overlay(), SourceLayer::ModOverlay),
        (dirs.spt_server.clone(), SourceLayer::Installed),
    ];
    let mut before = Vec::with_capacity(extracted.len());
    for item in extracted {
        crate::spt::scoped::relative_path(&item.path)?;
        let target = dirs.mod_overlay().join(&item.path);
        match std::fs::symlink_metadata(&target) {
            Ok(_) => anyhow::bail!(
                "install target already exists in mod overlay: {}",
                item.path
            ),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        let disabled = dirs.disabled_dir().join(&item.path);
        match std::fs::symlink_metadata(&disabled) {
            Ok(_) => anyhow::bail!(
                "install target has an existing disabled-stash claim: {}",
                item.path
            ),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        let runtime_upper = dirs.runtime_upper().join(&item.path);
        match std::fs::symlink_metadata(&runtime_upper) {
            Ok(_) => anyhow::bail!(
                "install target has an existing runtime-upper claim: {}",
                item.path
            ),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        let mut found = None;
        for (root, layer) in &layers {
            let path = root.join(&item.path);
            match std::fs::symlink_metadata(&path) {
                Ok(metadata) if metadata.is_file() => {
                    found = Some(source_fact_from_file_at_layer(
                        dirs,
                        layer.clone(),
                        &item.path,
                    )?);
                    break;
                }
                Ok(_) => anyhow::bail!("install target is not a regular file: {}", item.path),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
        if found.as_ref().is_some_and(|fact: &SourceFact| {
            matches!(
                fact.provenance,
                crate::headless::publication::SourceProvenance::Present {
                    layer: SourceLayer::ModOverlay,
                    ..
                }
            )
        }) {
            anyhow::bail!(
                "install target already has a mod-overlay claim: {}",
                item.path
            );
        }
        before.push(found.unwrap_or_else(|| source_fact_absent(&item.path)));
    }
    Ok(before)
}

pub(crate) fn metadata_files(
    files: &[InstalledFile],
) -> Vec<crate::headless::publication::MetadataFile> {
    let mut result: Vec<_> = files
        .iter()
        .map(|file| crate::headless::publication::MetadataFile {
            path: file.file_path.clone(),
            hash: file.file_hash.clone(),
            size: file.file_size,
            source: file.source.clone(),
        })
        .collect();
    result.sort_by(|left, right| left.path.cmp(&right.path));
    result
}

fn metadata_files_for_extracted(
    files: &[ExtractedFile],
) -> Vec<crate::headless::publication::MetadataFile> {
    let mut result: Vec<_> = files
        .iter()
        .map(|file| crate::headless::publication::MetadataFile {
            path: file.path.clone(),
            hash: Some(file.hash.clone()),
            size: Some(file.size as i64),
            source: "archive".into(),
        })
        .collect();
    result.sort_by(|left, right| left.path.cmp(&right.path));
    result
}

pub(crate) fn metadata_mod(
    mod_info: &InstalledMod,
    files: &[InstalledFile],
) -> crate::headless::publication::MetadataOwner {
    crate::headless::publication::MetadataOwner {
        kind: "mod".into(),
        id: Some(mod_info.id),
        forge_id: mod_info.forge_mod_id,
        forge_version_id: mod_info.forge_version_id,
        parent_mod_id: None,
        parent_forge_id: None,
        name: mod_info.name.clone(),
        slug: mod_info.slug.clone(),
        version: mod_info.version.clone(),
        disabled: mod_info.disabled,
        source: Some(mod_info.source.clone()),
        source_url: mod_info.source_url.clone(),
        guid: mod_info.guid.clone(),
        group_id: mod_info.group_id,
        mod_version_constraint: None,
        files: metadata_files(files),
    }
}

pub(crate) fn metadata_addon(
    addon: &InstalledAddon,
    files: &[InstalledFile],
) -> crate::headless::publication::MetadataOwner {
    crate::headless::publication::MetadataOwner {
        kind: "addon".into(),
        id: Some(addon.id),
        forge_id: Some(addon.forge_addon_id),
        forge_version_id: Some(addon.forge_version_id),
        parent_mod_id: Some(addon.parent_mod_id),
        parent_forge_id: None,
        name: addon.name.clone(),
        slug: addon.slug.clone(),
        version: addon.version.clone(),
        disabled: addon.disabled,
        source: None,
        source_url: None,
        guid: None,
        group_id: None,
        mod_version_constraint: addon.mod_version_constraint.clone(),
        files: metadata_files(files),
    }
}

fn metadata_mod_install(
    req: &InstallRequest<'_>,
    extracted: &[ExtractedFile],
) -> crate::headless::publication::MetadataOwner {
    crate::headless::publication::MetadataOwner {
        kind: "mod".into(),
        id: None,
        forge_id: req.forge_mod_id,
        forge_version_id: req.version_id,
        parent_mod_id: None,
        parent_forge_id: None,
        name: req.name.into(),
        slug: req.slug.map(str::to_owned),
        version: req.version.into(),
        disabled: false,
        source: Some(req.source.as_str().into()),
        source_url: req.source_url.map(str::to_owned),
        guid: req.guid.map(str::to_owned),
        group_id: None,
        mod_version_constraint: None,
        files: metadata_files_for_extracted(extracted),
    }
}

fn metadata_addon_install(
    req: &InstallAddonRequest<'_>,
    extracted: &[ExtractedFile],
) -> crate::headless::publication::MetadataOwner {
    crate::headless::publication::MetadataOwner {
        kind: "addon".into(),
        id: None,
        forge_id: req.forge_addon_id,
        forge_version_id: req.version_id,
        parent_mod_id: Some(req.parent_mod_id),
        parent_forge_id: None,
        name: req.name.into(),
        slug: req.slug.map(str::to_owned),
        version: req.version.into(),
        disabled: false,
        source: None,
        source_url: None,
        guid: None,
        group_id: None,
        mod_version_constraint: req.mod_version_constraint.map(str::to_owned),
        files: metadata_files_for_extracted(extracted),
    }
}

fn update_affects_server(old_paths: &[String], extracted: &[ExtractedFile]) -> bool {
    old_paths
        .iter()
        .any(|path| crate::spt::layout::is_server_path(path))
        || extracted
            .iter()
            .any(|file| crate::spt::layout::is_server_path(&file.path))
}

fn update_before_facts(
    dirs: &QumaDirs,
    root: &Path,
    old_paths: &[String],
    extracted: &[ExtractedFile],
) -> Result<Vec<crate::headless::publication::SourceFact>> {
    let mut facts = publication_facts_for_paths(dirs, root, old_paths)?;
    let old: std::collections::BTreeSet<_> = old_paths.iter().map(String::as_str).collect();
    for file in extracted
        .iter()
        .filter(|file| !old.contains(file.path.as_str()))
    {
        let absent = crate::headless::publication::source_fact_absent(&file.path);
        crate::headless::publication::verify_source_facts(dirs, std::slice::from_ref(&absent))
            .with_context(|| {
                format!(
                    "cannot prove absence of update path outside the installed manifest: {}",
                    file.path
                )
            })?;
        facts.push(absent);
    }
    Ok(facts)
}

fn update_boot_requirement(
    db: &Database,
    old_paths: &[String],
    extracted: &[ExtractedFile],
) -> Result<Option<crate::headless::publication::BootFence>> {
    if update_affects_server(old_paths, extracted) {
        Ok(Some(db.headless_publication()?.fence.unwrap_or(
            crate::headless::publication::BootFence::Stopped,
        )))
    } else {
        Ok(None)
    }
}

#[allow(clippy::too_many_arguments)] // Keep the existing operation boundary and its explicit authority inputs.
fn begin_update_publication(
    transition: &crate::server_transition::TransitionGuard,
    db: &Database,
    dirs: &QumaDirs,
    prefix: &str,
    old_paths: Vec<String>,
    extracted: &[ExtractedFile],
    before: Vec<crate::headless::publication::SourceFact>,
    target: Vec<crate::headless::publication::SourceFact>,
    metadata: crate::headless::publication::MetadataEvidence,
) -> Result<crate::headless::publication::PublicationWrite> {
    if update_affects_server(&old_paths, extracted) {
        begin_server_publication_for_files(transition, db, dirs, prefix, before, target, metadata)
    } else {
        begin_publication_for_files_with_before_and_metadata(
            transition, db, dirs, prefix, before, target, metadata,
        )
    }
}

fn sync_deleted_parents(root: &Path, paths: &[String]) -> Result<()> {
    if paths.is_empty() {
        return Ok(());
    }
    let root = root.canonicalize()?;
    let mut parents = std::collections::BTreeSet::new();
    for path in paths {
        let relative = crate::spt::scoped::relative_path(path)?;
        let mut parent = root
            .join(relative)
            .parent()
            .map(Path::to_path_buf)
            .context("deleted update path has no parent")?;
        loop {
            anyhow::ensure!(
                parent.starts_with(&root),
                "deleted update parent escaped root"
            );
            parents.insert(parent.clone());
            if parent == root {
                break;
            }
            parent = parent
                .parent()
                .context("deleted update parent escaped root")?
                .to_path_buf();
        }
    }
    for parent in parents {
        if parent.exists() {
            crate::spt::scoped::ScopedDir::open(&parent)
                .with_context(|| format!("sync deleted parent {}", parent.display()))?
                .sync_all()?;
        }
    }
    Ok(())
}

fn begin_publication_for_files_with_before_and_metadata(
    transition: &crate::server_transition::TransitionGuard,
    db: &Database,
    dirs: &QumaDirs,
    prefix: &str,
    before: Vec<crate::headless::publication::SourceFact>,
    facts: Vec<crate::headless::publication::SourceFact>,
    metadata: crate::headless::publication::MetadataEvidence,
) -> Result<crate::headless::publication::PublicationWrite> {
    begin_publication_for_files_with_pending(
        transition, db, dirs, prefix, before, facts, metadata, None, None, None,
    )
}

#[allow(clippy::too_many_arguments)]
fn begin_server_publication_for_files(
    transition: &crate::server_transition::TransitionGuard,
    db: &Database,
    dirs: &QumaDirs,
    prefix: &str,
    before: Vec<crate::headless::publication::SourceFact>,
    facts: Vec<crate::headless::publication::SourceFact>,
    metadata: crate::headless::publication::MetadataEvidence,
) -> Result<crate::headless::publication::PublicationWrite> {
    begin_publication_for_files_with_pending(
        transition,
        db,
        dirs,
        prefix,
        before,
        facts,
        metadata,
        None,
        Some(
            db.headless_publication()?
                .fence
                .unwrap_or(crate::headless::publication::BootFence::Stopped),
        ),
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn begin_install_publication(
    transition: &crate::server_transition::TransitionGuard,
    db: &Database,
    dirs: &QumaDirs,
    prefix: &str,
    before: Vec<crate::headless::publication::SourceFact>,
    facts: Vec<crate::headless::publication::SourceFact>,
    metadata: crate::headless::publication::MetadataEvidence,
    files: &[ExtractedFile],
    install_stage: &crate::headless::publication::InstallStage,
) -> Result<crate::headless::publication::PublicationWrite> {
    let boot_requirement = if files
        .iter()
        .any(|file| crate::spt::layout::is_server_path(&file.path))
    {
        Some(
            db.headless_publication()?
                .fence
                .unwrap_or(crate::headless::publication::BootFence::Stopped),
        )
    } else {
        None
    };
    begin_publication_for_files_with_pending(
        transition,
        db,
        dirs,
        prefix,
        before,
        facts,
        metadata,
        None,
        boot_requirement,
        Some(install_stage.clone()),
    )
}

#[allow(clippy::too_many_arguments)] // Keep the existing operation boundary and its explicit authority inputs.
fn begin_publication_for_files_with_pending(
    transition: &crate::server_transition::TransitionGuard,
    db: &Database,
    dirs: &QumaDirs,
    prefix: &str,
    before: Vec<crate::headless::publication::SourceFact>,
    facts: Vec<crate::headless::publication::SourceFact>,
    metadata: crate::headless::publication::MetadataEvidence,
    pending: Option<crate::headless::publication::PendingUpdateIntent>,
    boot_requirement: Option<crate::headless::publication::BootFence>,
    install_stage: Option<crate::headless::publication::InstallStage>,
) -> Result<crate::headless::publication::PublicationWrite> {
    let retirements = before
        .iter()
        .filter(|old| {
            old.present
                && (!facts.iter().any(|new| new.path == old.path && new.present)
                    || facts.iter().any(|new| {
                        new.path == old.path
                            && matches!(
                                new.provenance,
                                crate::headless::publication::SourceProvenance::Present {
                                    layer: crate::headless::publication::SourceLayer::Disabled,
                                    ..
                                }
                            )
                    }))
        })
        .filter_map(|old| {
            Some(crate::headless::publication::RetirementWitness {
                source_path: old.path.clone(),
                prior_sha256: old.sha256.clone()?,
                role: crate::headless::provisioning::inventory::locator_role(std::path::Path::new(
                    &old.path,
                ))
                .into(),
                reason: if facts.iter().any(|new| {
                    new.path == old.path
                        && matches!(
                            new.provenance,
                            crate::headless::publication::SourceProvenance::Present {
                                layer: crate::headless::publication::SourceLayer::Disabled,
                                ..
                            }
                        )
                }) {
                    "disabled".into()
                } else {
                    "publication replacement".into()
                },
            })
        })
        .collect();
    let mut intent = crate::headless::publication::WriteIntent::new(
        crate::headless::publication::next_write_id(prefix),
        None,
        facts,
        boot_requirement,
    )
    .with_before(before)
    .with_metadata(metadata)
    .with_retirements(retirements);
    if let Some(pending) = pending {
        intent = intent.with_pending_update(pending);
    }
    intent.install_stage = install_stage;
    crate::headless::publication::PublicationWrite::begin(dirs, db, transition, intent)
}

pub(crate) fn install_mod_from_archive_under_transition(
    prepared: &crate::server_transition::PreparedUpdate,
    req: &InstallRequest<'_>,
) -> Result<i64> {
    prepared.validate(req.dirs)?;
    let layout = crate::spt::layout::detect_layout(&req.dirs.spt_server)?;
    let staging_dir = staging_tempdir(req.dirs)?;
    let extracted =
        crate::spt::mods::extract_mod_for_layout(req.archive_path, staging_dir.path(), layout)?;
    install_mod_staged(prepared, req, staging_dir, extracted, layout)
}

fn install_mod_staged(
    prepared: &crate::server_transition::PreparedUpdate,
    req: &InstallRequest<'_>,
    staging_dir: tempfile::TempDir,
    extracted: Vec<ExtractedFile>,
    layout: crate::spt::layout::RuntimeLayout,
) -> Result<i64> {
    prepared.validate(req.dirs)?;
    let transition = prepared.transition_guard();
    if matches!(req.source, ModSource::Url) {
        ensure_url_install_name_available(req.db, req.name)?;
    }
    tracing::info!(
        mod_name = req.name,
        mod_id = ?req.forge_mod_id,
        version = req.version,
        source = req.source.as_str(),
        "installing mod from archive"
    );

    anyhow::ensure!(
        crate::spt::layout::detect_layout(&req.dirs.spt_server)? == layout,
        "SPT runtime layout changed during installation"
    );
    sync_install_stage(staging_dir.path())?;
    let metadata = metadata_mod_install(req, &extracted);
    let before = install_before_facts(req.dirs, &extracted)?;
    let install_stage =
        crate::headless::publication::InstallStage::capture(req.dirs, staging_dir.path())?;
    let publication = begin_install_publication(
        transition,
        req.db,
        req.dirs,
        "mod-install",
        before,
        publication_facts_for_extracted(
            staging_dir.path(),
            &extracted,
            crate::headless::publication::SourceLayer::ModOverlay,
        )?,
        crate::headless::publication::MetadataEvidence::new(
            crate::headless::publication::MetadataState::Absent(metadata.clone()),
            crate::headless::publication::MetadataState::Present(metadata),
        ),
        &extracted,
        &install_stage,
    )?;
    let staging_dir = RecoverableInstallStage(Some(staging_dir));
    let recovery = publication.clone();
    let installed = (|| -> Result<i64> {
        prepared.validate(req.dirs)?;
        anyhow::ensure!(
            crate::spt::layout::detect_layout(&req.dirs.spt_server)? == layout,
            "SPT runtime layout changed before installation metadata commit"
        );
        let tx = req.db.begin_transaction()?;
        let db_id = req.db.insert_mod(
            req.forge_mod_id,
            req.version_id,
            req.name,
            req.slug,
            req.version,
            req.source.as_str(),
            req.source_url,
            req.guid,
        )?;
        record_extracted_files(req.db, db_id, &extracted)?;
        tx.commit()?;

        // DB committed — now move files from staging to the live directory.
        prepared.validate(req.dirs)?;
        anyhow::ensure!(
            crate::spt::layout::detect_layout(&req.dirs.spt_server)? == layout,
            "SPT runtime layout changed before installation file placement"
        );
        move_staged_files(staging_dir.path(), &req.dirs.mod_overlay(), &extracted)?;
        sync_install_targets(&req.dirs.mod_overlay(), &extracted)?;

        tracing::debug!(
            db_id,
            file_count = extracted.len(),
            "mod installed, files recorded"
        );
        publication.seal(req.db, transition)?;
        Ok(db_id)
    })();
    let db_id = installed.map_err(|error| recovery.install_failure(error))?;
    staging_dir.cleanup(req.dirs, &install_stage)?;
    Ok(db_id)
}

/// Reviewed add-ons leave request/edge completion to their claimed transaction.
pub(crate) fn install_reviewed_addon(
    prepared: &crate::server_transition::PreparedUpdate,
    req: &InstallAddonRequest<'_>,
) -> Result<i64> {
    install_addon_from_archive_under_transition(prepared, req)
}

#[cfg(test)]
pub(crate) fn install_addon_from_archive(req: &InstallAddonRequest<'_>) -> Result<i64> {
    let guard = crate::server_transition::TransitionGuard::try_acquire(req.dirs)?;
    let prepared = tokio::runtime::Runtime::new()?.block_on(
        crate::server_transition::prepare_update(guard, req.config, req.dirs, None, None),
    )?;
    install_addon_from_archive_prepared(&prepared, req)
}

#[cfg(test)]
async fn install_mod_from_archive_async(req: &InstallRequest<'_>) -> Result<i64> {
    let guard = crate::server_transition::acquire(req.dirs).await?;
    let prepared =
        crate::server_transition::prepare_update(guard, req.config, req.dirs, None, None).await?;
    install_mod_from_archive_prepared(&prepared, req)
}

#[cfg(test)]
async fn install_addon_from_archive_async(req: &InstallAddonRequest<'_>) -> Result<i64> {
    let guard = crate::server_transition::acquire(req.dirs).await?;
    let prepared =
        crate::server_transition::prepare_update(guard, req.config, req.dirs, None, None).await?;
    install_addon_from_archive_prepared(&prepared, req)
}

pub fn install_addon_from_archive_prepared(
    prepared: &crate::server_transition::PreparedUpdate,
    req: &InstallAddonRequest<'_>,
) -> Result<i64> {
    prepared.validate(req.dirs)?;
    req.db.check_direct_subjects(&[format!(
        "addon:forge:{}",
        req.forge_addon_id.context("missing add-on identity")?
    )])?;
    let parent = req
        .db
        .get_mod(req.parent_mod_id)?
        .context("add-on parent disappeared")?;
    req.db.check_direct_mod(
        parent.forge_mod_id,
        Some(parent.id),
        parent.source_url.as_deref(),
        &parent.name,
    )?;
    install_addon_from_archive_under_transition(prepared, req)
}

fn install_addon_from_archive_under_transition(
    prepared: &crate::server_transition::PreparedUpdate,
    req: &InstallAddonRequest<'_>,
) -> Result<i64> {
    prepared.validate(req.dirs)?;
    let transition = prepared.transition_guard();
    tracing::info!(
        addon_name = req.name,
        addon_id = ?req.forge_addon_id,
        parent_mod_id = req.parent_mod_id,
        version = req.version,
        source = req.source.as_str(),
        "installing addon from archive"
    );

    let forge_addon_id = req
        .forge_addon_id
        .ok_or_else(|| anyhow::anyhow!("addon installation requires forge_addon_id"))?;
    let version_id = req
        .version_id
        .ok_or_else(|| anyhow::anyhow!("addon installation requires version_id"))?;
    let parent = req
        .db
        .get_mod(req.parent_mod_id)?
        .ok_or_else(|| anyhow::anyhow!("addon parent mod is no longer installed"))?;
    let layout = crate::spt::layout::detect_layout(&req.dirs.spt_server)?;
    let staging_dir = staging_tempdir(req.dirs)?;
    let extracted =
        crate::spt::mods::extract_mod_for_layout(req.archive_path, staging_dir.path(), layout)?;
    prepared.validate(req.dirs)?;
    anyhow::ensure!(
        crate::spt::layout::detect_layout(&req.dirs.spt_server)? == layout,
        "SPT runtime layout changed during installation"
    );
    if req
        .db
        .get_mod(req.parent_mod_id)?
        .as_ref()
        .map(|m| m.version.as_str())
        != Some(parent.version.as_str())
    {
        anyhow::bail!("addon parent changed during installation preparation");
    }
    sync_install_stage(staging_dir.path())?;
    let metadata = metadata_addon_install(req, &extracted);
    let before = install_before_facts(req.dirs, &extracted)?;
    let install_stage =
        crate::headless::publication::InstallStage::capture(req.dirs, staging_dir.path())?;
    let publication = begin_install_publication(
        transition,
        req.db,
        req.dirs,
        "addon-install",
        before,
        publication_facts_for_extracted(
            staging_dir.path(),
            &extracted,
            crate::headless::publication::SourceLayer::ModOverlay,
        )?,
        crate::headless::publication::MetadataEvidence::new(
            crate::headless::publication::MetadataState::Absent(metadata.clone()),
            crate::headless::publication::MetadataState::Present(metadata),
        ),
        &extracted,
        &install_stage,
    )?;
    let staging_dir = RecoverableInstallStage(Some(staging_dir));
    let recovery = publication.clone();
    let installed = (|| -> Result<i64> {
        prepared.validate(req.dirs)?;
        anyhow::ensure!(
            crate::spt::layout::detect_layout(&req.dirs.spt_server)? == layout,
            "SPT runtime layout changed before addon metadata commit"
        );
        let tx = req.db.begin_transaction()?;
        let db_id = req.db.insert_addon(
            forge_addon_id,
            req.parent_mod_id,
            version_id,
            req.name,
            req.slug,
            req.version,
            req.mod_version_constraint,
        )?;
        record_extracted_addon_files(req.db, db_id, &extracted)?;
        tx.commit()?;

        prepared.validate(req.dirs)?;
        anyhow::ensure!(
            crate::spt::layout::detect_layout(&req.dirs.spt_server)? == layout,
            "SPT runtime layout changed before addon file placement"
        );
        move_staged_files(staging_dir.path(), &req.dirs.mod_overlay(), &extracted)?;
        sync_install_targets(&req.dirs.mod_overlay(), &extracted)?;

        tracing::debug!(
            db_id,
            file_count = extracted.len(),
            "addon installed, files recorded"
        );
        publication.seal(req.db, transition)?;
        Ok(db_id)
    })();
    let db_id = installed.map_err(|error| recovery.install_failure(error))?;
    staging_dir.cleanup(req.dirs, &install_stage)?;
    Ok(db_id)
}

/// Replace a mod's files from an archive.
///
/// `version_id` is the Forge version; a mod installed from a URL has none, and
/// passes its new download URL as `source_url` instead.
#[allow(clippy::too_many_arguments)]
pub fn update_mod_from_archive(
    prepared: &crate::server_transition::PreparedUpdate,
    db: &Database,
    dirs: &QumaDirs,
    config: &crate::config::Config,
    mod_db_id: i64,
    version_id: Option<i64>,
    version_str: &str,
    archive_path: &Path,
    source_url: Option<&str>,
) -> Result<()> {
    prepared.validate(dirs)?;
    let old = db.get_mod(mod_db_id)?.context("update mod disappeared")?;
    db.check_direct_mod(
        old.forge_mod_id,
        Some(old.id),
        old.source_url.as_deref(),
        &old.name,
    )?;
    update_reviewed_mod(
        prepared,
        db,
        dirs,
        config,
        mod_db_id,
        version_id,
        version_str,
        archive_path,
        source_url,
    )
}

/// Publishes an update after the caller has proved the exact subject via a
/// started queue claim or the direct wrapper's conflict check.
#[allow(clippy::too_many_arguments)]
pub(crate) fn update_reviewed_mod(
    prepared: &crate::server_transition::PreparedUpdate,
    db: &Database,
    dirs: &QumaDirs,
    config: &crate::config::Config,
    mod_db_id: i64,
    version_id: Option<i64>,
    version_str: &str,
    archive_path: &Path,
    source_url: Option<&str>,
) -> Result<()> {
    prepared.validate(dirs)?;
    anyhow::ensure!(
        version_id.is_some() || source_url.is_some(),
        "update needs either a Forge version id or a source URL"
    );
    tracing::info!(
        mod_db_id,
        version = version_str,
        "updating mod from archive"
    );
    let original_layout = crate::spt::layout::detect_layout(&dirs.spt_server)?;
    let staging_dir = staging_tempdir(dirs)?;
    let extracted = crate::spt::mods::extract_mod_for_layout(
        archive_path,
        staging_dir.path(),
        original_layout,
    )?;
    prepared.validate(dirs)?;
    anyhow::ensure!(
        crate::spt::layout::detect_layout(&dirs.spt_server)? == original_layout,
        "SPT runtime layout changed during mod update preparation"
    );

    let old_files = db.get_files_for_mod(mod_db_id)?;
    let old_paths: Vec<String> = old_files.iter().map(|f| f.file_path.clone()).collect();
    tracing::debug!(
        old_file_count = old_paths.len(),
        new_file_count = extracted.len(),
        "replacing mod files"
    );
    let mod_info = db
        .get_mod(mod_db_id)?
        .ok_or_else(|| anyhow::anyhow!("mod not found for update"))?;
    let effective_root = resolve_mod_root(dirs, mod_info.disabled);
    let before_metadata = metadata_mod(&mod_info, &old_files);
    let before_metadata_evidence = serde_json::to_string(
        &crate::headless::publication::MetadataState::Present(before_metadata.clone()),
    )?;
    let mut after_metadata = before_metadata.clone();
    after_metadata.version = version_str.to_owned();
    after_metadata.files = metadata_files_for_extracted(&extracted);
    match (version_id, source_url) {
        (Some(id), _) => after_metadata.forge_version_id = Some(id),
        (None, Some(url)) => after_metadata.source_url = Some(url.to_owned()),
        (None, None) => unreachable!("update selection validated above"),
    }
    let before = update_before_facts(dirs, &effective_root, &old_paths, &extracted)?;
    let target_facts = publication_facts_for_extracted(
        staging_dir.path(),
        &extracted,
        if mod_info.disabled {
            crate::headless::publication::SourceLayer::Disabled
        } else {
            crate::headless::publication::SourceLayer::ModOverlay
        },
    )?;
    let metadata = crate::headless::publication::MetadataEvidence::new(
        crate::headless::publication::MetadataState::Present(before_metadata),
        crate::headless::publication::MetadataState::Present(after_metadata),
    );
    let publication = begin_update_publication(
        prepared.transition_guard(),
        db,
        dirs,
        "mod-update",
        old_paths.clone(),
        &extracted,
        before,
        target_facts,
        metadata,
    )?;
    crate::backup::auto_backup_mod(db, dirs, config, mod_db_id, "auto_update")?;

    let mod_info = db
        .get_mod(mod_db_id)?
        .ok_or_else(|| anyhow::anyhow!("mod not found for update"))?;
    let effective_root = resolve_mod_root(dirs, mod_info.disabled);

    // Copy new files first (overwriting any shared with old version), so that
    // if copying fails mid-way the old files that weren't overwritten remain
    // intact. This is strictly safer than delete-all-then-copy-all.
    move_staged_files(staging_dir.path(), &effective_root, &extracted)?;
    let stale_paths = compute_stale_paths(&old_paths, &extracted);
    remove_stale_files_known(&effective_root, &stale_paths, &extracted)?;
    db.validate_publication_metadata(&before_metadata_evidence)?;

    let tx = db.begin_transaction()?;
    db.delete_files_for_mod(mod_db_id)?;
    record_extracted_files(db, mod_db_id, &extracted)?;
    match (version_id, source_url) {
        (Some(id), _) => db.update_mod(mod_db_id, id, version_str)?,
        (None, Some(url)) => db.update_mod_source(mod_db_id, version_str, url)?,
        (None, None) => anyhow::bail!("update needs either a Forge version id or a source URL"),
    };
    tx.commit()?;
    publication.seal(db, prepared.transition_guard())?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub fn update_addon_from_archive(
    prepared: &crate::server_transition::PreparedUpdate,
    db: &Database,
    dirs: &QumaDirs,
    config: &crate::config::Config,
    addon_db_id: i64,
    version_id: i64,
    version_str: &str,
    mod_version_constraint: Option<&str>,
    archive_path: &Path,
) -> Result<()> {
    prepared.validate(dirs)?;
    let old = db
        .get_addon(addon_db_id)?
        .context("update add-on disappeared")?;
    db.check_direct_subjects(&[
        format!("addon:forge:{}", old.forge_addon_id),
        format!("addon:local:{}", old.id),
    ])?;
    update_reviewed_addon(
        prepared,
        db,
        dirs,
        config,
        addon_db_id,
        version_id,
        version_str,
        mod_version_constraint,
        archive_path,
    )
}

/// Add-on counterpart of [`update_reviewed_mod`]; authorization is separate
/// from publication and never substitutes for its file and metadata evidence.
#[allow(clippy::too_many_arguments)]
pub(crate) fn update_reviewed_addon(
    prepared: &crate::server_transition::PreparedUpdate,
    db: &Database,
    dirs: &QumaDirs,
    config: &crate::config::Config,
    addon_db_id: i64,
    version_id: i64,
    version_str: &str,
    mod_version_constraint: Option<&str>,
    archive_path: &Path,
) -> Result<()> {
    prepared.validate(dirs)?;
    anyhow::ensure!(
        !version_str.trim().is_empty(),
        "addon version must not be empty"
    );
    tracing::info!(
        addon_db_id,
        version = version_str,
        "updating addon from archive"
    );
    let original_layout = crate::spt::layout::detect_layout(&dirs.spt_server)?;
    let staging_dir = staging_tempdir(dirs)?;
    let extracted = crate::spt::mods::extract_mod_for_layout(
        archive_path,
        staging_dir.path(),
        original_layout,
    )?;
    prepared.validate(dirs)?;
    anyhow::ensure!(
        crate::spt::layout::detect_layout(&dirs.spt_server)? == original_layout,
        "SPT runtime layout changed during addon update preparation"
    );

    let old_files = db.get_files_for_addon(addon_db_id)?;
    let old_paths: Vec<String> = old_files.iter().map(|f| f.file_path.clone()).collect();
    tracing::debug!(
        old_file_count = old_paths.len(),
        new_file_count = extracted.len(),
        "replacing addon files"
    );
    let addon = db
        .get_addon(addon_db_id)?
        .ok_or_else(|| anyhow::anyhow!("addon not found"))?;
    let effective_root = resolve_mod_root(dirs, addon.disabled);
    let parent = db
        .get_mod(addon.parent_mod_id)?
        .ok_or_else(|| anyhow::anyhow!("addon parent is no longer installed"))?;
    if let Some(constraint) = mod_version_constraint {
        anyhow::ensure!(
            crate::cli::common::version_satisfies_constraint(&parent.version, constraint),
            "addon version constraint {constraint:?} does not match current parent version {:?}",
            parent.version
        );
    }
    let before_metadata = metadata_addon(&addon, &old_files);
    let before_metadata_evidence = serde_json::to_string(
        &crate::headless::publication::MetadataState::Present(before_metadata.clone()),
    )?;
    let mut after_metadata = before_metadata.clone();
    after_metadata.forge_version_id = Some(version_id);
    after_metadata.version = version_str.to_owned();
    after_metadata.mod_version_constraint = mod_version_constraint.map(str::to_owned);
    after_metadata.files = metadata_files_for_extracted(&extracted);
    let target_facts = publication_facts_for_extracted(
        staging_dir.path(),
        &extracted,
        if addon.disabled {
            crate::headless::publication::SourceLayer::Disabled
        } else {
            crate::headless::publication::SourceLayer::ModOverlay
        },
    )?;
    let metadata = crate::headless::publication::MetadataEvidence::new(
        crate::headless::publication::MetadataState::Present(before_metadata),
        crate::headless::publication::MetadataState::Present(after_metadata),
    );
    let before = update_before_facts(dirs, &effective_root, &old_paths, &extracted)?;
    let publication = begin_update_publication(
        prepared.transition_guard(),
        db,
        dirs,
        "addon-update",
        old_paths.clone(),
        &extracted,
        before,
        target_facts,
        metadata,
    )?;

    // Get addon to back up parent mod
    crate::backup::auto_backup_mod(db, dirs, config, addon.parent_mod_id, "auto_update_addon")?;

    // Copy new files first (overwriting any shared with old version), so that
    // if copying fails mid-way the old files that weren't overwritten remain
    // intact. This is strictly safer than delete-all-then-copy-all.
    move_staged_files(staging_dir.path(), &effective_root, &extracted)?;
    let stale_paths = compute_stale_paths(&old_paths, &extracted);
    remove_stale_files_known(&effective_root, &stale_paths, &extracted)?;
    db.validate_publication_metadata(&before_metadata_evidence)?;

    let tx = db.begin_transaction()?;
    db.delete_files_for_addon(addon_db_id)?;
    record_extracted_addon_files(db, addon_db_id, &extracted)?;
    db.update_addon(addon_db_id, version_id, version_str, mod_version_constraint)?;
    tx.commit()?;
    publication.seal(db, prepared.transition_guard())?;
    Ok(())
}

/// Apply a mod update using brief DB locks suitable for the web context.
///
/// This is the async counterpart of [`update_mod_from_archive`]: it performs the
/// same 3-step update (read old paths, filesystem swap, DB write) but splits
/// each step into a separate [`actix_web::web::block`] call so the DB mutex is
/// never held across slow filesystem I/O.
///
/// A `pending_updates` marker row is written to the database *before* any
/// destructive filesystem work begins. If the process crashes between the
/// filesystem swap and the final DB commit, [`recover_pending_updates`] will
/// detect and resolve the inconsistency on the next startup.
///
/// `extracted` must be the files already extracted to `staging_path` (e.g. via
/// [`crate::spt::mods::extract_mod`]).
#[allow(clippy::too_many_arguments)]
#[allow(dead_code)] // Retained direct/recovery API; web producers now stage instead.
pub async fn apply_mod_update(
    prepared: crate::server_transition::PreparedUpdate,
    db: Arc<parking_lot::Mutex<Database>>,
    dirs: QumaDirs,
    config: crate::config::Config,
    staging_path: PathBuf,
    extracted: Vec<ExtractedFile>,
    mod_db_id: i64,
    version_id: i64,
    version_str: String,
) -> Result<()> {
    apply_mod_update_with_swap(
        prepared,
        db,
        dirs,
        config,
        staging_path,
        extracted,
        mod_db_id,
        version_id,
        version_str,
        move_staged_files,
    )
    .await
}

/// Apply an update while retaining the staging owner in each dispatched blocking
/// phase. Dropping the request future cannot remove the stage underneath a swap,
/// but it also cannot dispatch later metadata or sealing phases.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) async fn apply_mod_update_owned_stage(
    prepared: crate::server_transition::PreparedUpdate,
    db: Arc<parking_lot::Mutex<Database>>,
    dirs: QumaDirs,
    config: crate::config::Config,
    staging: OwnedStagingDir,
    extracted: Vec<ExtractedFile>,
    mod_db_id: i64,
    version_id: i64,
    version_str: String,
) -> Result<()> {
    apply_mod_update_owned_stage_with_swap(
        prepared,
        db,
        dirs,
        config,
        staging,
        extracted,
        mod_db_id,
        version_id,
        version_str,
        move_staged_files,
    )
    .await
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
async fn apply_mod_update_owned_stage_with_swap(
    prepared: crate::server_transition::PreparedUpdate,
    db: Arc<parking_lot::Mutex<Database>>,
    dirs: QumaDirs,
    config: crate::config::Config,
    staging: OwnedStagingDir,
    extracted: Vec<ExtractedFile>,
    mod_db_id: i64,
    version_id: i64,
    version_str: String,
    swap: impl FnOnce(&Path, &Path, &[ExtractedFile]) -> Result<()> + Send + 'static,
) -> Result<()> {
    let staging_path = staging.path().to_path_buf();
    let staging = Arc::new(staging);
    apply_mod_update_with_stage_owner(
        prepared,
        db,
        dirs,
        config,
        staging_path,
        Some(staging),
        extracted,
        mod_db_id,
        version_id,
        version_str,
        swap,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn apply_mod_update_with_swap(
    prepared: crate::server_transition::PreparedUpdate,
    db: Arc<parking_lot::Mutex<Database>>,
    dirs: QumaDirs,
    config: crate::config::Config,
    staging_path: PathBuf,
    extracted: Vec<ExtractedFile>,
    mod_db_id: i64,
    version_id: i64,
    version_str: String,
    swap: impl FnOnce(&Path, &Path, &[ExtractedFile]) -> Result<()> + Send + 'static,
) -> Result<()> {
    apply_mod_update_with_stage_owner(
        prepared,
        db,
        dirs,
        config,
        staging_path,
        None,
        extracted,
        mod_db_id,
        version_id,
        version_str,
        swap,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn apply_mod_update_with_stage_owner(
    prepared: crate::server_transition::PreparedUpdate,
    db: Arc<parking_lot::Mutex<Database>>,
    dirs: QumaDirs,
    config: crate::config::Config,
    staging_path: PathBuf,
    stage_owner: Option<Arc<OwnedStagingDir>>,
    extracted: Vec<ExtractedFile>,
    mod_db_id: i64,
    version_id: i64,
    version_str: String,
    swap: impl FnOnce(&Path, &Path, &[ExtractedFile]) -> Result<()> + Send + 'static,
) -> Result<()> {
    // Step 1: Capture the current owner and claims for the pending write (brief DB lock)
    let stage_owner_for_swap = stage_owner.clone();
    let swap = move |staging: &Path, destination: &Path, files: &[ExtractedFile]| {
        let _stage_owner = stage_owner_for_swap;
        swap(staging, destination, files)
    };
    let db_step1 = db.clone();
    let dirs_backup = dirs.clone();
    prepared.validate(&dirs)?;
    let ownership = prepared.clone();
    let (old_paths, is_disabled) = actix_web::web::block(move || {
        ownership.validate(&dirs_backup)?;
        let _svm = ownership.svm().map(|s| s.write());
        let db = db_step1.lock();
        let mod_info = db
            .get_mod(mod_db_id)?
            .ok_or_else(|| anyhow::anyhow!("mod not found for update"))?;
        db.check_direct_mod(
            mod_info.forge_mod_id,
            Some(mod_info.id),
            mod_info.source_url.as_deref(),
            &mod_info.name,
        )?;
        let is_disabled = mod_info.disabled;
        let files = db.get_files_for_mod(mod_db_id)?;
        let old_paths: Vec<String> = files.into_iter().map(|f| f.file_path).collect();
        Ok::<_, anyhow::Error>((old_paths, is_disabled))
    })
    .await??;
    let effective_root = resolve_mod_root(&dirs, is_disabled);
    let before_paths = old_paths.clone();
    let before_extracted = extracted.clone();
    let dirs_for_facts = dirs.clone();
    let facts_authority = prepared.clone();
    let before_facts = actix_web::web::block(move || {
        facts_authority.validate(&dirs_for_facts)?;
        update_before_facts(
            &dirs_for_facts,
            &effective_root,
            &before_paths,
            &before_extracted,
        )
    })
    .await??;
    let final_staging = staging_path.clone();
    let final_extracted = extracted.clone();
    let target_stage_owner = stage_owner.clone();
    let final_layer = if is_disabled {
        crate::headless::publication::SourceLayer::Disabled
    } else {
        crate::headless::publication::SourceLayer::ModOverlay
    };
    let facts_authority = prepared.clone();
    let dirs_for_target_facts = dirs.clone();
    let final_facts = actix_web::web::block(move || {
        let _stage_owner = target_stage_owner;
        facts_authority.validate(&dirs_for_target_facts)?;
        sync_install_stage(&final_staging)?;
        anyhow::ensure!(
            verified_extracted_files(&final_staging, &final_extracted)?
                .iter()
                .all(|ok| *ok),
            "staged mod update bytes differ from extracted-file evidence"
        );
        publication_facts_for_extracted(&final_staging, &final_extracted, final_layer)
    })
    .await??;
    let backup_db = db.clone();
    let backup_dirs = dirs.clone();
    let backup_config = config.clone();
    let backup_authority = prepared.clone();
    actix_web::web::block(move || {
        backup_authority.validate(&backup_dirs)?;
        with_update_db(&backup_db, &backup_dirs, |db| {
            pause_test_bulk_phase(&backup_dirs.root, "auto-backup");
            crate::backup::auto_backup_mod(
                db,
                &backup_dirs,
                &backup_config,
                mod_db_id,
                "auto_update",
            )
        })
    })
    .await??;
    let db_for_publication = db.clone();
    let metadata_extracted = extracted.clone();
    let version_str_for_metadata = version_str.clone();
    let transition = prepared.retained_transition();
    let dirs_for_publication = dirs.clone();
    let (publication, pending_record, linked_intent) = actix_web::web::block(move || {
        with_update_db(&db_for_publication, &dirs_for_publication, |db| {
            pause_test_bulk_phase(&dirs_for_publication.root, "publication-begin");
            let mod_info = db
                .get_mod(mod_db_id)?
                .ok_or_else(|| anyhow::anyhow!("mod not found for async update"))?;
            let old_files = db.get_files_for_mod(mod_db_id)?;
            let before_metadata = metadata_mod(&mod_info, &old_files);
            let mut after_metadata = before_metadata.clone();
            after_metadata.forge_version_id = Some(version_id);
            after_metadata.version = version_str_for_metadata.clone();
            after_metadata.files = metadata_files_for_extracted(&metadata_extracted);
            let old_paths_json = serde_json::to_string(
                &old_files
                    .iter()
                    .map(|f| f.file_path.clone())
                    .collect::<Vec<_>>(),
            )?;
            let current_paths: Vec<String> = old_files
                .iter()
                .map(|file| file.file_path.clone())
                .collect();
            let boot_requirement =
                update_boot_requirement(db, &current_paths, &metadata_extracted)?;
            let publication = begin_publication_for_files_with_pending(
                &transition,
                db,
                &dirs_for_publication,
                "mod-async-update",
                before_facts,
                final_facts,
                crate::headless::publication::MetadataEvidence::new(
                    crate::headless::publication::MetadataState::Present(before_metadata),
                    crate::headless::publication::MetadataState::Present(after_metadata),
                ),
                Some(crate::headless::publication::PendingUpdateIntent {
                    owner_id: mod_db_id,
                    version_id,
                    version: version_str_for_metadata.clone(),
                    new_file_paths: serde_json::to_string(&metadata_extracted)?,
                    old_file_paths: old_paths_json,
                    item_type: "mod".into(),
                    forge_addon_id: None,
                }),
                boot_requirement,
                None,
            )?;
            let pending = db
                .list_pending_updates()?
                .into_iter()
                .find(|record| record.publication_id.as_deref() == Some(publication.id()))
                .context("atomic publication begin did not register its pending mod marker")?;
            let intent = db
                .publication_intent(publication.id())?
                .context("atomic publication begin did not persist its intent")?;
            Ok::<_, anyhow::Error>((publication, pending, intent))
        })
    })
    .await??;

    // Step 2: Filesystem swap (no DB lock held)
    // Copy new files first, then delete stale-only old files. If copying
    // fails partway, old files that weren't overwritten remain intact.
    let dirs_fs = dirs.clone();
    let ownership = prepared.clone();
    let extracted = actix_web::web::block(move || {
        ownership.validate(&dirs_fs)?;
        let _svm = ownership.svm().map(|s| s.write());
        let effective_root = resolve_mod_root(&dirs_fs, is_disabled);
        swap(&staging_path, &effective_root, &extracted)?;
        remove_stale_files(&effective_root, old_paths, &extracted)?;
        Ok::<_, anyhow::Error>(extracted)
    })
    .await??;

    let proof_db = db.clone();
    let proof_dirs = dirs.clone();
    let proof_authority = prepared.clone();
    let proof_intent = linked_intent.clone();
    let proof_marker = pending_record.clone();
    let proof_files = extracted.clone();
    actix_web::web::block(move || {
        proof_authority.validate(&proof_dirs)?;
        crate::headless::publication::verify_pending_source_state(
            &proof_dirs,
            &proof_intent,
            true,
        )?;
        with_update_db(&proof_db, &proof_dirs, |db| {
            let owner = match serde_json::from_str::<crate::headless::publication::MetadataState>(
                &proof_intent.metadata_before,
            )? {
                crate::headless::publication::MetadataState::Present(owner) => owner,
                _ => anyhow::bail!("async mod update has no exact predecessor owner"),
            };
            crate::headless::publication::verify_pending_update_authority(
                &proof_dirs,
                db,
                &proof_marker,
                &serde_json::to_string(&owner)?,
                &proof_files,
            )?;
            Ok::<_, anyhow::Error>(())
        })
    })
    .await??;

    let db_step3 = db.clone();
    let completion_db = db_step3.clone();
    let completion_authority = prepared.clone();
    let completion_dirs = dirs.clone();
    let completion_record = pending_record.clone();
    let completion_intent = linked_intent.clone();
    actix_web::web::block(move || {
        completion_authority.validate(&completion_dirs)?;
        let db = completion_db.lock();
        let tx = db.begin_transaction()?;
        validate_async_update_completion(&db, &completion_record, &completion_intent)?;
        db.delete_files_for_mod(mod_db_id)?;
        record_extracted_files(&db, mod_db_id, &extracted)?;
        anyhow::ensure!(
            db.update_mod(mod_db_id, version_id, &version_str)? == 1,
            "mod owner disappeared during async update completion"
        );
        anyhow::ensure!(
            db.delete_pending_update_if_matches(&completion_record)? == 1,
            "pending mod marker changed during completion"
        );
        tx.commit()?;
        Ok::<_, anyhow::Error>(())
    })
    .await??;

    let transition = prepared.retained_transition();
    let db_for_seal = db_step3.clone();
    let dirs_for_seal = dirs.clone();
    actix_web::web::block(move || {
        with_update_db(&db_for_seal, &dirs_for_seal, |db| {
            publication.seal(db, &transition)
        })
    })
    .await??;
    Ok(())
}

/// Apply an addon update using brief DB locks suitable for the web context.
///
/// This is the async counterpart of [`update_addon_from_archive`]: it performs the
/// same 3-step update (read old paths, filesystem swap, DB write) but splits
/// each step into a separate [`actix_web::web::block`] call so the DB mutex is
/// never held across slow filesystem I/O.
///
/// A `pending_updates` marker row is written to the database *before* any
/// destructive filesystem work begins. If the process crashes between the
/// filesystem swap and the final DB commit, [`recover_pending_updates`] will
/// detect and resolve the inconsistency on the next startup.
///
/// `extracted` must be the files already extracted to `staging_path`.
#[allow(dead_code)] // Used in Task 7
#[allow(clippy::too_many_arguments)]
pub async fn apply_addon_update(
    prepared: crate::server_transition::PreparedUpdate,
    db: Arc<parking_lot::Mutex<Database>>,
    dirs: QumaDirs,
    config: crate::config::Config,
    staging_path: PathBuf,
    extracted: Vec<ExtractedFile>,
    addon_db_id: i64,
    version_id: i64,
    version_str: String,
    mod_version_constraint: Option<String>,
    forge_addon_id: i64,
) -> Result<()> {
    apply_addon_update_with_swap(
        prepared,
        db,
        dirs,
        config,
        staging_path,
        extracted,
        addon_db_id,
        version_id,
        version_str,
        mod_version_constraint,
        forge_addon_id,
        move_staged_files,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn apply_addon_update_with_swap(
    prepared: crate::server_transition::PreparedUpdate,
    db: Arc<parking_lot::Mutex<Database>>,
    dirs: QumaDirs,
    config: crate::config::Config,
    staging_path: PathBuf,
    extracted: Vec<ExtractedFile>,
    addon_db_id: i64,
    version_id: i64,
    version_str: String,
    mod_version_constraint: Option<String>,
    forge_addon_id: i64,
    swap: impl FnOnce(&Path, &Path, &[ExtractedFile]) -> Result<()> + Send + 'static,
) -> Result<()> {
    apply_addon_update_with_stage_owner(
        prepared,
        db,
        dirs,
        config,
        staging_path,
        None,
        extracted,
        addon_db_id,
        version_id,
        version_str,
        mod_version_constraint,
        forge_addon_id,
        swap,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn apply_addon_update_with_stage_owner(
    prepared: crate::server_transition::PreparedUpdate,
    db: Arc<parking_lot::Mutex<Database>>,
    dirs: QumaDirs,
    config: crate::config::Config,
    staging_path: PathBuf,
    stage_owner: Option<Arc<OwnedStagingDir>>,
    extracted: Vec<ExtractedFile>,
    addon_db_id: i64,
    version_id: i64,
    version_str: String,
    mod_version_constraint: Option<String>,
    forge_addon_id: i64,
    swap: impl FnOnce(&Path, &Path, &[ExtractedFile]) -> Result<()> + Send + 'static,
) -> Result<()> {
    // Step 1: Capture the current owner and claims for the pending write (brief DB lock)
    let stage_owner_for_swap = stage_owner.clone();
    let swap = move |staging: &Path, destination: &Path, files: &[ExtractedFile]| {
        let _stage_owner = stage_owner_for_swap;
        swap(staging, destination, files)
    };
    let db_step1 = db.clone();
    let dirs_backup = dirs.clone();
    prepared.validate(&dirs)?;
    let ownership = prepared.clone();
    let requested_constraint = mod_version_constraint.clone();
    let (old_paths, _parent_mod_id, is_disabled) = actix_web::web::block(move || {
        ownership.validate(&dirs_backup)?;
        let _svm = ownership.svm().map(|s| s.write());
        let db = db_step1.lock();
        let addon = db
            .get_addon(addon_db_id)?
            .ok_or_else(|| anyhow::anyhow!("addon not found"))?;
        db.check_direct_subjects(&[
            format!("addon:forge:{}", addon.forge_addon_id),
            format!("addon:local:{}", addon.id),
        ])?;
        anyhow::ensure!(
            addon.forge_addon_id == forge_addon_id,
            "addon identity changed before update"
        );
        let parent = db
            .get_mod(addon.parent_mod_id)?
            .context("addon parent is no longer installed")?;
        if let Some(constraint) = requested_constraint.as_deref() {
            anyhow::ensure!(
                crate::cli::common::version_satisfies_constraint(&parent.version, constraint),
                "addon target constraint no longer matches parent version"
            );
        }
        let is_disabled = addon.disabled;
        let files = db.get_files_for_addon(addon_db_id)?;
        let old_paths: Vec<String> = files.into_iter().map(|f| f.file_path).collect();
        Ok::<_, anyhow::Error>((old_paths, addon.parent_mod_id, is_disabled))
    })
    .await??;
    let effective_root = resolve_mod_root(&dirs, is_disabled);
    let before_paths = old_paths.clone();
    let before_extracted = extracted.clone();
    let dirs_for_facts = dirs.clone();
    let facts_authority = prepared.clone();
    let before_facts = actix_web::web::block(move || {
        facts_authority.validate(&dirs_for_facts)?;
        update_before_facts(
            &dirs_for_facts,
            &effective_root,
            &before_paths,
            &before_extracted,
        )
    })
    .await??;
    let final_staging = staging_path.clone();
    let final_extracted = extracted.clone();
    let target_stage_owner = stage_owner.clone();
    let final_layer = if is_disabled {
        crate::headless::publication::SourceLayer::Disabled
    } else {
        crate::headless::publication::SourceLayer::ModOverlay
    };
    let facts_authority = prepared.clone();
    let dirs_for_target_facts = dirs.clone();
    let final_facts = actix_web::web::block(move || {
        let _stage_owner = target_stage_owner;
        facts_authority.validate(&dirs_for_target_facts)?;
        sync_install_stage(&final_staging)?;
        anyhow::ensure!(
            verified_extracted_files(&final_staging, &final_extracted)?
                .iter()
                .all(|ok| *ok),
            "staged addon update bytes differ from extracted-file evidence"
        );
        publication_facts_for_extracted(&final_staging, &final_extracted, final_layer)
    })
    .await??;
    let backup_db = db.clone();
    let backup_dirs = dirs.clone();
    let backup_config = config.clone();
    let backup_authority = prepared.clone();
    let parent_id = _parent_mod_id;
    actix_web::web::block(move || {
        backup_authority.validate(&backup_dirs)?;
        with_update_db(&backup_db, &backup_dirs, |db| {
            pause_test_bulk_phase(&backup_dirs.root, "auto-backup");
            crate::backup::auto_backup_mod(
                db,
                &backup_dirs,
                &backup_config,
                parent_id,
                "auto_update_addon",
            )
        })
    })
    .await??;
    let db_for_publication = db.clone();
    let metadata_extracted = extracted.clone();
    let version_str_for_metadata = version_str.clone();
    let constraint_for_metadata = mod_version_constraint.clone();
    let transition = prepared.retained_transition();
    let dirs_for_publication = dirs.clone();
    let (publication, pending_record, linked_intent) = actix_web::web::block(move || {
        with_update_db(&db_for_publication, &dirs_for_publication, |db| {
            pause_test_bulk_phase(&dirs_for_publication.root, "publication-begin");
            let addon = db
                .get_addon(addon_db_id)?
                .ok_or_else(|| anyhow::anyhow!("addon not found for async update"))?;
            let old_files = db.get_files_for_addon(addon_db_id)?;
            let before_metadata = metadata_addon(&addon, &old_files);
            let mut after_metadata = before_metadata.clone();
            after_metadata.forge_version_id = Some(version_id);
            after_metadata.version = version_str_for_metadata.clone();
            after_metadata.mod_version_constraint = constraint_for_metadata.clone();
            after_metadata.files = metadata_files_for_extracted(&metadata_extracted);
            let old_paths_json = serde_json::to_string(
                &old_files
                    .iter()
                    .map(|f| f.file_path.clone())
                    .collect::<Vec<_>>(),
            )?;
            let current_paths: Vec<String> = old_files
                .iter()
                .map(|file| file.file_path.clone())
                .collect();
            let boot_requirement =
                update_boot_requirement(db, &current_paths, &metadata_extracted)?;
            let publication = begin_publication_for_files_with_pending(
                &transition,
                db,
                &dirs_for_publication,
                "addon-async-update",
                before_facts,
                final_facts,
                crate::headless::publication::MetadataEvidence::new(
                    crate::headless::publication::MetadataState::Present(before_metadata),
                    crate::headless::publication::MetadataState::Present(after_metadata),
                ),
                Some(crate::headless::publication::PendingUpdateIntent {
                    owner_id: addon_db_id,
                    version_id,
                    version: version_str_for_metadata.clone(),
                    new_file_paths: serde_json::to_string(&metadata_extracted)?,
                    old_file_paths: old_paths_json,
                    item_type: "addon".into(),
                    forge_addon_id: Some(forge_addon_id),
                }),
                boot_requirement,
                None,
            )?;
            let pending = db
                .list_pending_updates()?
                .into_iter()
                .find(|record| record.publication_id.as_deref() == Some(publication.id()))
                .context("atomic publication begin did not register its pending addon marker")?;
            let intent = db
                .publication_intent(publication.id())?
                .context("atomic publication begin did not persist its intent")?;
            Ok::<_, anyhow::Error>((publication, pending, intent))
        })
    })
    .await??;

    // Step 2: Filesystem swap (no DB lock held)
    // Copy new files first, then delete stale-only old files. If copying
    // fails partway, old files that weren't overwritten remain intact.
    let dirs_fs = dirs.clone();
    let ownership = prepared.clone();
    let extracted = actix_web::web::block(move || {
        ownership.validate(&dirs_fs)?;
        let _svm = ownership.svm().map(|s| s.write());
        let effective_root = resolve_mod_root(&dirs_fs, is_disabled);
        swap(&staging_path, &effective_root, &extracted)?;
        remove_stale_files(&effective_root, old_paths, &extracted)?;
        Ok::<_, anyhow::Error>(extracted)
    })
    .await??;

    let proof_db = db.clone();
    let proof_dirs = dirs.clone();
    let proof_authority = prepared.clone();
    let proof_intent = linked_intent.clone();
    let proof_marker = pending_record.clone();
    let proof_files = extracted.clone();
    actix_web::web::block(move || {
        proof_authority.validate(&proof_dirs)?;
        crate::headless::publication::verify_pending_source_state(
            &proof_dirs,
            &proof_intent,
            true,
        )?;
        with_update_db(&proof_db, &proof_dirs, |db| {
            let owner = match serde_json::from_str::<crate::headless::publication::MetadataState>(
                &proof_intent.metadata_before,
            )? {
                crate::headless::publication::MetadataState::Present(owner) => owner,
                _ => anyhow::bail!("async addon update has no exact predecessor owner"),
            };
            crate::headless::publication::verify_pending_update_authority(
                &proof_dirs,
                db,
                &proof_marker,
                &serde_json::to_string(&owner)?,
                &proof_files,
            )?;
            Ok::<_, anyhow::Error>(())
        })
    })
    .await??;

    let db_step3 = db.clone();
    let completion_db = db_step3.clone();
    let completion_authority = prepared.clone();
    let completion_dirs = dirs.clone();
    let completion_record = pending_record.clone();
    let completion_intent = linked_intent.clone();
    actix_web::web::block(move || {
        completion_authority.validate(&completion_dirs)?;
        let db = completion_db.lock();
        let tx = db.begin_transaction()?;
        validate_async_update_completion(&db, &completion_record, &completion_intent)?;
        let owner = db
            .get_addon(addon_db_id)?
            .context("addon owner disappeared during completion")?;
        let parent = db
            .get_mod(owner.parent_mod_id)?
            .context("addon parent disappeared during completion")?;
        if let Some(constraint) = mod_version_constraint.as_deref() {
            anyhow::ensure!(
                crate::cli::common::version_satisfies_constraint(&parent.version, constraint),
                "addon target constraint no longer matches parent version"
            );
        }
        db.delete_files_for_addon(addon_db_id)?;
        record_extracted_addon_files(&db, addon_db_id, &extracted)?;
        anyhow::ensure!(
            db.update_addon(
                addon_db_id,
                version_id,
                &version_str,
                mod_version_constraint.as_deref()
            )? == 1,
            "addon owner disappeared during async update completion"
        );
        anyhow::ensure!(
            db.delete_pending_update_if_matches(&completion_record)? == 1,
            "pending addon marker changed during completion"
        );
        tx.commit()?;
        Ok::<_, anyhow::Error>(())
    })
    .await??;

    let transition = prepared.retained_transition();
    let db_for_seal = db_step3.clone();
    let dirs_for_seal = dirs.clone();
    actix_web::web::block(move || {
        with_update_db(&db_for_seal, &dirs_for_seal, |db| {
            publication.seal(db, &transition)
        })
    })
    .await??;
    Ok(())
}

/// Recover pending updates through one snapshot → unlocked verification →
/// conditional completion path. The standalone entry point preserves its
/// pending-only behavior; startup retains the prepared capability throughout.
#[allow(dead_code)]
pub fn recover_pending_updates(
    prepared: &crate::server_transition::PreparedUpdate,
    db: &Database,
    dirs: &QumaDirs,
) -> Result<()> {
    prepared.validate(dirs)?;
    let pending = db.list_pending_updates()?;
    for record in pending {
        recover_pending_record(
            prepared,
            dirs,
            record.clone(),
            || recovery_snapshot(db, dirs, &record),
            |evidence, outcome| complete_pending_recovery(db, dirs, evidence, outcome),
        )?;
    }
    Ok(())
}

pub(crate) fn recover_pending_updates_shared(
    prepared: &crate::server_transition::PreparedUpdate,
    db: Arc<parking_lot::Mutex<Database>>,
    dirs: &QumaDirs,
) -> Result<()> {
    prepared.validate(dirs)?;
    let pending = db.lock().list_pending_updates()?;
    for record in pending {
        let snapshot_db = db.clone();
        let completion_db = db.clone();
        let snapshot_dirs = dirs.clone();
        let completion_dirs = dirs.clone();
        recover_pending_record(
            prepared,
            dirs,
            record.clone(),
            || {
                with_update_db(&snapshot_db, &snapshot_dirs, |worker| {
                    recovery_snapshot(worker, &snapshot_dirs, &record)
                })
            },
            move |evidence, outcome| {
                with_update_db(&completion_db, &completion_dirs, |worker| {
                    complete_pending_recovery(worker, &completion_dirs, evidence, outcome)
                })
            },
        )?;
    }
    Ok(())
}

fn recover_pending_record(
    prepared: &crate::server_transition::PreparedUpdate,
    dirs: &QumaDirs,
    record: crate::db::mods::PendingUpdate,
    snapshot: impl FnOnce() -> Result<PendingRecoveryEvidence>,
    complete: impl FnOnce(&PendingRecoveryEvidence, PendingRecoveryOutcome) -> Result<()>,
) -> Result<()> {
    prepared.validate(dirs)?;
    let evidence = snapshot()?;
    anyhow::ensure!(
        same_pending_record(&evidence.record, &record),
        "pending record changed before recovery snapshot"
    );
    let outcome = classify_pending_recovery(&evidence, dirs)?;
    prepared.validate(dirs)?;
    complete(&evidence, outcome)
}

#[derive(Clone)]
struct PendingRecoveryEvidence {
    record: crate::db::mods::PendingUpdate,
    root: PathBuf,
    owner_disabled: bool,
    owner_version: String,
    owner_forge_version_id: Option<i64>,
    owner_metadata: String,
    db_files: Vec<crate::db::mods::InstalledFile>,
    new_files: Vec<ExtractedFile>,
    linked_target: Option<crate::headless::publication::MetadataOwner>,
    linked_intent: Option<crate::db::headless_publication::PublicationIntentRecord>,
    standalone_target_constraint: Option<Option<String>>,
    old_paths: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PendingRecoveryOutcome {
    ExactNew,
    ExactOld,
}

fn recovery_snapshot(
    db: &Database,
    dirs: &QumaDirs,
    record: &crate::db::mods::PendingUpdate,
) -> Result<PendingRecoveryEvidence> {
    let (root, disabled, version, forge_version, owner_metadata, files) =
        match record.item_type.as_str() {
            "mod" => {
                let owner = db
                    .get_mod(record.mod_db_id)?
                    .context("pending mod owner disappeared")?;
                let files = db.get_files_for_mod(record.mod_db_id)?;
                let metadata = serde_json::to_string(&metadata_mod(&owner, &files))?;
                (
                    resolve_mod_root(dirs, owner.disabled),
                    owner.disabled,
                    owner.version,
                    owner.forge_version_id,
                    metadata,
                    files,
                )
            }
            "addon" => {
                let owner = db
                    .get_addon(record.mod_db_id)?
                    .context("pending addon owner disappeared")?;
                anyhow::ensure!(
                    record.forge_addon_id == Some(owner.forge_addon_id),
                    "pending addon marker does not match the current Forge owner"
                );
                let files = db.get_files_for_addon(record.mod_db_id)?;
                let metadata = serde_json::to_string(&metadata_addon(&owner, &files))?;
                (
                    resolve_mod_root(dirs, owner.disabled),
                    owner.disabled,
                    owner.version,
                    Some(owner.forge_version_id),
                    metadata,
                    files,
                )
            }
            kind => bail!(
                "unknown pending update kind {kind:?}; preserving marker {}",
                record.id
            ),
        };
    anyhow::ensure!(
        !(version == record.version_str && forge_version == Some(record.version_id)),
        "pending owner already has target metadata; preserving marker {}",
        record.id
    );
    let new_files: Vec<ExtractedFile> = serde_json::from_str(&record.new_file_paths)
        .context("invalid pending target file evidence")?;
    let old_paths: Vec<String> = serde_json::from_str(&record.old_file_paths)
        .context("invalid pending old file evidence")?;
    anyhow::ensure!(
        !new_files.is_empty(),
        "pending update has no target file evidence"
    );
    validate_recovery_paths(&new_files, &old_paths)?;
    anyhow::ensure!(
        files
            .iter()
            .map(|file| file.file_path.as_str())
            .collect::<std::collections::BTreeSet<_>>()
            == old_paths.iter().map(String::as_str).collect(),
        "pending old paths do not match the current owner file claims"
    );
    let (linked_target, linked_intent, standalone_target_constraint) =
        match record.publication_id.as_deref() {
            Some(_) => {
                anyhow::ensure!(
                    record.target_constraint_known.is_none()
                        && record.target_mod_version_constraint.is_none(),
                    "linked pending marker contains standalone constraint evidence"
                );
                let (target, intent) =
                    crate::headless::publication::verify_pending_update_authority(
                        dirs,
                        db,
                        record,
                        &owner_metadata,
                        &new_files,
                    )?;
                (Some(target), Some(intent), None)
            }
            None => {
                let state = db.headless_publication()?;
                anyhow::ensure!(
                    state.active.is_none(),
                    "unlinked pending update cannot consume active publication evidence"
                );
                let target_constraint = match record.target_constraint_known {
                    Some(1) => Some(record.target_mod_version_constraint.clone()),
                    None => None,
                    Some(_) => anyhow::bail!("invalid standalone addon constraint evidence"),
                };
                (None, None, target_constraint)
            }
        };
    Ok(PendingRecoveryEvidence {
        record: record.clone(),
        root,
        owner_disabled: disabled,
        owner_version: version,
        owner_forge_version_id: forge_version,
        owner_metadata,
        db_files: files,
        new_files,
        linked_target,
        linked_intent,
        standalone_target_constraint,
        old_paths,
    })
}

fn validate_recovery_paths(new_files: &[ExtractedFile], old_paths: &[String]) -> Result<()> {
    let mut names = std::collections::BTreeSet::new();
    for file in new_files {
        crate::spt::scoped::relative_path(&file.path)?;
        anyhow::ensure!(
            names.insert(file.path.as_str()),
            "duplicate target path in pending update"
        );
    }
    names.clear();
    for path in old_paths {
        crate::spt::scoped::relative_path(path)?;
        anyhow::ensure!(
            names.insert(path.as_str()),
            "duplicate old path in pending update"
        );
    }
    Ok(())
}

fn classify_pending_recovery(
    evidence: &PendingRecoveryEvidence,
    dirs: &QumaDirs,
) -> Result<PendingRecoveryOutcome> {
    let new_matches = verified_extracted_files(&evidence.root, &evidence.new_files)?;
    let scope = crate::spt::scoped::ScopedDir::open(&evidence.root)?;
    let new_complete = new_matches.iter().all(|matched| *matched);
    let mut stale_old_present = false;
    for old in &evidence.old_paths {
        if !evidence.new_files.iter().any(|new| new.path == *old)
            && scope
                .entry_type(&crate::spt::scoped::relative_path(old)?)?
                .is_some()
        {
            stale_old_present = true;
            break;
        }
    }
    let outcome = if new_complete && !stale_old_present {
        PendingRecoveryOutcome::ExactNew
    } else {
        let old_exact = verified_old_files(&evidence.root, &evidence.db_files)?;
        let mut target_only_present = false;
        for file in &evidence.new_files {
            if !evidence.old_paths.contains(&file.path)
                && scope
                    .entry_type(&crate::spt::scoped::relative_path(&file.path)?)?
                    .is_some()
            {
                target_only_present = true;
                break;
            }
        }
        anyhow::ensure!(
            old_exact && !target_only_present,
            "pending update evidence is partial, changed, or ambiguous; preserve files and marker"
        );
        PendingRecoveryOutcome::ExactOld
    };
    if let Some(intent) = &evidence.linked_intent {
        crate::headless::publication::verify_pending_source_state(
            dirs,
            intent,
            outcome == PendingRecoveryOutcome::ExactNew,
        )?;
    }
    Ok(outcome)
}

fn verified_extracted_files(root: &Path, files: &[ExtractedFile]) -> Result<Vec<bool>> {
    let scope = crate::spt::scoped::ScopedDir::open(root)?;
    files
        .iter()
        .map(|file| {
            let relative = crate::spt::scoped::relative_path(&file.path)?;
            match scope.read_file_no_alias(&relative) {
                Ok(mut handle) => {
                    use std::io::Read;
                    let metadata = handle.metadata()?;
                    if !metadata.is_file() || metadata.len() != file.size {
                        return Ok(false);
                    }
                    let mut bytes = Vec::new();
                    handle.read_to_end(&mut bytes)?;
                    Ok(crate::spt::mods::compute_hash_public(&bytes) == file.hash)
                }
                Err(error)
                    if error
                        .downcast_ref::<std::io::Error>()
                        .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) =>
                {
                    Ok(false)
                }
                Err(error) => Err(error),
            }
        })
        .collect()
}

fn verified_old_files(root: &Path, files: &[crate::db::mods::InstalledFile]) -> Result<bool> {
    if files.is_empty() {
        return Ok(false);
    }
    let scope = crate::spt::scoped::ScopedDir::open(root)?;
    for file in files {
        let (Some(expected_hash), Some(expected_size)) =
            (file.file_hash.as_deref(), file.file_size)
        else {
            return Ok(false);
        };
        let relative = crate::spt::scoped::relative_path(&file.file_path)?;
        let mut handle = match scope.read_file_no_alias(&relative) {
            Ok(handle) => handle,
            Err(error)
                if error
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) =>
            {
                return Ok(false)
            }
            Err(error) => return Err(error),
        };
        use std::io::Read;
        if !handle.metadata()?.is_file() || handle.metadata()?.len() != expected_size as u64 {
            return Ok(false);
        }
        let mut bytes = Vec::new();
        handle.read_to_end(&mut bytes)?;
        if crate::spt::mods::compute_hash_public(&bytes) != expected_hash {
            return Ok(false);
        }
    }
    Ok(true)
}

fn validate_async_update_completion(
    db: &Database,
    expected_pending: &crate::db::mods::PendingUpdate,
    expected_intent: &crate::db::headless_publication::PublicationIntentRecord,
) -> Result<()> {
    let current_pending = db
        .list_pending_updates()?
        .into_iter()
        .find(|row| row.id == expected_pending.id)
        .context("pending update marker disappeared before completion")?;
    anyhow::ensure!(
        same_pending_record(&current_pending, expected_pending),
        "pending update marker changed during filesystem swap"
    );
    let state = db.headless_publication()?;
    anyhow::ensure!(
        state.active.as_deref() == Some(expected_intent.id.as_str())
            && state.active_kind.as_deref() == Some(expected_intent.target_kind.as_str()),
        "pending publication is no longer the exact active write"
    );
    let current_intent = db
        .publication_intent(&expected_intent.id)?
        .context("pending publication intent disappeared before completion")?;
    anyhow::ensure!(
        crate::headless::publication::same_publication_intent(&current_intent, expected_intent),
        "pending publication intent changed during filesystem swap"
    );
    db.validate_publication_metadata(&expected_intent.metadata_before)?;
    Ok(())
}

fn complete_pending_recovery(
    db: &Database,
    dirs: &QumaDirs,
    evidence: &PendingRecoveryEvidence,
    outcome: PendingRecoveryOutcome,
) -> Result<()> {
    let refreshed = recovery_snapshot(db, dirs, &evidence.record)?;
    anyhow::ensure!(
        same_owner_snapshot(&refreshed, evidence)
            && refreshed.linked_target == evidence.linked_target
            && refreshed.standalone_target_constraint == evidence.standalone_target_constraint
            && refreshed.linked_intent.as_ref().map(|i| &i.receipt_sha256)
                == evidence.linked_intent.as_ref().map(|i| &i.receipt_sha256),
        "pending recovery evidence changed before completion"
    );
    let tx = db.begin_transaction()?;
    let current = db
        .list_pending_updates()?
        .into_iter()
        .find(|item| item.id == evidence.record.id)
        .context("pending update marker disappeared during recovery")?;
    anyhow::ensure!(
        same_pending_record(&current, &evidence.record),
        "pending update marker changed during filesystem verification"
    );
    validate_pending_owner_in_transaction(db, dirs, evidence)?;
    if let Some(expected) = &evidence.linked_intent {
        let state = db.headless_publication()?;
        anyhow::ensure!(
            state.active.as_deref() == Some(expected.id.as_str()),
            "pending publication is no longer active"
        );
        let current_intent = db
            .publication_intent(&expected.id)?
            .context("pending publication intent disappeared")?;
        anyhow::ensure!(
            crate::headless::publication::same_publication_intent(&current_intent, expected),
            "pending publication intent changed during filesystem verification"
        );
    }
    match outcome {
        PendingRecoveryOutcome::ExactNew => {
            if current.item_type == "addon" {
                let target_constraint = if evidence.linked_intent.is_some() {
                    evidence
                        .linked_target
                        .as_ref()
                        .map(|target| target.mod_version_constraint.as_deref())
                        .context("linked addon marker lost verified publication authority")?
                } else {
                    evidence
                        .standalone_target_constraint
                        .as_ref()
                        .map(Option::as_deref)
                        .context("legacy addon marker has no target constraint evidence; preserving marker")?
                };
                db.delete_files_for_addon(current.mod_db_id)?;
                record_extracted_addon_files(db, current.mod_db_id, &evidence.new_files)?;
                db.update_addon(
                    current.mod_db_id,
                    current.version_id,
                    &current.version_str,
                    target_constraint,
                )?;
            } else {
                db.delete_files_for_mod(current.mod_db_id)?;
                record_extracted_files(db, current.mod_db_id, &evidence.new_files)?;
                db.update_mod(current.mod_db_id, current.version_id, &current.version_str)?;
            }
        }
        PendingRecoveryOutcome::ExactOld => {}
    }
    anyhow::ensure!(
        db.delete_pending_update_if_matches(&current)? == 1,
        "pending marker completion lost its exact row"
    );
    tx.commit()?;
    Ok(())
}

fn validate_pending_owner_in_transaction(
    db: &Database,
    dirs: &QumaDirs,
    evidence: &PendingRecoveryEvidence,
) -> Result<()> {
    match evidence.record.item_type.as_str() {
        "mod" => {
            let owner = db
                .get_mod(evidence.record.mod_db_id)?
                .context("pending mod owner disappeared")?;
            let files = db.get_files_for_mod(evidence.record.mod_db_id)?;
            anyhow::ensure!(
                serde_json::to_string(&metadata_mod(&owner, &files))? == evidence.owner_metadata
                    && owner.disabled == evidence.owner_disabled
                    && owner.version == evidence.owner_version
                    && owner.forge_version_id == evidence.owner_forge_version_id
                    && file_claims(&files) == file_claims(&evidence.db_files),
                "pending mod owner or file claims changed during recovery"
            );
            anyhow::ensure!(
                resolve_mod_root(dirs, owner.disabled) == evidence.root,
                "pending mod root changed"
            );
        }
        "addon" => {
            let owner = db
                .get_addon(evidence.record.mod_db_id)?
                .context("pending addon owner disappeared")?;
            let files = db.get_files_for_addon(evidence.record.mod_db_id)?;
            anyhow::ensure!(
                serde_json::to_string(&metadata_addon(&owner, &files))? == evidence.owner_metadata
                    && owner.disabled == evidence.owner_disabled
                    && owner.version == evidence.owner_version
                    && Some(owner.forge_version_id) == evidence.owner_forge_version_id
                    && file_claims(&files) == file_claims(&evidence.db_files),
                "pending addon owner or file claims changed during recovery"
            );
            anyhow::ensure!(
                resolve_mod_root(dirs, owner.disabled) == evidence.root,
                "pending addon root changed"
            );
        }
        kind => bail!("unknown pending update kind {kind:?}"),
    }
    Ok(())
}

fn same_pending_record(
    left: &crate::db::mods::PendingUpdate,
    right: &crate::db::mods::PendingUpdate,
) -> bool {
    left.id == right.id
        && left.mod_db_id == right.mod_db_id
        && left.version_id == right.version_id
        && left.version_str == right.version_str
        && left.new_file_paths == right.new_file_paths
        && left.old_file_paths == right.old_file_paths
        && left.started_at == right.started_at
        && left.item_type == right.item_type
        && left.forge_addon_id == right.forge_addon_id
        && left.publication_id == right.publication_id
        && left.target_constraint_known == right.target_constraint_known
        && left.target_mod_version_constraint == right.target_mod_version_constraint
}

fn same_owner_snapshot(left: &PendingRecoveryEvidence, right: &PendingRecoveryEvidence) -> bool {
    left.record.mod_db_id == right.record.mod_db_id
        && left.record.item_type == right.record.item_type
        && left.owner_disabled == right.owner_disabled
        && left.owner_version == right.owner_version
        && left.owner_forge_version_id == right.owner_forge_version_id
        && left.owner_metadata == right.owner_metadata
        && file_claims(&left.db_files) == file_claims(&right.db_files)
}

type FileClaim = (
    String,
    Option<String>,
    Option<i64>,
    Option<i64>,
    Option<i64>,
);

fn file_claims(files: &[crate::db::mods::InstalledFile]) -> Vec<FileClaim> {
    let mut claims: Vec<_> = files
        .iter()
        .map(|f| {
            (
                f.file_path.clone(),
                f.file_hash.clone(),
                f.file_size,
                f.mod_id,
                f.addon_id,
            )
        })
        .collect();
    claims.sort();
    claims
}

/// Count how many files from `new_files` exist on disk under `spt_dir` with
/// correct XXH3-128 hashes. Used by recovery to determine update completion state.
fn count_verified_files(root: &Path, new_files: &[ExtractedFile]) -> usize {
    let mut verified = 0usize;
    for file in new_files {
        let path = root.join(&file.path);
        if path.exists() {
            match crate::spt::mods::compute_file_hash(&path) {
                Ok(hash) => {
                    if hash == file.hash {
                        verified += 1;
                    }
                }
                Err(e) => {
                    tracing::warn!(
                        path = %file.path,
                        error = %e,
                        "recovery: file exists but could not be read"
                    );
                }
            }
        }
    }
    verified
}

/// Result of assessing disk state during recovery of an interrupted update.
enum RecoveryOutcome {
    /// All new files present with correct hashes -- complete the DB update forward.
    AllNewPresent,
    /// Some (but not all) new files present -- partial copy needs rollback.
    PartialCopy { present: usize, total: usize },
    /// No new files, old files still present -- swap never happened.
    OldFilesIntact,
    /// Neither old nor new files found -- ambiguous state.
    Ambiguous,
}

/// Assess what state disk is in for a pending update recovery.
fn assess_recovery_state(
    root: &Path,
    new_files: &[ExtractedFile],
    old_paths: &[String],
) -> RecoveryOutcome {
    let new_files_ok = count_verified_files(root, new_files);
    let old_files_exist = old_paths.iter().filter(|p| root.join(p).exists()).count();

    if new_files_ok == new_files.len() {
        RecoveryOutcome::AllNewPresent
    } else if new_files_ok > 0 && new_files_ok < new_files.len() {
        RecoveryOutcome::PartialCopy {
            present: new_files_ok,
            total: new_files.len(),
        }
    } else if old_files_exist > 0 {
        RecoveryOutcome::OldFilesIntact
    } else {
        RecoveryOutcome::Ambiguous
    }
}

#[allow(dead_code)]
fn recover_single_update(
    db: &Database,
    dirs: &QumaDirs,
    record: &crate::db::mods::PendingUpdate,
) -> Result<()> {
    // Route to addon or mod recovery based on item_type
    if record.item_type == "addon" {
        return recover_single_addon_update(db, dirs, record);
    }

    // Check if the mod row still exists
    let mod_info = db.get_mod(record.mod_db_id)?;
    if mod_info.is_none() {
        bail!(
            "pending update owner disappeared; preserving marker {}",
            record.id
        );
    }

    // Determine effective root: stash if disabled, canonical otherwise
    let effective_root = resolve_mod_root(dirs, mod_info.as_ref().is_some_and(|m| m.disabled));

    let new_files: Vec<ExtractedFile> = serde_json::from_str(&record.new_file_paths)
        .context("failed to parse new_file_paths JSON from pending_updates")?;
    let old_paths: Vec<String> = serde_json::from_str(&record.old_file_paths)
        .context("failed to parse old_file_paths JSON from pending_updates")?;

    match assess_recovery_state(&effective_root, &new_files, &old_paths) {
        RecoveryOutcome::AllNewPresent => {
            let tx = db.begin_transaction()?;
            db.delete_files_for_mod(record.mod_db_id)?;
            record_extracted_files(db, record.mod_db_id, &new_files)?;
            db.update_mod(record.mod_db_id, record.version_id, &record.version_str)?;
            db.delete_pending_update(record.id)?;
            tx.commit()?;
            tracing::info!(
                mod_db_id = record.mod_db_id,
                pending_id = record.id,
                version = %record.version_str,
                "recovered interrupted update: completed DB update"
            );
        }
        RecoveryOutcome::PartialCopy { present, total } => {
            bail!(
                "pending update {} has partial filesystem evidence ({present}/{total}); preserving marker and files",
                record.id
            );
        }
        RecoveryOutcome::OldFilesIntact => {
            db.delete_pending_update(record.id)?;
            tracing::info!(
                mod_db_id = record.mod_db_id,
                pending_id = record.id,
                "recovered interrupted update: filesystem unchanged, cleared stale marker"
            );
        }
        RecoveryOutcome::Ambiguous => {
            bail!(
                "pending update {} has unresolved filesystem evidence; preserving marker and files",
                record.id
            );
        }
    }

    Ok(())
}

#[allow(dead_code)]
fn recover_single_addon_update(
    db: &Database,
    dirs: &QumaDirs,
    record: &crate::db::mods::PendingUpdate,
) -> Result<()> {
    let addon_info = db.get_addon(record.mod_db_id)?;
    if addon_info.is_none() {
        bail!(
            "pending addon update owner disappeared; preserving marker {}",
            record.id
        );
    }

    // Determine effective root: stash if disabled, canonical otherwise
    let effective_root = resolve_mod_root(dirs, addon_info.as_ref().is_some_and(|a| a.disabled));

    let new_files: Vec<ExtractedFile> = serde_json::from_str(&record.new_file_paths)
        .context("failed to parse new_file_paths JSON from pending_updates")?;
    let old_paths: Vec<String> = serde_json::from_str(&record.old_file_paths)
        .context("failed to parse old_file_paths JSON from pending_updates")?;

    match assess_recovery_state(&effective_root, &new_files, &old_paths) {
        RecoveryOutcome::AllNewPresent => {
            let tx = db.begin_transaction()?;
            db.delete_files_for_addon(record.mod_db_id)?;
            record_extracted_addon_files(db, record.mod_db_id, &new_files)?;
            // For addons, we don't have mod_version_constraint in the pending record, so pass None
            db.update_addon(
                record.mod_db_id,
                record.version_id,
                &record.version_str,
                None,
            )?;
            db.delete_pending_update(record.id)?;
            tx.commit()?;
            tracing::info!(
                addon_db_id = record.mod_db_id,
                pending_id = record.id,
                version = %record.version_str,
                "recovered interrupted addon update: completed DB update"
            );
        }
        RecoveryOutcome::PartialCopy { present, total } => {
            bail!(
                "pending addon update {} has partial filesystem evidence ({present}/{total}); preserving marker and files",
                record.id
            );
        }
        RecoveryOutcome::OldFilesIntact => {
            db.delete_pending_update(record.id)?;
            tracing::info!(
                addon_db_id = record.mod_db_id,
                pending_id = record.id,
                "recovered interrupted addon update: filesystem unchanged, cleared stale marker"
            );
        }
        RecoveryOutcome::Ambiguous => {
            bail!(
                "pending addon update {} has unresolved filesystem evidence; preserving marker and files",
                record.id
            );
        }
    }

    Ok(())
}

pub fn remove_mod_by_id(
    prepared: &crate::server_transition::PreparedUpdate,
    db: &Database,
    dirs: &QumaDirs,
    config: &crate::config::Config,
    mod_db_id: i64,
) -> Result<()> {
    prepared.validate(dirs)?;
    crate::queue::removal::reserve(
        db,
        dirs,
        prepared.guard(),
        crate::queue::removal::RemovalRequest::TargetMod(mod_db_id),
        None,
    )?
    .execute(prepared, db, dirs, config)
}

pub(crate) fn remove_mod_reserved(
    prepared: &crate::server_transition::PreparedUpdate,
    db: &Database,
    dirs: &QumaDirs,
    config: &crate::config::Config,
    mod_db_id: i64,
) -> Result<()> {
    prepared.validate(dirs)?;
    tracing::info!(mod_db_id, "removing mod");
    for addon in db.list_addons_for_mod(mod_db_id)? {
        remove_addon_reserved(prepared, db, dirs, config, addon.id)?;
    }
    remove_mod_leaf(prepared, db, dirs, config, mod_db_id)
}

/// Reviewed cascades enumerate every child explicitly; never discover extra targets here.
pub(crate) fn remove_mod_leaf(
    prepared: &crate::server_transition::PreparedUpdate,
    db: &Database,
    dirs: &QumaDirs,
    config: &crate::config::Config,
    mod_db_id: i64,
) -> Result<()> {
    prepared.validate(dirs)?;
    anyhow::ensure!(
        db.list_addons_for_mod(mod_db_id)?.is_empty(),
        "owned add-ons changed; refusing an implicit removal cascade"
    );
    let transition = prepared.transition_guard();
    let mod_info_for_disable = db.get_mod(mod_db_id)?;
    let is_disabled = mod_info_for_disable.as_ref().is_some_and(|m| m.disabled);
    let files = db.get_files_for_mod(mod_db_id)?;
    let file_paths: Vec<String> = files.iter().map(|f| f.file_path.clone()).collect();
    let metadata = mod_info_for_disable
        .as_ref()
        .map(|mod_info| metadata_mod(mod_info, &files));
    tracing::debug!(file_count = file_paths.len(), "deleting mod files");
    let delete_root = resolve_mod_root(dirs, is_disabled);
    let publication = if file_paths.is_empty() {
        None
    } else {
        Some(begin_server_publication_for_files(
            transition,
            db,
            dirs,
            "mod-remove",
            publication_facts_for_paths(dirs, &delete_root, &file_paths)?,
            publication_absent_facts(&file_paths)?,
            crate::headless::publication::MetadataEvidence::new(
                crate::headless::publication::MetadataState::Present(
                    metadata.clone().context("mod metadata missing")?,
                ),
                crate::headless::publication::MetadataState::Absent(
                    metadata.context("mod metadata missing")?,
                ),
            ),
        )?)
    };
    crate::backup::auto_backup_mod(db, dirs, config, mod_db_id, "auto_remove")?;
    crate::spt::mods::delete_mod_files(&delete_root, &file_paths)?;

    let tx = db.begin_transaction()?;
    db.delete_mod(mod_db_id)?;
    tx.commit()?;

    // Group membership cleanup is implicit — deleting the mod row removes its group_id.

    // Request outcomes belong to the reservation completion transaction.
    if let Some(publication) = publication {
        publication.seal(db, transition)?;
    }

    Ok(())
}

/// Remove an addon by its database ID.
///
/// This function backs up the addon files, deletes them from disk, and removes
/// the database record.
pub fn remove_addon_by_id(
    prepared: &crate::server_transition::PreparedUpdate,
    db: &Database,
    dirs: &QumaDirs,
    config: &crate::config::Config,
    addon_db_id: i64,
) -> Result<()> {
    prepared.validate(dirs)?;
    crate::queue::removal::reserve(
        db,
        dirs,
        prepared.guard(),
        crate::queue::removal::RemovalRequest::Addon(addon_db_id),
        None,
    )?
    .execute(prepared, db, dirs, config)
}

pub(crate) fn remove_addon_reserved(
    prepared: &crate::server_transition::PreparedUpdate,
    db: &Database,
    dirs: &QumaDirs,
    config: &crate::config::Config,
    addon_db_id: i64,
) -> Result<()> {
    prepared.validate(dirs)?;
    let transition = prepared.transition_guard();
    let addon = db
        .get_addon(addon_db_id)?
        .ok_or_else(|| anyhow::anyhow!("addon not found"))?;
    tracing::info!(addon_db_id, addon_name = %addon.name, "removing addon");

    let files = db.get_files_for_addon(addon_db_id)?;
    let file_paths: Vec<String> = files.iter().map(|f| f.file_path.clone()).collect();
    let metadata = metadata_addon(&addon, &files);
    tracing::debug!(file_count = file_paths.len(), "deleting addon files");
    let delete_root = resolve_mod_root(dirs, addon.disabled);
    let publication = if file_paths.is_empty() {
        None
    } else {
        Some(begin_server_publication_for_files(
            transition,
            db,
            dirs,
            "addon-remove",
            publication_facts_for_paths(dirs, &delete_root, &file_paths)?,
            publication_absent_facts(&file_paths)?,
            crate::headless::publication::MetadataEvidence::new(
                crate::headless::publication::MetadataState::Present(metadata.clone()),
                crate::headless::publication::MetadataState::Absent(metadata),
            ),
        )?)
    };
    crate::backup::auto_backup_mod(db, dirs, config, addon.parent_mod_id, "auto_remove_addon")?;
    crate::spt::mods::delete_mod_files(&delete_root, &file_paths)?;

    let tx = db.begin_transaction()?;
    db.delete_addon(addon_db_id)?; // CASCADE deletes file records
    tx.commit()?;
    if let Some(publication) = publication {
        publication.seal(db, transition)?;
    }

    Ok(())
}

/// Given a list of file paths belonging to a mod, find the unique top-level
/// directories that contain them (e.g. `SPT/user/mods/ModName` or
/// `BepInEx/plugins/PluginDir`). Returns relative paths.
fn find_top_level_mod_dirs(file_paths: &[String]) -> Vec<String> {
    let mut dirs = std::collections::BTreeSet::new();
    for path in file_paths {
        let parts: Vec<&str> = path.split('/').collect();
        // SPT/user/mods/ModName/... → 4 components
        if crate::spt::layout::server_mod_suffix(path).is_some() && parts.len() >= 4 {
            dirs.insert(format!(
                "{}/{}/{}/{}",
                parts[0], parts[1], parts[2], parts[3]
            ));
        // BepInEx/plugins/PluginDir/... → 3 components (if the file is inside a directory)
        } else if path.starts_with("BepInEx/plugins/") && parts.len() >= 3 {
            // Check if third component is a directory (has children) or a loose file
            if parts.len() > 3 {
                dirs.insert(format!("{}/{}/{}", parts[0], parts[1], parts[2]));
            }
            // Loose files (e.g. BepInEx/plugins/something.dll) are handled separately
        }
    }
    dirs.into_iter().collect()
}

/// Find loose files that are not inside a top-level mod directory.
/// These are individual files like `BepInEx/plugins/something.dll`.
fn find_loose_files<'a>(file_paths: &'a [String], top_dirs: &[String]) -> Vec<&'a str> {
    file_paths
        .iter()
        .filter(|p| !top_dirs.iter().any(|d| p.starts_with(d)))
        .map(|p| p.as_str())
        .collect()
}

/// Resolve the filesystem root for a mod/addon based on disabled state.
/// Enabled: files at `spt_server/<path>`. Disabled: files at the disabled stash.
pub fn resolve_mod_root(dirs: &QumaDirs, disabled: bool) -> PathBuf {
    if disabled {
        dirs.disabled_dir()
    } else {
        dirs.mod_overlay()
    }
}

/// Legacy standalone migration, retaining its disabled-mod prerequisite.
/// Addon-only migration is available only to prepared web/serve startup.
#[cfg(test)]
fn migrate_disabled_to_stash(db: &Database, dirs: &QumaDirs) -> Result<()> {
    migrate_disabled_to_stash_inner(db, dirs, false, None)
}

/// Migrate legacy disabled files, including addon-only installations, while
/// startup owns a prepared stopped runtime. The caller retains SVM/DB ordering.
pub(crate) fn migrate_disabled_to_stash_prepared(
    prepared: &crate::server_transition::PreparedUpdate,
    db: &Database,
    dirs: &QumaDirs,
) -> Result<()> {
    prepared.validate(dirs)?;
    migrate_disabled_to_stash_inner(db, dirs, true, Some(prepared.transition_guard()))
}

fn migrate_disabled_owners_with_publication(
    db: &Database,
    dirs: &QumaDirs,
    transition: &crate::server_transition::TransitionGuard,
) -> Result<()> {
    transition.validate(dirs)?;
    for owner in db.list_mods()?.into_iter().filter(|owner| owner.disabled) {
        let files = db.get_files_for_mod(owner.id)?;
        if files
            .iter()
            .any(|file| file.file_path.contains(".disabled"))
        {
            migrate_disabled_owner_with_publication(
                db,
                dirs,
                transition,
                metadata_mod(&owner, &files),
                files,
            )?;
        }
    }
    for owner in db.list_addons()?.into_iter().filter(|owner| owner.disabled) {
        let files = db.get_files_for_addon(owner.id)?;
        if files
            .iter()
            .any(|file| file.file_path.contains(".disabled"))
        {
            migrate_disabled_owner_with_publication(
                db,
                dirs,
                transition,
                metadata_addon(&owner, &files),
                files,
            )?;
        }
    }
    Ok(())
}

fn migrate_disabled_owner_with_publication(
    db: &Database,
    dirs: &QumaDirs,
    transition: &crate::server_transition::TransitionGuard,
    before_metadata: crate::headless::publication::MetadataOwner,
    files: Vec<InstalledFile>,
) -> Result<()> {
    use crate::headless::publication::{
        MetadataEvidence, MetadataState, SourceLayer, SourceProvenance,
    };

    let source_layer = if dirs.mod_overlay() == dirs.spt_server {
        SourceLayer::ModOverlay
    } else {
        SourceLayer::Installed
    };
    let mut moves = Vec::new();
    let mut before = Vec::new();
    let mut targets = Vec::new();
    let mut after_metadata = before_metadata.clone();
    for file in files
        .iter()
        .filter(|file| file.file_path.contains(".disabled"))
    {
        crate::spt::scoped::relative_path(&file.file_path)?;
        let canonical = file
            .file_path
            .replace(".disabled/", "/")
            .replace(".disabled", "");
        crate::spt::scoped::relative_path(&canonical)?;
        let old = crate::headless::publication::source_fact_from_file_at_layer(
            dirs,
            source_layer.clone(),
            &file.file_path,
        )?;
        let absent = crate::headless::publication::source_fact_absent(&canonical);
        before.push(old.clone());
        before.push(absent);
        let mut target = old.clone();
        target.path = canonical.clone();
        target.provenance = SourceProvenance::Present {
            layer: SourceLayer::Disabled,
            identity: None,
        };
        targets.push(target);
        moves.push((file.id, file.file_path.clone(), canonical));
        for metadata_file in &mut after_metadata.files {
            if metadata_file.path == file.file_path {
                metadata_file.path = moves.last().expect("inserted migration path").2.clone();
            }
        }
    }
    anyhow::ensure!(
        !moves.is_empty(),
        "legacy disabled owner has no migration paths"
    );
    let publication = begin_server_publication_for_files(
        transition,
        db,
        dirs,
        "disabled-stash-migration",
        before,
        targets,
        MetadataEvidence::new(
            MetadataState::Present(before_metadata),
            MetadataState::Present(after_metadata),
        ),
    )?;

    let stash = dirs.disabled_dir();
    for (_, old, canonical) in &moves {
        let source = dirs.spt_server.join(old);
        let target = stash.join(canonical);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::rename(&source, &target).with_context(|| {
            format!(
                "move legacy disabled source {} into stash",
                source.display()
            )
        })?;
        for parent in [source.parent(), target.parent()].into_iter().flatten() {
            crate::spt::scoped::ScopedDir::open(parent)?.sync_all()?;
        }
    }

    let tx = db.begin_transaction()?;
    for (file_id, old, canonical) in &moves {
        anyhow::ensure!(
            db.rename_file_path_if_matches(*file_id, old, canonical)? == 1,
            "legacy disabled file claim changed during migration"
        );
    }
    tx.commit()?;
    publication.seal(db, transition)?;
    Ok(())
}

fn migrate_disabled_to_stash_inner(
    db: &Database,
    dirs: &QumaDirs,
    include_addon_only: bool,
    transition: Option<&crate::server_transition::TransitionGuard>,
) -> Result<()> {
    if let Some(transition) = transition {
        return migrate_disabled_owners_with_publication(db, dirs, transition);
    }
    let all_mods = db.list_mods()?;
    let disabled_mods: Vec<_> = all_mods.into_iter().filter(|m| m.disabled).collect();
    if disabled_mods.is_empty() && !include_addon_only {
        return Ok(());
    }
    let stash = dirs.disabled_dir();

    for m in &disabled_mods {
        let files = db.get_files_for_mod(m.id)?;
        let has_old_paths = files.iter().any(|f| f.file_path.contains(".disabled"));
        if !has_old_paths {
            continue;
        }

        tracing::info!(mod_id = m.id, mod_name = %m.name, "migrating disabled mod from .disabled scheme to stash");

        let tx = db.begin_transaction()?;
        for file in &files {
            if !file.file_path.contains(".disabled") {
                continue;
            }

            // Compute canonical path by stripping .disabled from the path
            let canonical = file
                .file_path
                .replace(".disabled/", "/")
                .replace(".disabled", "");

            // Update DB to canonical path
            db.rename_file_path(file.id, &canonical)?;

            // Move file on disk: old location → stash
            let old_on_disk = dirs.spt_server.join(&file.file_path);
            let new_in_stash = stash.join(&canonical);

            if new_in_stash.exists() {
                // Already migrated on disk
                continue;
            }

            if old_on_disk.exists() {
                if let Some(parent) = new_in_stash.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                std::fs::rename(&old_on_disk, &new_in_stash)
                    .with_context(|| format!("failed to migrate {}", old_on_disk.display()))?;
            } else {
                tracing::warn!(
                    path = %file.file_path,
                    "migration: old-scheme file missing on disk, skipping"
                );
            }
        }
        tx.commit()?;

        // Clean up empty old .disabled directories
        let old_dirs: std::collections::HashSet<String> = files
            .iter()
            .filter_map(|f| {
                let path = &f.file_path;
                path.find(".disabled")
                    .map(|pos| path[..pos + ".disabled".len()].to_string())
            })
            .collect();
        for dir in &old_dirs {
            let dir_path = dirs.spt_server.join(dir);
            if dir_path.is_dir() {
                if let Ok(mut entries) = std::fs::read_dir(&dir_path) {
                    if entries.next().is_none() {
                        let _ = std::fs::remove_dir(&dir_path);
                    }
                }
            }
        }
    }

    // Also migrate disabled addons
    let all_addons = db.list_addons()?;
    let disabled_addons: Vec<_> = all_addons.into_iter().filter(|a| a.disabled).collect();
    for addon in &disabled_addons {
        let files = db.get_files_for_addon(addon.id)?;
        let has_old_paths = files.iter().any(|f| f.file_path.contains(".disabled"));
        if !has_old_paths {
            continue;
        }

        tracing::info!(addon_id = addon.id, addon_name = %addon.name, "migrating disabled addon from .disabled scheme to stash");

        let tx = db.begin_transaction()?;
        for file in &files {
            if !file.file_path.contains(".disabled") {
                continue;
            }

            let canonical = file
                .file_path
                .replace(".disabled/", "/")
                .replace(".disabled", "");

            db.rename_file_path(file.id, &canonical)?;

            let old_on_disk = dirs.spt_server.join(&file.file_path);
            let new_in_stash = stash.join(&canonical);

            if new_in_stash.exists() {
                continue;
            }

            if old_on_disk.exists() {
                if let Some(parent) = new_in_stash.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                std::fs::rename(&old_on_disk, &new_in_stash)
                    .with_context(|| format!("failed to migrate {}", old_on_disk.display()))?;
            } else {
                tracing::warn!(
                    path = %file.file_path,
                    "migration: old-scheme addon file missing on disk, skipping"
                );
            }
        }
        tx.commit()?;

        // Clean up empty old .disabled directories
        let old_dirs: std::collections::HashSet<String> = files
            .iter()
            .filter_map(|f| {
                let path = &f.file_path;
                path.find(".disabled")
                    .map(|pos| path[..pos + ".disabled".len()].to_string())
            })
            .collect();
        for dir in &old_dirs {
            let dir_path = dirs.spt_server.join(dir);
            if dir_path.is_dir() {
                if let Ok(mut entries) = std::fs::read_dir(&dir_path) {
                    if entries.next().is_none() {
                        let _ = std::fs::remove_dir(&dir_path);
                    }
                }
            }
        }
    }

    Ok(())
}

/// Split top-level directories into exclusive (safe to move as a whole) and
/// shared (other mods also have files under them — must move individual files).
/// Excludes the mod's own disabled addon files from the overlap check, but
/// enabled addon files count as overlap (to avoid orphaning them).
fn filter_shared_dirs(
    db: &Database,
    mod_db_id: i64,
    top_dirs: &[String],
) -> (Vec<String>, Vec<String>) {
    // Collect addons belonging to this mod so we can check their disabled state
    let own_addons = db.list_addons_for_mod(mod_db_id).unwrap_or_default();
    let own_addon_ids: std::collections::HashSet<i64> = own_addons.iter().map(|a| a.id).collect();

    let all_files = db.get_all_enabled_mod_files().unwrap_or_default();
    let other_files: Vec<&str> = all_files
        .iter()
        .filter(|f| {
            // Exclude this mod's own files
            if f.mod_id == Some(mod_db_id) && f.addon_id.is_none() {
                return false;
            }
            // Only exclude disabled own addons — enabled ones count as overlap
            if let Some(aid) = f.addon_id {
                if own_addon_ids.contains(&aid) {
                    let addon_disabled = own_addons.iter().any(|a| a.id == aid && a.disabled);
                    if addon_disabled {
                        return false;
                    }
                    // Enabled own addon files count as overlap
                }
            }
            true
        })
        .map(|f| f.file_path.as_str())
        .collect();

    let mut exclusive = Vec::new();
    let mut shared = Vec::new();
    for dir in top_dirs {
        let has_overlap = other_files.iter().any(|p| p.starts_with(dir.as_str()));
        if has_overlap {
            shared.push(dir.clone());
        } else {
            exclusive.push(dir.clone());
        }
    }
    (exclusive, shared)
}

/// Remove empty directories in the stash, walking upward from moved paths.
/// Stops at (never removes) the `quartermaster/disabled/` root.
fn cleanup_empty_stash_dirs(dirs: &QumaDirs, paths: &[String]) {
    let stash_root = dirs.disabled_dir();
    for rel_path in paths {
        let mut dir = stash_root.join(rel_path);
        // Start from the parent of the moved item
        while let Some(parent) = dir.parent().map(|p| p.to_path_buf()) {
            if parent == stash_root || !parent.starts_with(&stash_root) {
                break;
            }
            match std::fs::read_dir(&parent) {
                Ok(mut entries) => {
                    if entries.next().is_none() {
                        let _ = std::fs::remove_dir(&parent);
                    } else {
                        break;
                    }
                }
                Err(_) => break,
            }
            dir = parent;
        }
    }
}

/// Undo a list of completed renames in reverse order (dst -> src).
fn undo_renames(completed: &[(PathBuf, PathBuf)]) {
    for (src, dst) in completed.iter().rev() {
        if let Err(undo_err) = std::fs::rename(dst, src) {
            tracing::error!(
                from = %dst.display(),
                to = %src.display(),
                error = %undo_err,
                "CRITICAL: failed to undo rename during rollback"
            );
        }
    }
}

fn ensure_rename_targets_absent(renames: &[(PathBuf, PathBuf)]) -> Result<()> {
    for (_, target) in renames {
        match std::fs::symlink_metadata(target) {
            Ok(_) => bail!(
                "stash target already exists; refusing to replace {}",
                target.display()
            ),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("inspect stash target {}", target.display()))
            }
        }
    }
    Ok(())
}

/// Perform a batch of filesystem renames, returning the completed renames.
/// On failure, automatically undoes all completed renames before returning the error.
fn rename_batch(renames: &[(PathBuf, PathBuf)]) -> Result<Vec<(PathBuf, PathBuf)>> {
    let mut completed: Vec<(PathBuf, PathBuf)> = Vec::new();
    for (src, dst) in renames {
        if src.exists() {
            if let Err(e) = std::fs::rename(src, dst) {
                undo_renames(&completed);
                return Err(e).with_context(|| format!("failed to rename {}", src.display()));
            }
            completed.push((src.clone(), dst.clone()));
            tracing::debug!(from = %src.display(), to = %dst.display(), "renamed");
        }
    }
    Ok(completed)
}

/// Disable a mod by moving its files to the stash directory at
/// `<spt_dir>/quartermaster/disabled/`, preserving relative paths.
/// DB file paths are not modified — they always store the canonical location.
#[allow(dead_code)]
pub fn disable_mod(
    prepared: &crate::server_transition::PreparedUpdate,
    db: &Database,
    dirs: &QumaDirs,
    config: &crate::config::Config,
    mod_db_id: i64,
) -> Result<()> {
    disable_mod_under_transition(prepared, db, dirs, config, mod_db_id)
}

pub fn disable_mod_under_transition(
    prepared: &crate::server_transition::PreparedUpdate,
    db: &Database,
    dirs: &QumaDirs,
    config: &crate::config::Config,
    mod_db_id: i64,
) -> Result<()> {
    prepared.validate(dirs)?;
    let transition = prepared.transition_guard();
    let mod_info = db
        .get_mod(mod_db_id)?
        .ok_or_else(|| anyhow::anyhow!("mod not found"))?;
    if mod_info.disabled {
        anyhow::bail!("mod is already disabled");
    }

    let files = db.get_files_for_mod(mod_db_id)?;
    let file_paths: Vec<String> = files.iter().map(|f| f.file_path.clone()).collect();
    let top_dirs = find_top_level_mod_dirs(&file_paths);
    let loose = find_loose_files(&file_paths, &top_dirs);

    tracing::info!(mod_db_id, mod_name = %mod_info.name, "disabling mod");

    let (exclusive_dirs, shared_dirs) = filter_shared_dirs(db, mod_db_id, &top_dirs);
    let shared_files: Vec<&str> = files
        .iter()
        .filter(|f| {
            shared_dirs
                .iter()
                .any(|d| f.file_path.starts_with(d.as_str()))
        })
        .map(|f| f.file_path.as_str())
        .collect();
    let stash = dirs.disabled_dir();
    let mut renames: Vec<(PathBuf, PathBuf)> = Vec::new();
    for dir in &exclusive_dirs {
        renames.push((dirs.mod_overlay().join(dir), stash.join(dir)));
    }
    for loose_path in &loose {
        renames.push((dirs.mod_overlay().join(loose_path), stash.join(loose_path)));
    }
    for file_path in &shared_files {
        renames.push((dirs.mod_overlay().join(file_path), stash.join(file_path)));
    }
    ensure_rename_targets_absent(&renames)?;

    let publication = if file_paths.is_empty() {
        None
    } else {
        let before_facts = publication_facts_for_paths(dirs, &dirs.mod_overlay(), &file_paths)?;
        let before_metadata = metadata_mod(&mod_info, &files);
        let mut after_metadata = before_metadata.clone();
        after_metadata.disabled = true;
        Some(begin_server_publication_for_files(
            transition,
            db,
            dirs,
            "mod-disable",
            before_facts.clone(),
            crate::headless::publication::retarget_source_facts(
                &before_facts,
                crate::headless::publication::SourceLayer::Disabled,
            ),
            crate::headless::publication::MetadataEvidence::new(
                crate::headless::publication::MetadataState::Present(before_metadata),
                crate::headless::publication::MetadataState::Present(after_metadata),
            ),
        )?)
    };

    // Backup runs before the move — files are still at canonical paths
    crate::backup::auto_backup_mod(db, dirs, config, mod_db_id, "auto_disable")?;

    // Create parent directories in stash
    for (_, dst) in &renames {
        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent)?;
        }
    }

    let tx = db.begin_transaction()?;
    db.set_mod_disabled(mod_db_id, true)?;

    let completed = rename_batch(&renames)?;

    if let Err(e) = tx.commit() {
        undo_renames(&completed);
        return Err(e.into());
    }

    tracing::info!(mod_db_id, mod_name = %mod_info.name, "mod disabled");
    if let Some(publication) = publication {
        publication.seal(db, transition)?;
    }
    Ok(())
}

/// Enable a previously disabled mod by moving its files from the stash back
/// to their canonical location. DB file paths are already canonical.
///
/// Handles both whole-directory moves (exclusive dirs) and individual file
/// moves (shared dirs that were disabled per-file). Tries whole-dir rename
/// first; if the stash dir doesn't exist (per-file disable), falls back to
/// moving individual files.
#[allow(dead_code)]
pub fn enable_mod(
    prepared: &crate::server_transition::PreparedUpdate,
    db: &Database,
    dirs: &QumaDirs,
    config: &crate::config::Config,
    mod_db_id: i64,
) -> Result<()> {
    enable_mod_under_transition(prepared, db, dirs, config, mod_db_id)
}

pub fn enable_mod_under_transition(
    prepared: &crate::server_transition::PreparedUpdate,
    db: &Database,
    dirs: &QumaDirs,
    config: &crate::config::Config,
    mod_db_id: i64,
) -> Result<()> {
    prepared.validate(dirs)?;
    let transition = prepared.transition_guard();
    let mod_info = db
        .get_mod(mod_db_id)?
        .ok_or_else(|| anyhow::anyhow!("mod not found"))?;
    if !mod_info.disabled {
        anyhow::bail!("mod is not disabled");
    }

    let files = db.get_files_for_mod(mod_db_id)?;
    let file_paths: Vec<String> = files.iter().map(|f| f.file_path.clone()).collect();
    tracing::info!(mod_db_id, mod_name = %mod_info.name, "enabling mod");

    let stash = dirs.disabled_dir();
    let renames: Vec<(PathBuf, PathBuf)> = files
        .iter()
        .map(|file| {
            (
                stash.join(&file.file_path),
                dirs.mod_overlay().join(&file.file_path),
            )
        })
        .collect();
    ensure_rename_targets_absent(&renames)?;

    let publication = if file_paths.is_empty() {
        None
    } else {
        let before_facts = publication_facts_for_paths(dirs, &dirs.disabled_dir(), &file_paths)?;
        let before_metadata = metadata_mod(&mod_info, &files);
        let mut after_metadata = before_metadata.clone();
        after_metadata.disabled = false;
        Some(begin_server_publication_for_files(
            transition,
            db,
            dirs,
            "mod-enable",
            before_facts.clone(),
            crate::headless::publication::retarget_source_facts(
                &before_facts,
                crate::headless::publication::SourceLayer::ModOverlay,
            ),
            crate::headless::publication::MetadataEvidence::new(
                crate::headless::publication::MetadataState::Present(before_metadata),
                crate::headless::publication::MetadataState::Present(after_metadata),
            ),
        )?)
    };
    crate::backup::auto_backup_mod(db, dirs, config, mod_db_id, "auto_enable")?;

    // Create parent directories at canonical locations
    for (_, dst) in &renames {
        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent)?;
        }
    }

    let tx = db.begin_transaction()?;
    db.set_mod_disabled(mod_db_id, false)?;

    let completed = rename_batch(&renames)?;

    if let Err(e) = tx.commit() {
        undo_renames(&completed);
        return Err(e.into());
    }

    cleanup_empty_stash_dirs(dirs, &file_paths);

    tracing::info!(mod_db_id, mod_name = %mod_info.name, "mod enabled");
    if let Some(publication) = publication {
        publication.seal(db, transition)?;
    }
    Ok(())
}

/// Disable an addon by moving its files to the stash directory.
/// DB file paths are not modified.
#[allow(dead_code)]
pub fn disable_addon(
    prepared: &crate::server_transition::PreparedUpdate,
    db: &Database,
    dirs: &QumaDirs,
    config: &crate::config::Config,
    addon_db_id: i64,
) -> Result<()> {
    disable_addon_under_transition(prepared, db, dirs, config, addon_db_id)
}

pub fn disable_addon_under_transition(
    prepared: &crate::server_transition::PreparedUpdate,
    db: &Database,
    dirs: &QumaDirs,
    config: &crate::config::Config,
    addon_db_id: i64,
) -> Result<()> {
    prepared.validate(dirs)?;
    let transition = prepared.transition_guard();
    let addon_info = db
        .get_addon(addon_db_id)?
        .ok_or_else(|| anyhow::anyhow!("addon not found"))?;
    if addon_info.disabled {
        anyhow::bail!("addon is already disabled");
    }

    let files = db.get_files_for_addon(addon_db_id)?;
    let file_paths: Vec<String> = files.iter().map(|f| f.file_path.clone()).collect();

    tracing::info!(addon_db_id, addon_name = %addon_info.name, "disabling addon");

    let stash = dirs.disabled_dir();
    let renames: Vec<(PathBuf, PathBuf)> = files
        .iter()
        .map(|file| {
            (
                dirs.mod_overlay().join(&file.file_path),
                stash.join(&file.file_path),
            )
        })
        .collect();
    ensure_rename_targets_absent(&renames)?;

    let publication = if file_paths.is_empty() {
        None
    } else {
        let before_facts = publication_facts_for_paths(dirs, &dirs.mod_overlay(), &file_paths)?;
        let before_metadata = metadata_addon(&addon_info, &files);
        let mut after_metadata = before_metadata.clone();
        after_metadata.disabled = true;
        Some(begin_server_publication_for_files(
            transition,
            db,
            dirs,
            "addon-disable",
            before_facts.clone(),
            crate::headless::publication::retarget_source_facts(
                &before_facts,
                crate::headless::publication::SourceLayer::Disabled,
            ),
            crate::headless::publication::MetadataEvidence::new(
                crate::headless::publication::MetadataState::Present(before_metadata),
                crate::headless::publication::MetadataState::Present(after_metadata),
            ),
        )?)
    };
    crate::backup::auto_backup_mod(
        db,
        dirs,
        config,
        addon_info.parent_mod_id,
        "auto_disable_addon",
    )?;

    for (_, dst) in &renames {
        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent)?;
        }
    }

    let tx = db.begin_transaction()?;
    db.set_addon_disabled(addon_db_id, true)?;

    let completed = rename_batch(&renames)?;

    if let Err(e) = tx.commit() {
        undo_renames(&completed);
        return Err(e.into());
    }

    tracing::info!(addon_db_id, addon_name = %addon_info.name, "addon disabled");
    if let Some(publication) = publication {
        publication.seal(db, transition)?;
    }
    Ok(())
}

/// Enable a previously disabled addon by moving files from stash back to canonical location.
#[allow(dead_code)]
pub fn enable_addon(
    prepared: &crate::server_transition::PreparedUpdate,
    db: &Database,
    dirs: &QumaDirs,
    config: &crate::config::Config,
    addon_db_id: i64,
) -> Result<()> {
    enable_addon_under_transition(prepared, db, dirs, config, addon_db_id)
}

pub fn enable_addon_under_transition(
    prepared: &crate::server_transition::PreparedUpdate,
    db: &Database,
    dirs: &QumaDirs,
    config: &crate::config::Config,
    addon_db_id: i64,
) -> Result<()> {
    prepared.validate(dirs)?;
    let transition = prepared.transition_guard();
    let addon_info = db
        .get_addon(addon_db_id)?
        .ok_or_else(|| anyhow::anyhow!("addon not found"))?;
    if !addon_info.disabled {
        anyhow::bail!("addon is not disabled");
    }

    let files = db.get_files_for_addon(addon_db_id)?;
    let file_paths: Vec<String> = files.iter().map(|f| f.file_path.clone()).collect();

    let stash = dirs.disabled_dir();
    let mut renames: Vec<(PathBuf, PathBuf)> = Vec::new();
    for file in &files {
        let src = stash.join(&file.file_path);
        let dst = dirs.mod_overlay().join(&file.file_path);
        renames.push((src, dst));
    }

    ensure_rename_targets_absent(&renames)?;
    tracing::info!(addon_db_id, addon_name = %addon_info.name, "enabling addon");

    let publication = if file_paths.is_empty() {
        None
    } else {
        let before_facts = publication_facts_for_paths(dirs, &dirs.disabled_dir(), &file_paths)?;
        let before_metadata = metadata_addon(&addon_info, &files);
        let mut after_metadata = before_metadata.clone();
        after_metadata.disabled = false;
        Some(begin_server_publication_for_files(
            transition,
            db,
            dirs,
            "addon-enable",
            before_facts.clone(),
            crate::headless::publication::retarget_source_facts(
                &before_facts,
                crate::headless::publication::SourceLayer::ModOverlay,
            ),
            crate::headless::publication::MetadataEvidence::new(
                crate::headless::publication::MetadataState::Present(before_metadata),
                crate::headless::publication::MetadataState::Present(after_metadata),
            ),
        )?)
    };
    crate::backup::auto_backup_mod(
        db,
        dirs,
        config,
        addon_info.parent_mod_id,
        "auto_enable_addon",
    )?;

    for (_, dst) in &renames {
        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent)?;
        }
    }

    let tx = db.begin_transaction()?;
    db.set_addon_disabled(addon_db_id, false)?;

    let completed = rename_batch(&renames)?;

    if let Err(e) = tx.commit() {
        undo_renames(&completed);
        return Err(e.into());
    }

    cleanup_empty_stash_dirs(dirs, &file_paths);

    tracing::info!(addon_db_id, addon_name = %addon_info.name, "addon enabled");
    if let Some(publication) = publication {
        publication.seal(db, transition)?;
    }
    Ok(())
}

/// Recursively collect all transitive reverse dependencies of a mod.
/// Returns them in BFS order (direct dependents first, then their dependents, etc.).
pub fn collect_all_reverse_deps(db: &Database, mod_db_id: i64) -> Result<Vec<InstalledMod>> {
    let mut result = Vec::new();
    let mut visited = std::collections::HashSet::new();
    let mut queue = std::collections::VecDeque::new();
    queue.push_back(mod_db_id);
    visited.insert(mod_db_id);

    while let Some(current_id) = queue.pop_front() {
        let rev_deps = db.get_reverse_dependencies(current_id)?;
        for dep in rev_deps {
            if visited.insert(dep.mod_id) {
                if let Some(dependent) = db.get_mod(dep.mod_id)? {
                    queue.push_back(dependent.id);
                    result.push(dependent);
                }
            }
        }
    }

    Ok(result)
}

/// Resolve and install all dependencies for a mod.
///
/// Reuses `download_and_install_with_arc` for each dependency so we get
/// staging-directory safety and proper DB recording. Returns the DB IDs
/// of installed dependencies and the raw `DependencyNode` tree for edge recording.
#[allow(dead_code)] // Retained direct/recovery API; web producers now stage instead.
pub async fn resolve_and_install_deps(
    forge: &crate::forge::client::ForgeClient,
    db: &Arc<parking_lot::Mutex<crate::db::Database>>,
    dirs: &QumaDirs,
    config: &crate::config::Config,
    container_mgr: Option<&crate::container::ContainerManager>,
    forge_mod_id: i64,
    selected_version: &crate::forge::models::ForgeVersion,
) -> Result<(Vec<i64>, Vec<crate::forge::models::DependencyNode>)> {
    resolve_and_install_deps_inner(
        container_mgr,
        forge,
        db,
        dirs,
        config,
        forge_mod_id,
        selected_version,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn resolve_and_install_deps_inner(
    container_mgr: Option<&crate::container::ContainerManager>,
    forge: &crate::forge::client::ForgeClient,
    db: &Arc<parking_lot::Mutex<crate::db::Database>>,
    dirs: &QumaDirs,
    config: &crate::config::Config,
    forge_mod_id: i64,
    selected_version: &crate::forge::models::ForgeVersion,
) -> Result<(Vec<i64>, Vec<crate::forge::models::DependencyNode>)> {
    let dep_nodes = forge
        .get_dependencies(
            &[(&forge_mod_id.to_string(), &selected_version.version)],
            &crate::spt::detect::read_spt_version(&dirs.spt_server)?.spt_version,
        )
        .await?;

    let mut to_install = Vec::new();
    collect_web_deps(&dep_nodes, db, &mut to_install)?;

    if !to_install.is_empty() {
        tracing::info!(
            count = to_install.len(),
            deps = ?to_install.iter().map(|d| &d.name).collect::<Vec<_>>(),
            "installing dependencies"
        );
    }

    let mut installed_db_ids = Vec::new();

    for dep in &to_install {
        // Race condition guard: another concurrent install may have installed
        // this dep between collect_web_deps and now
        {
            let db_guard = db.lock();
            if let Some(existing) = db_guard.get_mod_by_forge_id(dep.mod_id)? {
                tracing::debug!(
                    dep.mod_id,
                    name = dep.name,
                    "dependency already installed (race)"
                );
                installed_db_ids.push(existing.id);
                continue;
            }
        }

        let dep_versions = forge.get_versions(dep.mod_id, None).await?;
        let dep_ver = dep_versions
            .iter()
            .find(|v| v.id == dep.version_id)
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "version {} for dependency {} not found on Forge",
                    dep.version_id,
                    dep.name
                )
            })?;

        let link = dep_ver
            .link
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("no download link for {} v{}", dep.name, dep.version))?;

        let params = crate::cli::install::ModInstallParams {
            forge_mod_id: dep.mod_id,
            forge_version_id: dep.version_id,
            download_url: link,
            name: &dep.name,
            slug: dep.slug.as_deref(),
            version: &dep.version,
            guid: dep.guid.as_deref(),
        };
        let db_id = crate::cli::install::download_and_install_with_arc(
            forge,
            db,
            dirs,
            config,
            container_mgr,
            &params,
        )
        .await?;

        tracing::info!(
            dep.mod_id,
            name = dep.name,
            version = dep.version,
            "dependency installed"
        );
        installed_db_ids.push(db_id);
    }

    Ok((installed_db_ids, dep_nodes))
}

/// Record dependency edges from a full `DependencyNode` tree.
///
/// Walks the tree recursively, recording edges for all deps — including those
/// that were already installed before this batch. Stores `depends_on_forge_id`
/// and `depends_on_name` for every edge, even if the dep mod isn't installed locally.
pub fn record_dep_edges_from_tree_prepared(
    prepared: &crate::server_transition::PreparedUpdate,
    db: &Arc<parking_lot::Mutex<crate::db::Database>>,
    dirs: &QumaDirs,
    main_mod_db_id: i64,
    dep_nodes: &[crate::forge::models::DependencyNode],
) -> Result<()> {
    prepared.validate(dirs)?;
    let db = db.lock();
    let tx = db.begin_transaction()?;
    record_dep_edges_from_tree_inner(&db, main_mod_db_id, dep_nodes)?;
    tx.commit()?;
    Ok(())
}

fn record_dep_edges_from_tree_inner(
    db: &crate::db::Database,
    main_mod_db_id: i64,
    dep_nodes: &[crate::forge::models::DependencyNode],
) -> Result<()> {
    for node in dep_nodes {
        if node.conflict {
            continue;
        }

        let dep_mod = db.get_mod_by_forge_id(node.id)?;
        let depends_on_mod_id = dep_mod.as_ref().map(|m| m.id);

        db.insert_dependency(
            main_mod_db_id,
            depends_on_mod_id,
            Some(node.id),
            Some(&node.name),
            None,
        )?;

        // Recurse into transitive dependencies — record them as deps of
        // the *child* node (not the root), preserving the tree structure
        if let Some(child_mod) = &dep_mod {
            record_dep_edges_from_tree_inner(db, child_mod.id, &node.dependencies)?;
        }
    }
    Ok(())
}

#[derive(Clone)]
pub(crate) struct PendingDep {
    pub(crate) mod_id: i64,
    pub(crate) version_id: i64,
    pub(crate) name: String,
    pub(crate) version: String,
    pub(crate) slug: Option<String>,
    pub(crate) guid: Option<String>,
}

// TODO(debt): no cycle guard — if the Forge API ever returns circular deps, this
// stack-overflows. Same issue in cli::install::collect_deps_to_install. Add a
// visited set or depth limit to both.
fn collect_web_deps(
    nodes: &[crate::forge::models::DependencyNode],
    db: &Arc<parking_lot::Mutex<crate::db::Database>>,
    out: &mut Vec<PendingDep>,
) -> Result<()> {
    for node in nodes {
        if node.conflict {
            tracing::warn!(mod_name = node.name, "skipping conflicting dependency");
            continue;
        }

        {
            let db = db.lock();
            if db.get_mod_by_forge_id(node.id)?.is_some() {
                continue;
            }
        }

        if out.iter().any(|d| d.mod_id == node.id) {
            continue;
        }

        // Recurse into children first so transitive deps install before their parents
        collect_web_deps(&node.dependencies, db, out)?;

        let (version_id, version) = match &node.latest_compatible_version {
            Some(v) => (v.id, v.version.clone()),
            None => {
                tracing::warn!(
                    dep = node.name,
                    "dependency has no compatible version, skipping"
                );
                continue;
            }
        };

        out.push(PendingDep {
            mod_id: node.id,
            version_id,
            name: node.name.clone(),
            version,
            slug: node.slug.clone(),
            guid: node.guid.clone(),
        });
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::db::Database;
    use crate::spt::mods::tests::create_test_zip;
    use tempfile::TempDir;

    fn setup_spt_dir() -> TempDir {
        let tmp = TempDir::new().unwrap();
        std::fs::create_dir_all(tmp.path().join("SPT/user/mods")).unwrap();
        std::fs::create_dir_all(tmp.path().join("BepInEx/plugins")).unwrap();
        tmp
    }

    #[test]
    fn staging_tempdir_authenticates_new_private_stage_under_umask_022() {
        const CHILD_MARKER: &str = "QUMA_STAGING_UMASK_022_CHILD";
        const CHILD_SENTINEL: &str = "staging-umask-022-child-ran";

        if std::env::var_os(CHILD_MARKER).is_some() {
            use std::os::unix::fs::PermissionsExt;

            let root = TempDir::new().unwrap();
            let dirs = QumaDirs::from_root(root.path().to_path_buf());
            let staging = staging_tempdir(&dirs).unwrap();
            let mode = std::fs::metadata(staging.path())
                .unwrap()
                .permissions()
                .mode()
                & 0o777;

            crate::headless::publication::InstallStage::capture(&dirs, staging.path())
                .unwrap_or_else(|error| {
                    panic!(
                        "new staging directory with mode {mode:o} was rejected by authentication: {error:#}"
                    )
                });
            assert_eq!(mode, 0o700, "new staging directories must be private");
            println!("{CHILD_SENTINEL}");
            return;
        }

        let current_thread = std::thread::current();
        let test_name = current_thread.name().expect("test thread must be named");
        let output = std::process::Command::new("/bin/sh")
            .args([
                "-c",
                r#"umask 022; exec "$1" --exact "$2" --nocapture"#,
                "quma-staging-umask-022",
            ])
            .arg(std::env::current_exe().unwrap())
            .arg(test_name)
            .env(CHILD_MARKER, "1")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);

        assert!(
            output.status.success(),
            "staging authentication child failed with {}\nstdout:\n{stdout}\nstderr:\n{stderr}",
            output.status
        );
        assert!(
            stdout.contains(CHILD_SENTINEL),
            "staging authentication child did not run the exact test\nstdout:\n{stdout}\nstderr:\n{stderr}"
        );
    }

    fn test_prepared(dirs: &QumaDirs) -> crate::server_transition::PreparedUpdate {
        let config = Config {
            server_host: Some("127.0.0.1".into()),
            server_port: Some(1),
            ..Config::default()
        };
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            let transition = crate::server_transition::acquire(dirs).await.unwrap();
            crate::server_transition::prepare_update(transition, &config, dirs, None, None)
                .await
                .unwrap()
        })
    }

    struct B1ReviewMoveFault {
        remaining_moves: usize,
        staging_path: Option<PathBuf>,
    }

    thread_local! {
        static B1_REVIEW_MOVE_FAULT: std::cell::RefCell<Option<B1ReviewMoveFault>> = const {
            std::cell::RefCell::new(None)
        };
    }

    struct B1ReviewMoveFaultGuard;

    impl B1ReviewMoveFaultGuard {
        fn new(after_moves: usize) -> Self {
            B1_REVIEW_MOVE_FAULT.with(|slot| {
                assert!(slot.borrow().is_none(), "installation fault already armed");
                *slot.borrow_mut() = Some(B1ReviewMoveFault {
                    remaining_moves: after_moves,
                    staging_path: None,
                });
            });
            Self
        }

        fn staging_path(&self) -> PathBuf {
            B1_REVIEW_MOVE_FAULT.with(|slot| {
                slot.borrow()
                    .as_ref()
                    .unwrap()
                    .staging_path
                    .clone()
                    .expect("real installation never reached its file-placement boundary")
            })
        }
    }

    impl Drop for B1ReviewMoveFaultGuard {
        fn drop(&mut self) {
            B1_REVIEW_MOVE_FAULT.with(|slot| *slot.borrow_mut() = None);
        }
    }

    pub(super) fn b1_review_synthetic_install() -> bool {
        B1_REVIEW_MOVE_FAULT.with(|slot| slot.borrow().is_some())
    }

    pub(super) fn b1_review_before_staged_move(staging: &Path) -> Result<()> {
        B1_REVIEW_MOVE_FAULT.with(|slot| {
            let mut slot = slot.borrow_mut();
            if let Some(fault) = slot.as_mut() {
                fault.staging_path = Some(staging.to_path_buf());
                anyhow::ensure!(
                    fault.remaining_moves != 0,
                    "b1 review injected ordinary installation placement interruption"
                );
                fault.remaining_moves -= 1;
            }
            Ok(())
        })
    }

    const B1_REVIEW_FIRST: &str = "BepInEx/plugins/ReviewInstall/first.dll";
    const B1_REVIEW_SECOND: &str = "BepInEx/plugins/ReviewInstall/second.dll";
    const B1_REVIEW_SOURCE_URL: &str =
        "https://review-user:review-password@example.invalid/mod.zip?token=review-token";

    struct B1ReviewInterruptedInstall {
        dirs: QumaDirs,
        db: parking_lot::Mutex<Database>,
        staging: PathBuf,
        write_id: String,
        error: String,
        public_renderings: [String; 3],
        moved: usize,
        _root: TempDir,
    }

    fn b1_review_prepared(dirs: &QumaDirs) -> crate::server_transition::PreparedUpdate {
        let guard = crate::server_transition::TransitionGuard::try_acquire(dirs).unwrap();
        tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(crate::server_transition::test_prepare_stopped(
                guard,
                dirs,
                false,
                false,
                false,
                |_| anyhow::bail!("synthetic stopped installation must not unmount anything"),
            ))
            .unwrap()
    }

    fn b1_review_interrupted_install(addon: bool, moved: usize) -> B1ReviewInterruptedInstall {
        let root = TempDir::new().unwrap();
        let dirs = QumaDirs::from_root(root.path().to_path_buf());
        std::fs::create_dir_all(dirs.spt_server.join("SPT/user/mods")).unwrap();
        let db = Database::open(&dirs.db_path()).unwrap();
        let archive = create_test_zip(&[
            (B1_REVIEW_FIRST, b"first recoverable payload"),
            (B1_REVIEW_SECOND, b"second recoverable payload"),
        ]);
        let config = Config::default();
        let prepared = b1_review_prepared(&dirs);
        let fault = B1ReviewMoveFaultGuard::new(moved);
        let result = if addon {
            let parent = db
                .insert_mod(
                    Some(6100),
                    Some(6101),
                    "ReviewParent",
                    None,
                    "1",
                    "forge",
                    None,
                    None,
                )
                .unwrap();
            install_addon_from_archive_prepared(
                &prepared,
                &InstallAddonRequest {
                    db: &db,
                    dirs: &dirs,
                    config: &config,
                    forge_addon_id: Some(6102),
                    parent_mod_id: parent,
                    version_id: Some(6103),
                    name: "ReviewInstall",
                    slug: None,
                    version: "1",
                    mod_version_constraint: None,
                    archive_path: archive.path(),
                    source: ModSource::Forge,
                    source_url: Some(B1_REVIEW_SOURCE_URL),
                },
            )
        } else {
            install_mod_from_archive_prepared(
                &prepared,
                &InstallRequest {
                    db: &db,
                    dirs: &dirs,
                    config: &config,
                    forge_mod_id: None,
                    version_id: None,
                    name: "ReviewInstall",
                    slug: None,
                    version: "1",
                    archive_path: archive.path(),
                    source: ModSource::Url,
                    source_url: Some(B1_REVIEW_SOURCE_URL),
                    guid: None,
                },
            )
        };
        let failure = result.unwrap_err();
        let public_renderings = [
            format!("{failure}"),
            format!("{failure:#}"),
            format!("{failure:?}"),
        ];
        let recovery = failure
            .downcast_ref::<crate::headless::publication::InstallRecoveryRequired>()
            .expect("installation must return a redacted recovery error with an operator view");
        assert!(format!("{:#}", recovery.original_error())
            .contains("b1 review injected ordinary installation placement interruption"));
        // Task responses can render even full chains; paths require the explicit operator view.
        let error = recovery.operator_message().to_owned();
        let staging = fault.staging_path();
        assert!(staging.starts_with(dirs.staging_dir()));
        drop(fault);
        drop(prepared);
        drop(db);

        // Reopen only through SQLite: never raw-open the database inode.
        let db = Database::open(&dirs.db_path()).unwrap();
        let files = if addon {
            let installed = db.list_addons().unwrap();
            assert_eq!(
                installed.len(),
                1,
                "addon metadata must already be committed"
            );
            db.get_files_for_addon(installed[0].id).unwrap()
        } else {
            let installed = db.list_mods().unwrap();
            assert_eq!(installed.len(), 1, "mod metadata must already be committed");
            db.get_files_for_mod(installed[0].id).unwrap()
        };
        assert_eq!(files.len(), 2, "both file records must survive reopening");
        assert!(db.list_pending_updates().unwrap().is_empty());
        assert!(!dirs.mod_overlay().join(B1_REVIEW_SECOND).exists());
        if moved == 1 {
            assert_eq!(
                std::fs::read(dirs.mod_overlay().join(B1_REVIEW_FIRST)).unwrap(),
                b"first recoverable payload"
            );
        } else {
            assert!(!dirs.mod_overlay().join(B1_REVIEW_FIRST).exists());
        }
        let write_id = db.headless_publication().unwrap().active.unwrap();
        B1ReviewInterruptedInstall {
            dirs,
            db: parking_lot::Mutex::new(db),
            staging,
            write_id,
            error,
            public_renderings,
            moved,
            _root: root,
        }
    }

    fn b1_review_assert_staging_retained(fixture: &B1ReviewInterruptedInstall) {
        assert_eq!(
            std::fs::read(fixture.staging.join(B1_REVIEW_SECOND))
                .ok()
                .as_deref(),
            Some(b"second recoverable payload".as_slice()),
            "normal install error dropped the only remaining recoverable staged bytes: {}",
            fixture.staging.display()
        );
        if fixture.moved == 0 {
            assert_eq!(
                std::fs::read(fixture.staging.join(B1_REVIEW_FIRST)).unwrap(),
                b"first recoverable payload"
            );
        } else {
            assert!(!fixture.staging.join(B1_REVIEW_FIRST).exists());
        }
        cleanup_staging(&fixture.dirs);
        assert_eq!(
            std::fs::read(fixture.staging.join(B1_REVIEW_SECOND)).unwrap(),
            b"second recoverable payload"
        );
    }

    fn b1_review_assert_recovery_blocked(fixture: &B1ReviewInterruptedInstall) -> String {
        use crate::headless::publication::{recover_write, same_publication_intent};
        let before = fixture.db.lock().headless_publication().unwrap();
        let dirty_before = fixture.db.lock().certification_dirty_reason().unwrap();
        assert!(dirty_before.is_some());
        let intent = fixture
            .db
            .lock()
            .publication_intent(&fixture.write_id)
            .unwrap()
            .unwrap();
        let receipt = Path::new(&intent.stage_path).join("intent.json");
        let receipt_before = std::fs::read(&receipt).unwrap();
        let first_before = std::fs::read(fixture.dirs.mod_overlay().join(B1_REVIEW_FIRST)).ok();
        let staged_before = std::fs::read(fixture.staging.join(B1_REVIEW_SECOND)).ok();
        let ready = b1_review_prepared(&fixture.dirs);
        let error = recover_write(&fixture.dirs, &fixture.db, &ready, &fixture.write_id)
            .expect_err("mixed committed metadata and partial files must not be auto-repaired");
        assert_eq!(fixture.db.lock().headless_publication().unwrap(), before);
        assert_eq!(
            fixture.db.lock().certification_dirty_reason().unwrap(),
            dirty_before
        );
        let after = fixture
            .db
            .lock()
            .publication_intent(&fixture.write_id)
            .unwrap()
            .unwrap();
        assert!(same_publication_intent(&intent, &after));
        assert_eq!(std::fs::read(receipt).unwrap(), receipt_before);
        assert!(!Path::new(&intent.final_path).exists());
        assert_eq!(
            std::fs::read(fixture.dirs.mod_overlay().join(B1_REVIEW_FIRST)).ok(),
            first_before
        );
        assert!(!fixture.dirs.mod_overlay().join(B1_REVIEW_SECOND).exists());
        assert_eq!(
            std::fs::read(fixture.staging.join(B1_REVIEW_SECOND)).ok(),
            staged_before
        );
        format!("{error:#}")
    }

    fn b1_review_assert_guidance(fixture: &B1ReviewInterruptedInstall, diagnostic: &str) {
        for secret in [
            "review-user",
            "review-password",
            "review-token",
            "recoverable payload",
        ] {
            assert!(
                !diagnostic.contains(secret),
                "recovery guidance leaked private evidence"
            );
        }
        assert!(
            diagnostic.contains(&fixture.write_id),
            "diagnostic must identify the unresolved write"
        );
        assert!(
            diagnostic.contains(fixture.staging.to_str().unwrap()),
            "diagnostic must locate the actual confined install stage, not only the publication stage"
        );
        let intent = fixture
            .db
            .lock()
            .publication_intent(&fixture.write_id)
            .unwrap()
            .unwrap();
        let receipt = Path::new(&intent.stage_path).join("intent.json");
        assert!(
            diagnostic.contains(receipt.to_str().unwrap()),
            "diagnostic must locate durable receipt evidence"
        );
        assert!(
            diagnostic.contains(fixture.dirs.mod_overlay().to_str().unwrap()),
            "diagnostic must locate the destination layer"
        );
        let lower = diagnostic.to_ascii_lowercase();
        assert!(
            lower.contains("preserv"),
            "guidance must preserve evidence rather than clear the intent"
        );
        assert!(
            lower.contains("restor"),
            "guidance must explain exact evidence restoration before verification"
        );
        assert!(
            lower.contains("stop"),
            "guidance must require a stopped operation boundary"
        );
        assert!(
            lower.contains("verify-publication"),
            "guidance must identify the supported verification command"
        );
    }

    #[test]
    fn b1_review_mod_install_after_commit_preserves_recoverable_staging() {
        let fixture = b1_review_interrupted_install(false, 0);
        b1_review_assert_recovery_blocked(&fixture);
        b1_review_assert_staging_retained(&fixture);
    }

    #[test]
    fn b1_review_mod_install_after_partial_move_preserves_recoverable_staging() {
        let fixture = b1_review_interrupted_install(false, 1);
        b1_review_assert_recovery_blocked(&fixture);
        b1_review_assert_staging_retained(&fixture);
    }

    #[test]
    fn b1_review_addon_install_after_commit_preserves_recoverable_staging() {
        let fixture = b1_review_interrupted_install(true, 0);
        b1_review_assert_recovery_blocked(&fixture);
        b1_review_assert_staging_retained(&fixture);
    }

    #[test]
    fn b1_review_addon_install_after_partial_move_preserves_recoverable_staging() {
        let fixture = b1_review_interrupted_install(true, 1);
        b1_review_assert_recovery_blocked(&fixture);
        b1_review_assert_staging_retained(&fixture);
    }

    #[test]
    fn b1_review_mod_install_failure_reports_confined_recovery_guidance() {
        let fixture = b1_review_interrupted_install(false, 1);
        b1_review_assert_guidance(&fixture, &fixture.error);
    }

    #[test]
    fn b1_review_addon_install_failure_reports_confined_recovery_guidance() {
        let fixture = b1_review_interrupted_install(true, 1);
        b1_review_assert_guidance(&fixture, &fixture.error);
    }

    #[test]
    fn b1_review_mod_install_startup_remains_blocked_with_actionable_evidence_guidance() {
        let fixture = b1_review_interrupted_install(false, 1);
        let diagnostic = b1_review_assert_recovery_blocked(&fixture);
        b1_review_assert_guidance(&fixture, &diagnostic);
    }

    #[test]
    fn b1_review_addon_install_startup_remains_blocked_with_actionable_evidence_guidance() {
        let fixture = b1_review_interrupted_install(true, 1);
        let diagnostic = b1_review_assert_recovery_blocked(&fixture);
        b1_review_assert_guidance(&fixture, &diagnostic);
    }

    #[test]
    fn b1_review_install_stage_cleanup_refuses_replacement_without_deleting_evidence() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        for alias in [false, true] {
            let root = TempDir::new().unwrap();
            let dirs = QumaDirs::from_root(root.path().to_path_buf());
            let stage = staging_tempdir(&dirs).unwrap();
            std::fs::write(stage.path().join("keep.txt"), b"original evidence").unwrap();
            let reference =
                crate::headless::publication::InstallStage::capture(&dirs, stage.path()).unwrap();
            let stage_path = stage.path().to_path_buf();
            let original = stage_path.with_extension("original");
            let stage = RecoverableInstallStage(Some(stage));
            std::fs::rename(&stage_path, &original).unwrap();
            if alias {
                symlink(&original, &stage_path).unwrap();
            } else {
                std::fs::create_dir(&stage_path).unwrap();
                std::fs::set_permissions(&stage_path, std::fs::Permissions::from_mode(0o700))
                    .unwrap();
                std::fs::write(stage_path.join("foreign.txt"), b"replacement evidence").unwrap();
            }

            assert!(stage.cleanup(&dirs, &reference).is_err());

            assert_eq!(
                std::fs::read(original.join("keep.txt")).unwrap(),
                b"original evidence"
            );
            if alias {
                assert!(std::fs::symlink_metadata(&stage_path)
                    .unwrap()
                    .file_type()
                    .is_symlink());
            } else {
                assert_eq!(
                    std::fs::read(stage_path.join("foreign.txt")).unwrap(),
                    b"replacement evidence"
                );
            }
        }
    }

    #[test]
    fn b1_review_install_error_renderings_do_not_disclose_private_evidence() {
        for addon in [false, true] {
            let fixture = b1_review_interrupted_install(addon, 1);
            for diagnostic in &fixture.public_renderings {
                assert!(diagnostic.contains(&fixture.write_id));
                assert!(diagnostic.contains("verify-publication"));
                assert!(!diagnostic.contains(fixture.dirs.root.to_str().unwrap()));
                for private in [
                    "review-user",
                    "review-password",
                    "review-token",
                    "recoverable payload",
                ] {
                    assert!(!diagnostic.contains(private));
                }
            }
            b1_review_assert_guidance(&fixture, &fixture.error);
        }
    }

    #[test]
    fn b1_review_successful_mod_and_addon_installs_remove_only_their_staging() {
        let root = TempDir::new().unwrap();
        let dirs = QumaDirs::from_root(root.path().to_path_buf());
        std::fs::create_dir_all(dirs.spt_server.join("SPT/user/mods")).unwrap();
        let db = Database::open(&dirs.db_path()).unwrap();
        let config = Config::default();
        let prepared = b1_review_prepared(&dirs);
        let unrelated = staging_tempdir(&dirs).unwrap();
        std::fs::write(unrelated.path().join("keep.txt"), b"unrelated evidence").unwrap();
        let synthetic = B1ReviewMoveFaultGuard::new(usize::MAX);
        let mod_archive = create_test_zip(&[(B1_REVIEW_FIRST, b"first recoverable payload")]);
        let mod_id = install_mod_from_archive_prepared(
            &prepared,
            &InstallRequest {
                db: &db,
                dirs: &dirs,
                config: &config,
                forge_mod_id: Some(6200),
                version_id: Some(6201),
                name: "ReviewInstall",
                slug: None,
                version: "1",
                archive_path: mod_archive.path(),
                source: ModSource::Forge,
                source_url: None,
                guid: None,
            },
        )
        .unwrap();
        assert!(!synthetic.staging_path().exists());
        let addon_archive = create_test_zip(&[(B1_REVIEW_SECOND, b"second recoverable payload")]);
        let addon_id = install_addon_from_archive_prepared(
            &prepared,
            &InstallAddonRequest {
                db: &db,
                dirs: &dirs,
                config: &config,
                forge_addon_id: Some(6202),
                parent_mod_id: mod_id,
                version_id: Some(6203),
                name: "ReviewAddon",
                slug: None,
                version: "1",
                mod_version_constraint: None,
                archive_path: addon_archive.path(),
                source: ModSource::Forge,
                source_url: None,
            },
        )
        .unwrap();
        assert!(!synthetic.staging_path().exists());
        assert_eq!(
            db.get_addon(addon_id).unwrap().unwrap().parent_mod_id,
            mod_id
        );
        assert_eq!(
            std::fs::read(dirs.mod_overlay().join(B1_REVIEW_FIRST)).unwrap(),
            b"first recoverable payload"
        );
        assert_eq!(
            std::fs::read(dirs.mod_overlay().join(B1_REVIEW_SECOND)).unwrap(),
            b"second recoverable payload"
        );
        assert!(db.headless_publication().unwrap().active.is_none());
        assert!(db.certification_dirty_reason().unwrap().is_none());
        assert_eq!(std::fs::read_dir(dirs.staging_dir()).unwrap().count(), 1);
        assert_eq!(
            std::fs::read(unrelated.path().join("keep.txt")).unwrap(),
            b"unrelated evidence"
        );
    }

    #[test]
    fn bulk_pauses_are_independent_by_root_and_phase() {
        let root = setup_spt_dir();
        let (entered_a_tx, entered_a_rx) = std::sync::mpsc::channel();
        let (release_a_tx, release_a_rx) = std::sync::mpsc::channel();
        let (entered_b_tx, entered_b_rx) = std::sync::mpsc::channel();
        let (release_b_tx, release_b_rx) = std::sync::mpsc::channel();
        install_test_bulk_pause(root.path(), "auto-backup", entered_a_tx, release_a_rx);
        install_test_bulk_pause(root.path(), "publication-begin", entered_b_tx, release_b_rx);

        let a_root = root.path().to_path_buf();
        let a = std::thread::spawn(move || pause_test_bulk_phase(&a_root, "auto-backup"));
        let b_root = root.path().to_path_buf();
        let b = std::thread::spawn(move || pause_test_bulk_phase(&b_root, "publication-begin"));
        let entered_a = entered_a_rx.recv_timeout(std::time::Duration::from_millis(100));
        let entered_b = entered_b_rx.recv_timeout(std::time::Duration::from_millis(100));
        release_a_tx.send(()).unwrap();
        release_b_tx.send(()).unwrap();
        a.join().unwrap();
        b.join().unwrap();
        assert!(entered_a.is_ok(), "auto-backup pause was overwritten");
        assert!(entered_b.is_ok(), "publication pause was overwritten");
    }

    #[test]
    fn prepared_dependency_install_retains_transition_at_mutation_boundary() {
        let tmp = setup_spt_dir();
        let dirs = QumaDirs::from_legacy(tmp.path().to_path_buf());
        let db = Database::open_in_memory().unwrap();
        let archive = create_test_zip(&[(
            "SPT/user/mods/GuardedDependency/package.json",
            b"dependency",
        )]);
        let config = Config {
            server_host: Some("127.0.0.1".into()),
            server_port: Some(1),
            ..Config::default()
        };
        let prepared = test_prepared(&dirs);
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        install_test_bulk_pause(&dirs.root, "prepared-install", entered_tx, release_rx);
        let worker_dirs = dirs.clone();
        let worker_archive = archive.path().to_path_buf();
        let worker = std::thread::spawn(move || {
            let req = InstallRequest {
                db: &db,
                dirs: &worker_dirs,
                config: &config,
                forge_mod_id: Some(991),
                version_id: Some(992),
                name: "GuardedDependency",
                slug: Some("guarded-dependency"),
                version: "1",
                archive_path: &worker_archive,
                source: ModSource::Forge,
                source_url: None,
                guid: None,
            };
            install_mod_from_archive_prepared(&prepared, &req).map(|id| (id, db))
        });
        entered_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        assert!(
            crate::server_transition::TransitionGuard::try_acquire(&dirs).is_err(),
            "Start must remain excluded during the actual guarded dependency install"
        );
        release_tx.send(()).unwrap();
        let (id, db) = worker.join().unwrap().unwrap();
        assert_eq!(db.get_mod(id).unwrap().unwrap().version, "1");
        assert_eq!(
            std::fs::read(
                dirs.mod_overlay()
                    .join("SPT/user/mods/GuardedDependency/package.json")
            )
            .unwrap(),
            b"dependency"
        );
    }

    #[test]
    fn b1_c1b_mod_install_refuses_unknown_server_even_with_force_without_effects() {
        let tmp = setup_spt_dir();
        let dirs = QumaDirs::from_legacy(tmp.path().to_path_buf());
        let db = Database::open_in_memory().unwrap();
        let archive = create_test_zip(&[("SPT/user/mods/InstallGuard/package.json", b"payload")]);
        let target = dirs
            .mod_overlay()
            .join("SPT/user/mods/InstallGuard/package.json");
        let before_stamp = db.headless_publication().unwrap().stamp;
        let before_mods: i64 = db
            .conn()
            .query_row("SELECT COUNT(*) FROM installed_mods", [], |row| row.get(0))
            .unwrap();
        let mut config = Config::default();
        config.server_container = Some("unknown-synthetic-server".into());

        let result = install_mod_from_archive(&InstallRequest {
            db: &db,
            dirs: &dirs,
            config: &config,
            forge_mod_id: Some(901),
            version_id: Some(902),
            name: "InstallGuard",
            slug: None,
            version: "1",
            archive_path: archive.path(),
            source: ModSource::File,
            source_url: None,
            guid: None,
        });

        assert!(
            result.is_err(),
            "unknown managed-server inspection must refuse installation; --force cannot establish stopped authority"
        );
        assert!(!target.exists());
        let after_mods: i64 = db
            .conn()
            .query_row("SELECT COUNT(*) FROM installed_mods", [], |row| row.get(0))
            .unwrap();
        assert_eq!(after_mods, before_mods);
        assert_eq!(db.headless_publication().unwrap().stamp, before_stamp);
        assert_eq!(db.certification_dirty_reason().unwrap(), None);
    }

    #[test]
    fn b1_c1b_mod_install_preserves_existing_target_claim() {
        let tmp = setup_spt_dir();
        let dirs = QumaDirs::from_legacy(tmp.path().to_path_buf());
        let db = Database::open_in_memory().unwrap();
        let archive = create_test_zip(&[("SPT/user/mods/Existing/package.json", b"new")]);
        let target = dirs
            .mod_overlay()
            .join("SPT/user/mods/Existing/package.json");
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        std::fs::write(&target, b"existing-claim").unwrap();
        let before_stamp = db.headless_publication().unwrap().stamp;

        let result = install_mod_from_archive(&InstallRequest {
            db: &db,
            dirs: &dirs,
            config: &Config::default(),
            forge_mod_id: Some(900),
            version_id: Some(901),
            name: "Existing",
            slug: None,
            version: "1",
            archive_path: archive.path(),
            source: ModSource::File,
            source_url: None,
            guid: None,
        });

        assert!(result.is_err());
        assert_eq!(std::fs::read(&target).unwrap(), b"existing-claim");
        assert!(db.list_mods().unwrap().is_empty());
        assert_eq!(db.headless_publication().unwrap().stamp, before_stamp);
        assert_eq!(db.certification_dirty_reason().unwrap(), None);
    }

    #[test]
    fn b1_c1b_addon_install_seals_metadata_and_target_bytes() {
        let tmp = setup_spt_dir();
        let dirs = QumaDirs::from_legacy(tmp.path().to_path_buf());
        let db = Database::open_in_memory().unwrap();
        let parent_archive = create_test_zip(&[("SPT/user/mods/Parent/package.json", b"parent")]);
        let parent_id = install_mod_from_archive(&InstallRequest {
            db: &db,
            dirs: &dirs,
            config: &Config::default(),
            forge_mod_id: Some(910),
            version_id: Some(911),
            name: "Parent",
            slug: None,
            version: "1.0",
            archive_path: parent_archive.path(),
            source: ModSource::Forge,
            source_url: None,
            guid: None,
        })
        .unwrap();
        let archive = create_test_zip(&[("SPT/user/mods/Addon/package.json", b"addon-bytes")]);
        let before = db.headless_publication().unwrap().stamp;

        let addon_id = install_addon_from_archive(&InstallAddonRequest {
            db: &db,
            dirs: &dirs,
            config: &Config::default(),
            forge_addon_id: Some(912),
            parent_mod_id: parent_id,
            version_id: Some(913),
            name: "Addon",
            slug: None,
            version: "1.0",
            mod_version_constraint: None,
            archive_path: archive.path(),
            source: ModSource::Forge,
            source_url: None,
        })
        .unwrap();

        let target = dirs.mod_overlay().join("SPT/user/mods/Addon/package.json");
        assert_eq!(std::fs::read(target).unwrap(), b"addon-bytes");
        assert_eq!(
            db.get_addon(addon_id).unwrap().unwrap().parent_mod_id,
            parent_id
        );
        let after = db.headless_publication().unwrap();
        assert_eq!(after.stamp.lineage, before.lineage);
        assert!(after.stamp.revision > before.revision);
        assert!(matches!(
            after.fence,
            Some(crate::headless::publication::BootFence::Stopped)
        ));
        assert!(after.active.is_none());
        assert_eq!(db.certification_dirty_reason().unwrap(), None);
    }

    #[test]
    fn b1_c1b_addon_install_rechecks_parent_after_download_before_effects() {
        let tmp = setup_spt_dir();
        let dirs = QumaDirs::from_legacy(tmp.path().to_path_buf());
        let db = Database::open_in_memory().unwrap();
        let parent_id = db
            .insert_mod(
                Some(920),
                Some(921),
                "Parent",
                None,
                "1",
                "forge",
                None,
                None,
            )
            .unwrap();
        let archive = create_test_zip(&[("SPT/user/mods/Addon/package.json", b"stale-parent")]);
        let prepared = test_prepared(&dirs);
        db.delete_mod(parent_id).unwrap();
        let before = db.headless_publication().unwrap().stamp;

        let result = install_addon_from_archive_prepared(
            &prepared,
            &InstallAddonRequest {
                db: &db,
                dirs: &dirs,
                config: &Config::default(),
                forge_addon_id: Some(922),
                parent_mod_id: parent_id,
                version_id: Some(923),
                name: "Addon",
                slug: None,
                version: "1",
                mod_version_constraint: None,
                archive_path: archive.path(),
                source: ModSource::Forge,
                source_url: None,
            },
        );

        assert!(result.is_err());
        assert!(!dirs
            .mod_overlay()
            .join("SPT/user/mods/Addon/package.json")
            .exists());
        assert!(db.list_addons().unwrap().is_empty());
        let after = db.headless_publication().unwrap();
        assert_eq!(after.stamp, before);
        assert!(after.active.is_none());
        assert_eq!(db.certification_dirty_reason().unwrap(), None);
    }

    #[test]
    fn b1_source_writer_matrix_disable_fences_boot_and_seals_layer_retirement() {
        let tmp = setup_spt_dir();
        let dirs = QumaDirs::from_root(tmp.path().to_path_buf());
        let db = Database::open_in_memory().unwrap();
        let relative = "BepInEx/plugins/Writer/test.dll";
        let payload = b"plugin bytes";
        let hash = crate::spt::mods::compute_hash_public(payload);
        let mod_id = db
            .insert_mod(
                Some(100),
                Some(200),
                "Writer",
                None,
                "1",
                "forge",
                None,
                None,
            )
            .unwrap();
        db.insert_file(mod_id, relative, Some(&hash), Some(payload.len() as i64))
            .unwrap();
        let source = dirs.mod_overlay().join(relative);
        std::fs::create_dir_all(source.parent().unwrap()).unwrap();
        std::fs::write(&source, payload).unwrap();
        let before = db.headless_publication().unwrap().stamp;
        let ready = test_prepared(&dirs);
        let other = tempfile::tempdir().unwrap();
        let other_dirs = QumaDirs::from_root(other.path().to_path_buf());
        assert!(remove_mod_by_id(&ready, &db, &other_dirs, &Config::default(), mod_id,).is_err());
        assert!(db.get_mod(mod_id).unwrap().is_some());
        assert_eq!(std::fs::read(&source).unwrap(), payload);

        disable_mod_under_transition(&ready, &db, &dirs, &Config::default(), mod_id).unwrap();

        let after = db.headless_publication().unwrap();
        assert!(matches!(
            after.fence,
            Some(crate::headless::publication::BootFence::Stopped)
        ));
        assert!(after.stamp.revision > before.revision);
        assert!(!source.exists());
        assert_eq!(
            std::fs::read(dirs.disabled_dir().join(relative)).unwrap(),
            payload
        );
        let retired = db
            .headless_retirements_since(&after.stamp.lineage, before.revision, after.stamp.revision)
            .unwrap();
        assert!(retired
            .iter()
            .any(|item| item.path == relative && item.reason == "disabled"));

        enable_mod(&ready, &db, &dirs, &Config::default(), mod_id).unwrap();
        remove_mod_by_id(&ready, &db, &dirs, &Config::default(), mod_id).unwrap();
        assert!(db.get_mod(mod_id).unwrap().is_none());
        assert!(!source.exists());
        assert!(!dirs.disabled_dir().join(relative).exists());
        let after_remove = db.headless_publication().unwrap();
        assert!(matches!(
            after_remove.fence,
            Some(crate::headless::publication::BootFence::Stopped)
        ));
        let removed = db
            .headless_retirements_since(
                &after_remove.stamp.lineage,
                after.stamp.revision,
                after_remove.stamp.revision,
            )
            .unwrap();
        assert!(removed.iter().any(|item| item.path == relative));
    }

    #[test]
    fn b1_source_writer_remove_preserves_an_earlier_boot_fence() {
        let tmp = setup_spt_dir();
        let dirs = QumaDirs::from_root(tmp.path().to_path_buf());
        let db = Database::open_in_memory().unwrap();
        let relative = "BepInEx/plugins/Prior/fenced.dll";
        let payload = b"fenced bytes";
        let hash = crate::spt::mods::compute_hash_public(payload);
        let mod_id = db
            .insert_mod(
                Some(101),
                Some(201),
                "Prior",
                None,
                "1",
                "forge",
                None,
                None,
            )
            .unwrap();
        db.insert_file(mod_id, relative, Some(&hash), Some(payload.len() as i64))
            .unwrap();
        let source = dirs.mod_overlay().join(relative);
        std::fs::create_dir_all(source.parent().unwrap()).unwrap();
        std::fs::write(&source, payload).unwrap();
        let prior = crate::headless::publication::BootFence::Previous(
            crate::headless::provisioning::inventory::Boot {
                id: "container-before-write".into(),
                started_at: "2026-12-13T00:00:00Z".into(),
            },
        );
        db.conn()
            .execute(
                "UPDATE headless_publication SET boot_fence = ?1 WHERE id = 1",
                [serde_json::to_string(&prior).unwrap()],
            )
            .unwrap();
        let ready = test_prepared(&dirs);

        remove_mod_by_id(&ready, &db, &dirs, &Config::default(), mod_id).unwrap();

        assert_eq!(db.headless_publication().unwrap().fence, Some(prior));
        assert!(db.get_mod(mod_id).unwrap().is_none());
        assert!(!source.exists());
    }

    #[test]
    fn current_layout_staged_install_tracks_actual_paths_and_toggles() {
        let tmp = TempDir::new().unwrap();
        let dirs = QumaDirs::from_root(tmp.path().to_path_buf());
        std::fs::create_dir_all(dirs.spt_server.join("SPT_Runtime/user/mods")).unwrap();
        let db = Database::open_in_memory().unwrap();
        let mut config = Config::default();
        config.backup.auto_backup = false;
        let archive = create_test_zip(&[("SPT/user/mods/TestMod/package.json", b"{}")]);
        let id = install_mod_from_archive(&InstallRequest {
            db: &db,
            dirs: &dirs,
            config: &config,
            forge_mod_id: Some(100),
            version_id: Some(200),
            name: "TestMod",
            slug: None,
            version: "1.0.0",
            archive_path: archive.path(),
            source: ModSource::Forge,
            source_url: None,
            guid: None,
        })
        .unwrap();
        let relative = "SPT_Runtime/user/mods/TestMod/package.json";
        assert_eq!(db.get_files_for_mod(id).unwrap()[0].file_path, relative);
        assert!(dirs.mod_overlay().join(relative).is_file());
        assert!(!dirs
            .mod_overlay()
            .join("SPT/user/mods/TestMod/package.json")
            .exists());
        let prepared = test_prepared(&dirs);
        disable_mod(&prepared, &db, &dirs, &config, id).unwrap();
        assert!(dirs.disabled_dir().join(relative).is_file());
        enable_mod(&prepared, &db, &dirs, &config, id).unwrap();
        assert!(dirs.mod_overlay().join(relative).is_file());
    }

    #[test]
    fn install_extracts_files_and_records_in_db() {
        let spt_dir = setup_spt_dir();
        let dirs = QumaDirs::from_legacy(spt_dir.path().to_path_buf());
        let db = Database::open_in_memory().unwrap();
        let zip = create_test_zip(&[
            ("SPT/user/mods/TestMod/package.json", b"{\"name\":\"test\"}"),
            ("SPT/user/mods/TestMod/src/mod.ts", b"export class Mod {}"),
        ]);
        let before = db.headless_publication().unwrap().stamp;

        let db_id = install_mod_from_archive(&InstallRequest {
            db: &db,
            dirs: &dirs,
            config: &Config::default(),
            forge_mod_id: Some(100),
            version_id: Some(200),
            name: "TestMod",
            slug: Some("test-mod"),
            version: "1.0.0",
            archive_path: zip.path(),
            source: ModSource::Forge,
            source_url: None,
            guid: None,
        })
        .unwrap();

        let installed = db.get_mod(db_id).unwrap().unwrap();
        assert_eq!(installed.name, "TestMod");
        assert_eq!(installed.version, "1.0.0");

        let files = db.get_files_for_mod(db_id).unwrap();
        assert_eq!(files.len(), 2);

        assert!(spt_dir
            .path()
            .join("SPT/user/mods/TestMod/package.json")
            .exists());
        assert!(spt_dir
            .path()
            .join("SPT/user/mods/TestMod/src/mod.ts")
            .exists());
        let after = db.headless_publication().unwrap();
        assert!(after.stamp.revision > before.revision);
        assert!(matches!(
            after.fence,
            Some(crate::headless::publication::BootFence::Stopped)
        ));
        assert!(after.active.is_none());
        assert_eq!(db.certification_dirty_reason().unwrap(), None);
    }

    #[test]
    fn install_does_not_leave_orphan_files_on_db_failure() {
        let spt_dir = setup_spt_dir();
        let dirs = QumaDirs::from_legacy(spt_dir.path().to_path_buf());
        let db = Database::open_in_memory().unwrap();

        // First install succeeds
        let zip1 = create_test_zip(&[("SPT/user/mods/ModA/package.json", b"{\"name\":\"a\"}")]);
        install_mod_from_archive(&InstallRequest {
            db: &db,
            dirs: &dirs,
            config: &Config::default(),
            forge_mod_id: Some(100),
            version_id: Some(200),
            name: "ModA",
            slug: None,
            version: "1.0.0",
            archive_path: zip1.path(),
            source: ModSource::Forge,
            source_url: None,
            guid: None,
        })
        .unwrap();

        // Second install with the SAME forge_mod_id should fail (UNIQUE constraint)
        let zip2 = create_test_zip(&[("SPT/user/mods/ModB/package.json", b"{\"name\":\"b\"}")]);
        let result = install_mod_from_archive(&InstallRequest {
            db: &db,
            dirs: &dirs,
            config: &Config::default(),
            forge_mod_id: Some(100), // same ID — triggers UNIQUE constraint
            version_id: Some(300),
            name: "ModB",
            slug: None,
            version: "2.0.0",
            archive_path: zip2.path(),
            source: ModSource::Forge,
            source_url: None,
            guid: None,
        });
        assert!(result.is_err(), "duplicate forge_mod_id should fail");

        // ModB's files should NOT exist on disk (staging was cleaned up)
        assert!(
            !spt_dir.path().join("SPT/user/mods/ModB").exists(),
            "ModB files should not be on disk after failed install"
        );

        // ModA's files should still be intact
        assert!(
            spt_dir
                .path()
                .join("SPT/user/mods/ModA/package.json")
                .exists(),
            "ModA files should still exist"
        );
    }

    #[tokio::test]
    async fn async_mod_update_refuses_target_only_untracked_collision_before_effects() {
        let root = setup_spt_dir();
        let dirs = QumaDirs::from_legacy(root.path().into());
        let mut config = Config {
            server_port: Some(1),
            ..Config::default()
        };
        config.backup.auto_backup = false;
        let db = Database::open(&dirs.db_path()).unwrap();
        let old = create_test_zip(&[("SPT/user/mods/Collision/package.json", b"old")]);
        let id = install_mod_from_archive_async(&InstallRequest {
            db: &db,
            dirs: &dirs,
            config: &config,
            forge_mod_id: Some(991),
            version_id: Some(992),
            name: "Collision",
            slug: None,
            version: "1",
            archive_path: old.path(),
            source: ModSource::Forge,
            source_url: None,
            guid: None,
        })
        .await
        .unwrap();
        let target = dirs
            .mod_overlay()
            .join("SPT/user/mods/Collision/untracked.json");
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        std::fs::write(&target, b"operator data").unwrap();
        let before_files = db.get_files_for_mod(id).unwrap();
        let before_stamp = db.headless_publication().unwrap().stamp;
        let new = create_test_zip(&[
            ("SPT/user/mods/Collision/package.json", b"new"),
            (
                "SPT/user/mods/Collision/untracked.json",
                b"archive overwrite",
            ),
        ]);
        let staging = staging_tempdir(&dirs).unwrap();
        let extracted = crate::spt::mods::extract_mod_for_layout(
            new.path(),
            staging.path(),
            crate::spt::layout::detect_layout(&dirs.spt_server).unwrap(),
        )
        .unwrap();
        let guard = crate::server_transition::acquire(&dirs).await.unwrap();
        let prepared = crate::server_transition::prepare_update(guard, &config, &dirs, None, None)
            .await
            .unwrap();
        let shared = Arc::new(parking_lot::Mutex::new(db));
        let result = apply_mod_update(
            prepared,
            shared.clone(),
            dirs.clone(),
            config,
            staging.path().into(),
            extracted,
            id,
            993,
            "2".into(),
        )
        .await;
        assert!(
            result.is_err(),
            "untracked target-only path must refuse update"
        );
        let db = shared.lock();
        assert_eq!(std::fs::read(target).unwrap(), b"operator data");
        assert_eq!(db.get_mod(id).unwrap().unwrap().version, "1");
        assert_eq!(db.get_files_for_mod(id).unwrap().len(), before_files.len());
        assert!(db.list_pending_updates().unwrap().is_empty());
        assert!(db.headless_publication().unwrap().active.is_none());
        assert_eq!(db.headless_publication().unwrap().stamp, before_stamp);
    }

    #[tokio::test]
    async fn async_addon_update_refuses_target_only_untracked_collision_before_effects() {
        let root = setup_spt_dir();
        let dirs = QumaDirs::from_legacy(root.path().into());
        let mut config = Config {
            server_port: Some(1),
            ..Config::default()
        };
        config.backup.auto_backup = false;
        let db = Database::open(&dirs.db_path()).unwrap();
        let parent_archive = create_test_zip(&[("SPT/user/mods/Parent/package.json", b"parent")]);
        let parent = install_mod_from_archive_async(&InstallRequest {
            db: &db,
            dirs: &dirs,
            config: &config,
            forge_mod_id: Some(994),
            version_id: Some(995),
            name: "Parent",
            slug: None,
            version: "1",
            archive_path: parent_archive.path(),
            source: ModSource::Forge,
            source_url: None,
            guid: None,
        })
        .await
        .unwrap();
        let old = create_test_zip(&[("SPT/user/mods/Addon/package.json", b"old")]);
        let addon = install_addon_from_archive_async(&InstallAddonRequest {
            db: &db,
            dirs: &dirs,
            config: &config,
            forge_addon_id: Some(996),
            parent_mod_id: parent,
            version_id: Some(997),
            name: "Addon",
            slug: None,
            version: "1",
            mod_version_constraint: Some("1"),
            archive_path: old.path(),
            source: ModSource::Forge,
            source_url: None,
        })
        .await
        .unwrap();
        let target = dirs
            .mod_overlay()
            .join("SPT/user/mods/Addon/untracked.json");
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        std::fs::write(&target, b"operator data").unwrap();
        let before_files = db.get_files_for_addon(addon).unwrap();
        let before_stamp = db.headless_publication().unwrap().stamp;
        let new = create_test_zip(&[
            ("SPT/user/mods/Addon/package.json", b"new"),
            ("SPT/user/mods/Addon/untracked.json", b"archive overwrite"),
        ]);
        let staging = staging_tempdir(&dirs).unwrap();
        let extracted = crate::spt::mods::extract_mod_for_layout(
            new.path(),
            staging.path(),
            crate::spt::layout::detect_layout(&dirs.spt_server).unwrap(),
        )
        .unwrap();
        let guard = crate::server_transition::acquire(&dirs).await.unwrap();
        let prepared = crate::server_transition::prepare_update(guard, &config, &dirs, None, None)
            .await
            .unwrap();
        let shared = Arc::new(parking_lot::Mutex::new(db));
        let result = apply_addon_update(
            prepared,
            shared.clone(),
            dirs.clone(),
            config,
            staging.path().into(),
            extracted,
            addon,
            998,
            "2".into(),
            Some("1".into()),
            996,
        )
        .await;
        assert!(
            result.is_err(),
            "untracked target-only path must refuse addon update"
        );
        let db = shared.lock();
        assert_eq!(std::fs::read(target).unwrap(), b"operator data");
        assert_eq!(db.get_addon(addon).unwrap().unwrap().version, "1");
        assert_eq!(
            db.get_addon(addon)
                .unwrap()
                .unwrap()
                .mod_version_constraint
                .as_deref(),
            Some("1")
        );
        assert_eq!(
            db.get_files_for_addon(addon).unwrap().len(),
            before_files.len()
        );
        assert!(db.list_pending_updates().unwrap().is_empty());
        assert!(db.headless_publication().unwrap().active.is_none());
        assert_eq!(db.headless_publication().unwrap().stamp, before_stamp);
    }

    #[tokio::test]
    async fn async_mod_update_preserves_dirty_marker_when_owner_drifts_during_swap() {
        let root = setup_spt_dir();
        let dirs = QumaDirs::from_legacy(root.path().into());
        let mut config = Config {
            server_port: Some(1),
            ..Config::default()
        };
        config.backup.auto_backup = false;
        let db = Database::open(&dirs.db_path()).unwrap();
        let old = create_test_zip(&[("SPT/user/mods/Drift/package.json", b"old")]);
        let id = install_mod_from_archive_async(&InstallRequest {
            db: &db,
            dirs: &dirs,
            config: &config,
            forge_mod_id: Some(981),
            version_id: Some(982),
            name: "Drift",
            slug: None,
            version: "1",
            archive_path: old.path(),
            source: ModSource::Forge,
            source_url: None,
            guid: None,
        })
        .await
        .unwrap();
        let new = create_test_zip(&[("SPT/user/mods/Drift/package.json", b"new")]);
        let staging = staging_tempdir(&dirs).unwrap();
        let extracted = crate::spt::mods::extract_mod_for_layout(
            new.path(),
            staging.path(),
            crate::spt::layout::detect_layout(&dirs.spt_server).unwrap(),
        )
        .unwrap();
        let guard = crate::server_transition::acquire(&dirs).await.unwrap();
        let prepared = crate::server_transition::prepare_update(guard, &config, &dirs, None, None)
            .await
            .unwrap();
        let shared = Arc::new(parking_lot::Mutex::new(db));
        let injection_db = shared.clone();
        let result = apply_mod_update_with_swap(
            prepared,
            shared.clone(),
            dirs.clone(),
            config.clone(),
            staging.path().into(),
            extracted,
            id,
            983,
            "2".into(),
            move |stage, destination, files| {
                move_staged_files(stage, destination, files)?;
                injection_db.lock().update_mod(id, 984, "drifted")?;
                Ok(())
            },
        )
        .await;
        assert!(
            result.is_err(),
            "changed owner must not be silently overwritten"
        );
        drop(shared);
        let reopened = Database::open(&dirs.db_path()).unwrap();
        assert_eq!(reopened.get_mod(id).unwrap().unwrap().version, "drifted");
        let marker = reopened.list_pending_updates().unwrap();
        assert_eq!(marker.len(), 1);
        let write_id = marker[0].publication_id.as_deref().unwrap();
        assert_eq!(
            reopened.headless_publication().unwrap().active.as_deref(),
            Some(write_id)
        );
        let guard = crate::server_transition::acquire(&dirs).await.unwrap();
        let recovery = crate::server_transition::prepare_update(guard, &config, &dirs, None, None)
            .await
            .unwrap();
        assert!(recover_pending_updates(&recovery, &reopened, &dirs).is_err());
        assert_eq!(reopened.list_pending_updates().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn async_addon_update_preserves_dirty_marker_when_linked_marker_drifts() {
        let root = setup_spt_dir();
        let dirs = QumaDirs::from_legacy(root.path().into());
        let mut config = Config {
            server_port: Some(1),
            ..Config::default()
        };
        config.backup.auto_backup = false;
        let db = Database::open(&dirs.db_path()).unwrap();
        let parent_archive = create_test_zip(&[("SPT/user/mods/Parent/package.json", b"parent")]);
        let parent = install_mod_from_archive_async(&InstallRequest {
            db: &db,
            dirs: &dirs,
            config: &config,
            forge_mod_id: Some(985),
            version_id: Some(986),
            name: "Parent",
            slug: None,
            version: "1",
            archive_path: parent_archive.path(),
            source: ModSource::Forge,
            source_url: None,
            guid: None,
        })
        .await
        .unwrap();
        let old = create_test_zip(&[("SPT/user/mods/Addon/package.json", b"old")]);
        let addon = install_addon_from_archive_async(&InstallAddonRequest {
            db: &db,
            dirs: &dirs,
            config: &config,
            forge_addon_id: Some(987),
            parent_mod_id: parent,
            version_id: Some(988),
            name: "Addon",
            slug: None,
            version: "1",
            mod_version_constraint: Some("1"),
            archive_path: old.path(),
            source: ModSource::Forge,
            source_url: None,
        })
        .await
        .unwrap();
        let new = create_test_zip(&[("SPT/user/mods/Addon/package.json", b"new")]);
        let staging = staging_tempdir(&dirs).unwrap();
        let extracted = crate::spt::mods::extract_mod_for_layout(
            new.path(),
            staging.path(),
            crate::spt::layout::detect_layout(&dirs.spt_server).unwrap(),
        )
        .unwrap();
        let guard = crate::server_transition::acquire(&dirs).await.unwrap();
        let prepared = crate::server_transition::prepare_update(guard, &config, &dirs, None, None)
            .await
            .unwrap();
        let shared = Arc::new(parking_lot::Mutex::new(db));
        let injection_db = shared.clone();
        let result = apply_addon_update_with_swap(
            prepared, shared.clone(), dirs.clone(), config.clone(), staging.path().into(), extracted,
            addon, 989, "2".into(), Some("1".into()), 987,
            move |stage, destination, files| {
                move_staged_files(stage, destination, files)?;
                let db = injection_db.lock();
                let marker = db.list_pending_updates()?.into_iter().find(|row| row.mod_db_id == addon).unwrap();
                db.conn().execute("UPDATE pending_updates SET target_constraint_known=1,target_mod_version_constraint='drifted' WHERE id=?1", [marker.id])?;
                Ok(())
            },
        ).await;
        assert!(
            result.is_err(),
            "changed linked marker must not be silently deleted"
        );
        drop(shared);
        let reopened = Database::open(&dirs.db_path()).unwrap();
        assert_eq!(reopened.get_addon(addon).unwrap().unwrap().version, "1");
        let marker = reopened.list_pending_updates().unwrap();
        assert_eq!(marker.len(), 1);
        assert_eq!(
            marker[0].target_mod_version_constraint.as_deref(),
            Some("drifted")
        );
        let write_id = marker[0].publication_id.as_deref().unwrap();
        assert_eq!(
            reopened.headless_publication().unwrap().active.as_deref(),
            Some(write_id)
        );
        let guard = crate::server_transition::acquire(&dirs).await.unwrap();
        let recovery = crate::server_transition::prepare_update(guard, &config, &dirs, None, None)
            .await
            .unwrap();
        assert!(recover_pending_updates(&recovery, &reopened, &dirs).is_err());
        assert_eq!(reopened.list_pending_updates().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn async_mod_and_addon_updates_preserve_server_fence_across_client_only_updates() {
        let root = setup_spt_dir();
        let dirs = QumaDirs::from_legacy(root.path().into());
        let mut config = Config {
            server_port: Some(1),
            ..Config::default()
        };
        config.backup.auto_backup = false;
        let db = Database::open(&dirs.db_path()).unwrap();

        let server_mod = create_test_zip(&[("SPT/user/mods/ServerMod/server.js", b"server-v1")]);
        let mod_id = install_mod_from_archive_async(&InstallRequest {
            db: &db,
            dirs: &dirs,
            config: &config,
            forge_mod_id: Some(1_001),
            version_id: Some(1_002),
            name: "ServerMod",
            slug: None,
            version: "1",
            archive_path: server_mod.path(),
            source: ModSource::Forge,
            source_url: None,
            guid: None,
        })
        .await
        .unwrap();
        assert!(matches!(
            db.headless_publication().unwrap().fence,
            Some(crate::headless::publication::BootFence::Stopped)
        ));

        let parent_archive = create_test_zip(&[("BepInEx/plugins/Parent.dll", b"parent-v1")]);
        let parent_id = install_mod_from_archive_async(&InstallRequest {
            db: &db,
            dirs: &dirs,
            config: &config,
            forge_mod_id: Some(1_003),
            version_id: Some(1_004),
            name: "Parent",
            slug: None,
            version: "1",
            archive_path: parent_archive.path(),
            source: ModSource::Forge,
            source_url: None,
            guid: None,
        })
        .await
        .unwrap();
        let addon_archive = create_test_zip(&[("BepInEx/plugins/Addon/old.dll", b"addon-v1")]);
        let addon_id = install_addon_from_archive_async(&InstallAddonRequest {
            db: &db,
            dirs: &dirs,
            config: &config,
            forge_addon_id: Some(1_005),
            parent_mod_id: parent_id,
            version_id: Some(1_006),
            name: "Addon",
            slug: None,
            version: "1",
            mod_version_constraint: Some("1"),
            archive_path: addon_archive.path(),
            source: ModSource::Forge,
            source_url: None,
        })
        .await
        .unwrap();

        let shared = Arc::new(parking_lot::Mutex::new(db));
        let mod_v2 = create_test_zip(&[("BepInEx/plugins/ServerMod/client-v2.dll", b"client-v2")]);
        let mod_staging = staging_tempdir(&dirs).unwrap();
        let mod_files = crate::spt::mods::extract_mod_for_layout(
            mod_v2.path(),
            mod_staging.path(),
            crate::spt::layout::detect_layout(&dirs.spt_server).unwrap(),
        )
        .unwrap();
        let guard = crate::server_transition::acquire(&dirs).await.unwrap();
        let prepared = crate::server_transition::prepare_update(guard, &config, &dirs, None, None)
            .await
            .unwrap();
        apply_mod_update(
            prepared,
            shared.clone(),
            dirs.clone(),
            config.clone(),
            mod_staging.path().into(),
            mod_files,
            mod_id,
            1_007,
            "2".into(),
        )
        .await
        .unwrap();
        assert_eq!(shared.lock().get_mod(mod_id).unwrap().unwrap().version, "2");
        assert!(!dirs
            .mod_overlay()
            .join("SPT/user/mods/ServerMod/server.js")
            .exists());
        assert!(dirs
            .mod_overlay()
            .join("BepInEx/plugins/ServerMod/client-v2.dll")
            .exists());
        assert!(matches!(
            shared.lock().headless_publication().unwrap().fence,
            Some(crate::headless::publication::BootFence::Stopped)
        ));

        let addon_v2 = create_test_zip(&[("BepInEx/plugins/Addon/new.dll", b"addon-v2")]);
        let addon_staging = staging_tempdir(&dirs).unwrap();
        let addon_files = crate::spt::mods::extract_mod_for_layout(
            addon_v2.path(),
            addon_staging.path(),
            crate::spt::layout::detect_layout(&dirs.spt_server).unwrap(),
        )
        .unwrap();
        let guard = crate::server_transition::acquire(&dirs).await.unwrap();
        let prepared = crate::server_transition::prepare_update(guard, &config, &dirs, None, None)
            .await
            .unwrap();
        apply_addon_update(
            prepared,
            shared.clone(),
            dirs.clone(),
            config.clone(),
            addon_staging.path().into(),
            addon_files,
            addon_id,
            1_008,
            "2".into(),
            Some("1".into()),
            1_005,
        )
        .await
        .unwrap();
        assert_eq!(
            shared.lock().get_addon(addon_id).unwrap().unwrap().version,
            "2"
        );
        assert!(dirs
            .mod_overlay()
            .join("BepInEx/plugins/Addon/new.dll")
            .exists());
        assert!(!dirs
            .mod_overlay()
            .join("BepInEx/plugins/Addon/old.dll")
            .exists());
        assert!(matches!(
            shared.lock().headless_publication().unwrap().fence,
            Some(crate::headless::publication::BootFence::Stopped)
        ));
    }

    #[tokio::test]
    async fn runtime_update_cancelled_waiter_keeps_lock_until_blocking_swap_finishes() {
        let root = setup_spt_dir();
        let dirs = QumaDirs::from_legacy(root.path().into());
        let config = Config {
            server_port: Some(1),
            ..Config::default()
        };
        let db = Database::open_in_memory().unwrap();
        let old = create_test_zip(&[("SPT/user/mods/TestMod/package.json", b"old")]);
        let id = install_mod_from_archive_async(&InstallRequest {
            db: &db,
            dirs: &dirs,
            config: &config,
            forge_mod_id: Some(100),
            version_id: Some(200),
            name: "TestMod",
            slug: None,
            version: "1",
            archive_path: old.path(),
            source: ModSource::Forge,
            source_url: None,
            guid: None,
        })
        .await
        .unwrap();
        let new = create_test_zip(&[("SPT/user/mods/TestMod/package.json", b"new")]);
        let staging = staging_tempdir(&dirs).unwrap();
        let extracted = crate::spt::mods::extract_mod_for_layout(
            new.path(),
            staging.path(),
            crate::spt::layout::detect_layout(&dirs.spt_server).unwrap(),
        )
        .unwrap();
        let guard = crate::server_transition::acquire(&dirs).await.unwrap();
        let svm = Arc::new(parking_lot::RwLock::new(None));
        let prepared = crate::server_transition::prepare_update(
            guard,
            &config,
            &dirs,
            None,
            Some(svm.clone()),
        )
        .await
        .unwrap();
        let db = Arc::new(parking_lot::Mutex::new(db));
        let observed_svm = svm.clone();
        let observed_db = db.clone();
        let observed_dirs = dirs.clone();
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let recovery_config = config.clone();
        let worker = tokio::spawn(apply_mod_update_with_swap(
            prepared,
            db.clone(),
            dirs.clone(),
            config,
            staging.path().into(),
            extracted,
            id,
            201,
            "2".into(),
            move |staging, root, files| {
                assert!(
                    crate::server_transition::TransitionGuard::try_acquire(&observed_dirs).is_err()
                );
                assert!(
                    observed_svm.try_write().is_none(),
                    "filesystem swap retains existing SVM exclusion"
                );
                let db = observed_db
                    .try_lock()
                    .expect("no DB guard across filesystem swap");
                let pending = db.list_pending_updates().unwrap();
                assert_eq!(pending.len(), 1, "marker precedes replacement");
                let active = db.headless_publication().unwrap().active.unwrap();
                assert_eq!(pending[0].publication_id.as_deref(), Some(active.as_str()));
                let intent = db.publication_intent(&active).unwrap().unwrap();
                assert_eq!(intent.phase, "active");
                assert_eq!(intent.target_id, active);
                assert_eq!(db.get_mod(id).unwrap().unwrap().version, "1");
                drop(db);
                entered_tx.send(()).unwrap();
                release_rx
                    .recv_timeout(std::time::Duration::from_secs(5))
                    .unwrap();
                move_staged_files(staging, root, files)
            },
        ));
        tokio::time::timeout(std::time::Duration::from_secs(5), entered_rx)
            .await
            .unwrap()
            .unwrap();
        worker.abort();
        assert!(worker.await.unwrap_err().is_cancelled());
        assert!(crate::server_transition::TransitionGuard::try_acquire(&dirs).is_err());
        assert_eq!(
            std::fs::read(
                dirs.mod_overlay()
                    .join("SPT/user/mods/TestMod/package.json")
            )
            .unwrap(),
            b"old"
        );
        let lock_path = dirs.root.join(".quma-server-transition.lock");
        let observer = tokio::task::spawn_blocking(move || {
            let file = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(lock_path)
                .unwrap();
            file.lock().unwrap();
        });
        release_tx.send(()).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), observer)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            std::fs::read(
                dirs.mod_overlay()
                    .join("SPT/user/mods/TestMod/package.json")
            )
            .unwrap(),
            b"new"
        );
        assert_eq!(db.lock().get_mod(id).unwrap().unwrap().version, "1");
        assert_eq!(
            db.lock().list_pending_updates().unwrap().len(),
            1,
            "cancelled commit remains recoverable"
        );
        assert!(
            svm.try_write().is_some(),
            "refresh can run outside SVM write ownership"
        );
        let guard = crate::server_transition::acquire(&dirs).await.unwrap();
        let recovery_prepared = crate::server_transition::prepare_update(
            guard,
            &recovery_config,
            &dirs,
            None,
            Some(svm.clone()),
        )
        .await
        .unwrap();
        recover_pending_updates(&recovery_prepared, &db.lock(), &dirs).unwrap();
        assert!(db.lock().list_pending_updates().unwrap().is_empty());
        assert_eq!(db.lock().get_mod(id).unwrap().unwrap().version, "2");
    }

    #[tokio::test]
    async fn cancelled_owned_update_stops_after_successful_swap_before_commit() {
        let root = setup_spt_dir();
        let dirs = QumaDirs::from_legacy(root.path().into());
        let config = Config {
            server_port: Some(1),
            ..Config::default()
        };
        let db = Database::open(&dirs.db_path()).unwrap();
        let old = create_test_zip(&[("SPT/user/mods/TestMod/package.json", b"old")]);
        let id = install_mod_from_archive_async(&InstallRequest {
            db: &db,
            dirs: &dirs,
            config: &config,
            forge_mod_id: Some(100),
            version_id: Some(200),
            name: "TestMod",
            slug: None,
            version: "1",
            archive_path: old.path(),
            source: ModSource::Forge,
            source_url: None,
            guid: None,
        })
        .await
        .unwrap();
        let new = create_test_zip(&[("SPT/user/mods/TestMod/package.json", b"new")]);
        let stage = owned_staging_tempdir(&dirs).unwrap();
        let extracted = crate::spt::mods::extract_mod_for_layout(
            new.path(),
            stage.path(),
            crate::spt::layout::detect_layout(&dirs.spt_server).unwrap(),
        )
        .unwrap();
        let guard = crate::server_transition::acquire(&dirs).await.unwrap();
        let prepared = crate::server_transition::prepare_update(guard, &config, &dirs, None, None)
            .await
            .unwrap();
        let shared_db = Arc::new(parking_lot::Mutex::new(db));
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (returned_tx, returned_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let waiter = tokio::spawn(apply_mod_update_owned_stage_with_swap(
            prepared,
            shared_db,
            dirs.clone(),
            config.clone(),
            stage,
            extracted,
            id,
            201,
            "2".into(),
            move |staging, destination, files| {
                entered_tx.send("entered").unwrap();
                release_rx
                    .recv_timeout(std::time::Duration::from_secs(5))
                    .unwrap();
                move_staged_files(staging, destination, files)?;
                returned_tx.send("returned").unwrap();
                Ok(())
            },
        ));
        assert_eq!(
            tokio::time::timeout(std::time::Duration::from_secs(5), entered_rx)
                .await
                .unwrap()
                .unwrap(),
            "entered"
        );
        waiter.abort();
        assert!(waiter.await.unwrap_err().is_cancelled());
        let lock_path = dirs.root.join(".quma-server-transition.lock");
        let observer = tokio::task::spawn_blocking(move || {
            let file = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(lock_path)
                .unwrap();
            file.lock().unwrap();
        });
        release_tx.send(()).unwrap();
        assert_eq!(
            tokio::time::timeout(std::time::Duration::from_secs(5), returned_rx)
                .await
                .unwrap()
                .unwrap(),
            "returned"
        );
        tokio::time::timeout(std::time::Duration::from_secs(5), observer)
            .await
            .unwrap()
            .unwrap();

        assert_eq!(
            std::fs::read(
                dirs.mod_overlay()
                    .join("SPT/user/mods/TestMod/package.json")
            )
            .unwrap(),
            b"new"
        );
        let reopened = Database::open(&dirs.db_path()).unwrap();
        assert_eq!(reopened.get_mod(id).unwrap().unwrap().version, "1");
        let pending = reopened.list_pending_updates().unwrap();
        assert_eq!(pending.len(), 1);
        let active = reopened.headless_publication().unwrap().active.unwrap();
        assert_eq!(pending[0].publication_id.as_deref(), Some(active.as_str()));
        assert_eq!(
            reopened.publication_intent(&active).unwrap().unwrap().phase,
            "active"
        );

        let guard = crate::server_transition::acquire(&dirs).await.unwrap();
        let recovery = crate::server_transition::prepare_update(guard, &config, &dirs, None, None)
            .await
            .unwrap();
        recover_pending_updates(&recovery, &reopened, &dirs).unwrap();
        assert!(reopened.list_pending_updates().unwrap().is_empty());
        assert_eq!(reopened.get_mod(id).unwrap().unwrap().version, "2");
    }

    #[tokio::test]
    async fn cancelled_update_waiter_does_not_drop_stage_before_blocking_worker_finishes() {
        let root = setup_spt_dir();
        let dirs = QumaDirs::from_legacy(root.path().into());
        let config = Config {
            server_port: Some(1),
            ..Config::default()
        };
        let db = Database::open(&dirs.db_path()).unwrap();
        let old = create_test_zip(&[("SPT/user/mods/TestMod/package.json", b"old")]);
        let id = install_mod_from_archive_async(&InstallRequest {
            db: &db,
            dirs: &dirs,
            config: &config,
            forge_mod_id: Some(100),
            version_id: Some(200),
            name: "TestMod",
            slug: None,
            version: "1",
            archive_path: old.path(),
            source: ModSource::Forge,
            source_url: None,
            guid: None,
        })
        .await
        .unwrap();
        let new = create_test_zip(&[("SPT/user/mods/TestMod/package.json", b"new")]);
        let stage = owned_staging_tempdir(&dirs).unwrap();
        let extracted = crate::spt::mods::extract_mod_for_layout(
            new.path(),
            stage.path(),
            crate::spt::layout::detect_layout(&dirs.spt_server).unwrap(),
        )
        .unwrap();
        let guard = crate::server_transition::acquire(&dirs).await.unwrap();
        let prepared = crate::server_transition::prepare_update(guard, &config, &dirs, None, None)
            .await
            .unwrap();
        let shared_db = Arc::new(parking_lot::Mutex::new(db));
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (completed_tx, completed_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let worker = tokio::spawn(apply_mod_update_owned_stage_with_swap(
            prepared,
            shared_db.clone(),
            dirs.clone(),
            config.clone(),
            stage,
            extracted,
            id,
            201,
            "2".into(),
            move |staging, destination, files| {
                entered_tx.send(()).unwrap();
                release_rx
                    .recv_timeout(std::time::Duration::from_secs(5))
                    .unwrap();
                let result = move_staged_files(staging, destination, files);
                completed_tx.send(result.is_ok()).unwrap();
                result.and_then(|_| anyhow::bail!("injected failure after stage swap"))
            },
        ));
        tokio::time::timeout(std::time::Duration::from_secs(5), entered_rx)
            .await
            .unwrap()
            .unwrap();
        worker.abort();
        assert!(worker.await.unwrap_err().is_cancelled());
        let lock_path = dirs.root.join(".quma-server-transition.lock");
        let observer = tokio::task::spawn_blocking(move || {
            let file = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(lock_path)
                .unwrap();
            file.lock().unwrap();
        });
        release_tx.send(()).unwrap();
        assert!(
            tokio::time::timeout(std::time::Duration::from_secs(5), completed_rx)
                .await
                .unwrap()
                .unwrap()
        );
        tokio::time::timeout(std::time::Duration::from_secs(5), observer)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            std::fs::read(
                dirs.mod_overlay()
                    .join("SPT/user/mods/TestMod/package.json")
            )
            .unwrap(),
            b"new"
        );
        let reopened = Database::open(&dirs.db_path()).unwrap();
        assert_eq!(reopened.list_pending_updates().unwrap().len(), 1);
        let guard = crate::server_transition::acquire(&dirs).await.unwrap();
        let recovery = crate::server_transition::prepare_update(guard, &config, &dirs, None, None)
            .await
            .unwrap();
        recover_pending_updates(&recovery, &reopened, &dirs).unwrap();
        assert!(reopened.list_pending_updates().unwrap().is_empty());
        assert_eq!(reopened.get_mod(id).unwrap().unwrap().version, "2");
    }

    #[tokio::test]
    async fn async_update_publication_bulk_phase_releases_shared_db_mutex() {
        let root = setup_spt_dir();
        let dirs = QumaDirs::from_legacy(root.path().into());
        let config = Config {
            server_port: Some(1),
            ..Config::default()
        };
        let db = Database::open(&dirs.db_path()).unwrap();
        let old = create_test_zip(&[("SPT/user/mods/TestMod/package.json", b"old")]);
        let id = install_mod_from_archive_async(&InstallRequest {
            db: &db,
            dirs: &dirs,
            config: &config,
            forge_mod_id: Some(100),
            version_id: Some(200),
            name: "TestMod",
            slug: None,
            version: "1",
            archive_path: old.path(),
            source: ModSource::Forge,
            source_url: None,
            guid: None,
        })
        .await
        .unwrap();
        let new = create_test_zip(&[("SPT/user/mods/TestMod/package.json", b"new")]);
        let stage = owned_staging_tempdir(&dirs).unwrap();
        let extracted = crate::spt::mods::extract_mod_for_layout(
            new.path(),
            stage.path(),
            crate::spt::layout::detect_layout(&dirs.spt_server).unwrap(),
        )
        .unwrap();
        let guard = crate::server_transition::acquire(&dirs).await.unwrap();
        let prepared = crate::server_transition::prepare_update(guard, &config, &dirs, None, None)
            .await
            .unwrap();
        let shared_db = Arc::new(parking_lot::Mutex::new(db));
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        install_test_bulk_pause(&dirs.root, "auto-backup", entered_tx, release_rx);
        let worker = tokio::spawn(apply_mod_update_owned_stage(
            prepared,
            shared_db.clone(),
            dirs.clone(),
            config,
            stage,
            extracted,
            id,
            201,
            "2".into(),
        ));
        tokio::task::spawn_blocking(move || {
            entered_rx
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap();
        })
        .await
        .unwrap();
        assert!(
            shared_db.try_lock().is_some(),
            "publication bulk work must not hold the shared DB mutex"
        );
        release_tx.send(()).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), worker)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }

    #[test]
    fn update_uses_staging_so_failure_preserves_old_files() {
        let spt_dir = setup_spt_dir();
        let dirs = QumaDirs::from_legacy(spt_dir.path().to_path_buf());
        let db = Database::open_in_memory().unwrap();

        // Install v1
        let zip_v1 = create_test_zip(&[("SPT/user/mods/TestMod/package.json", b"{\"v\":\"1\"}")]);
        let db_id = install_mod_from_archive(&InstallRequest {
            db: &db,
            dirs: &dirs,
            config: &Config::default(),
            forge_mod_id: Some(100),
            version_id: Some(200),
            name: "TestMod",
            slug: None,
            version: "1.0.0",
            archive_path: zip_v1.path(),
            source: ModSource::Forge,
            source_url: None,
            guid: None,
        })
        .unwrap();

        // Update to v2
        let zip_v2 = create_test_zip(&[
            ("SPT/user/mods/TestMod/package.json", b"{\"v\":\"2\"}"),
            ("SPT/user/mods/TestMod/new_file.ts", b"new"),
        ]);
        update_mod_from_archive(
            &crate::server_transition::test_prepared(&dirs),
            &db,
            &dirs,
            &Config::default(),
            db_id,
            Some(300),
            "2.0.0",
            zip_v2.path(),
            None,
        )
        .unwrap();

        let updated = db.get_mod(db_id).unwrap().unwrap();
        assert_eq!(updated.version, "2.0.0");
        assert!(matches!(
            db.headless_publication().unwrap().fence,
            Some(crate::headless::publication::BootFence::Stopped)
        ));

        let files = db.get_files_for_mod(db_id).unwrap();
        assert_eq!(files.len(), 2);

        let content =
            std::fs::read_to_string(spt_dir.path().join("SPT/user/mods/TestMod/package.json"))
                .unwrap();
        assert!(content.contains("\"v\":\"2\""));
    }

    #[test]
    fn update_missing_mod_version_inputs_refuse_before_effects() {
        let spt_dir = setup_spt_dir();
        let dirs = QumaDirs::from_legacy(spt_dir.path().to_path_buf());
        let db = Database::open_in_memory().unwrap();
        let old_zip = create_test_zip(&[("SPT/user/mods/TestMod/old.json", b"old")]);
        let id = install_mod_from_archive(&InstallRequest {
            db: &db,
            dirs: &dirs,
            config: &Config::default(),
            forge_mod_id: Some(100),
            version_id: Some(200),
            name: "TestMod",
            slug: None,
            version: "1.0",
            archive_path: old_zip.path(),
            source: ModSource::Forge,
            source_url: None,
            guid: None,
        })
        .unwrap();
        let old_path = dirs.mod_overlay().join("SPT/user/mods/TestMod/old.json");
        std::fs::create_dir_all(old_path.parent().unwrap()).unwrap();
        std::fs::write(&old_path, b"old").unwrap();
        let new_zip = create_test_zip(&[("SPT/user/mods/TestMod/new.json", b"new")]);
        let result = update_mod_from_archive(
            &crate::server_transition::test_prepared(&dirs),
            &db,
            &dirs,
            &Config::default(),
            id,
            None,
            "2.0",
            new_zip.path(),
            None,
        );
        assert!(result.is_err());
        let old_path = dirs.mod_overlay().join("SPT/user/mods/TestMod/old.json");
        let new_path = dirs.mod_overlay().join("SPT/user/mods/TestMod/new.json");
        assert_eq!(std::fs::read(&old_path).ok().as_deref(), Some(&b"old"[..]));
        assert!(!new_path.exists());
        assert_eq!(db.get_mod(id).unwrap().unwrap().version, "1.0");
        assert!(db.list_pending_updates().unwrap().is_empty());
        assert!(db.headless_publication().unwrap().active.is_none());
    }

    #[test]
    fn update_removes_stale_overwrites_shared_adds_new() {
        let spt_dir = setup_spt_dir();
        let dirs = QumaDirs::from_legacy(spt_dir.path().to_path_buf());
        let db = Database::open_in_memory().unwrap();

        // Install v1 with files: old_only.ts (will be stale) and shared.json (will be overwritten)
        let zip_v1 = create_test_zip(&[
            ("SPT/user/mods/TestMod/old_only.ts", b"old content"),
            ("SPT/user/mods/TestMod/shared.json", b"{\"v\":\"1\"}"),
        ]);
        let db_id = install_mod_from_archive(&InstallRequest {
            db: &db,
            dirs: &dirs,
            config: &Config::default(),
            forge_mod_id: Some(100),
            version_id: Some(200),
            name: "TestMod",
            slug: None,
            version: "1.0.0",
            archive_path: zip_v1.path(),
            source: ModSource::Forge,
            source_url: None,
            guid: None,
        })
        .unwrap();

        // Verify v1 files exist
        assert!(spt_dir
            .path()
            .join("SPT/user/mods/TestMod/old_only.ts")
            .exists());
        assert!(spt_dir
            .path()
            .join("SPT/user/mods/TestMod/shared.json")
            .exists());

        // Update to v2 with files: shared.json (overwritten) and new_only.ts (new)
        let zip_v2 = create_test_zip(&[
            ("SPT/user/mods/TestMod/shared.json", b"{\"v\":\"2\"}"),
            ("SPT/user/mods/TestMod/new_only.ts", b"new content"),
        ]);
        update_mod_from_archive(
            &crate::server_transition::test_prepared(&dirs),
            &db,
            &dirs,
            &Config::default(),
            db_id,
            Some(300),
            "2.0.0",
            zip_v2.path(),
            None,
        )
        .unwrap();

        // Stale file (old_only.ts) should be gone
        assert!(
            !spt_dir
                .path()
                .join("SPT/user/mods/TestMod/old_only.ts")
                .exists(),
            "stale file should be deleted"
        );

        // Shared file should have new content
        let shared =
            std::fs::read_to_string(spt_dir.path().join("SPT/user/mods/TestMod/shared.json"))
                .unwrap();
        assert!(
            shared.contains("\"v\":\"2\""),
            "shared file should be overwritten with new content"
        );

        // New file should exist
        assert!(
            spt_dir
                .path()
                .join("SPT/user/mods/TestMod/new_only.ts")
                .exists(),
            "new file should be created"
        );

        // DB should track exactly the new files
        let files = db.get_files_for_mod(db_id).unwrap();
        assert_eq!(files.len(), 2);
        let paths: Vec<&str> = files.iter().map(|f| f.file_path.as_str()).collect();
        assert!(paths.contains(&"SPT/user/mods/TestMod/shared.json"));
        assert!(paths.contains(&"SPT/user/mods/TestMod/new_only.ts"));
    }

    #[test]
    fn remove_deletes_files_and_db_records() {
        let spt_dir = setup_spt_dir();
        let dirs = QumaDirs::from_legacy(spt_dir.path().to_path_buf());
        let db = Database::open_in_memory().unwrap();

        let zip = create_test_zip(&[("SPT/user/mods/TestMod/package.json", b"{}")]);
        let db_id = install_mod_from_archive(&InstallRequest {
            db: &db,
            dirs: &dirs,
            config: &Config::default(),
            forge_mod_id: Some(100),
            version_id: Some(200),
            name: "TestMod",
            slug: None,
            version: "1.0.0",
            archive_path: zip.path(),
            source: ModSource::Forge,
            source_url: None,
            guid: None,
        })
        .unwrap();

        assert!(spt_dir
            .path()
            .join("SPT/user/mods/TestMod/package.json")
            .exists());

        let prepared = test_prepared(&dirs);
        remove_mod_by_id(&prepared, &db, &dirs, &Config::default(), db_id).unwrap();

        assert!(!spt_dir
            .path()
            .join("SPT/user/mods/TestMod/package.json")
            .exists());
        assert!(db.get_mod(db_id).unwrap().is_none());
    }

    #[test]
    fn find_top_level_mod_dirs_extracts_correctly() {
        let paths = vec![
            "SPT/user/mods/TestMod/package.json".to_string(),
            "SPT/user/mods/TestMod/src/mod.ts".to_string(),
            "BepInEx/plugins/PluginDir/plugin.dll".to_string(),
            "BepInEx/plugins/loose.dll".to_string(),
        ];
        let dirs = find_top_level_mod_dirs(&paths);
        assert_eq!(dirs.len(), 2);
        assert!(dirs.contains(&"SPT/user/mods/TestMod".to_string()));
        assert!(dirs.contains(&"BepInEx/plugins/PluginDir".to_string()));
        // loose.dll should NOT be a top-level dir
    }

    #[test]
    fn find_loose_files_identifies_non_dir_files() {
        let paths = vec![
            "SPT/user/mods/TestMod/package.json".to_string(),
            "BepInEx/plugins/loose.dll".to_string(),
        ];
        let top_dirs = vec!["SPT/user/mods/TestMod".to_string()];
        let loose = find_loose_files(&paths, &top_dirs);
        assert_eq!(loose, vec!["BepInEx/plugins/loose.dll"]);
    }

    #[test]
    fn disabled_dir_path() {
        let dirs = QumaDirs::from_legacy(PathBuf::from("/spt"));
        assert_eq!(
            dirs.disabled_dir(),
            PathBuf::from("/spt/quartermaster/disabled")
        );
    }

    #[test]
    fn filter_shared_dirs_detects_overlap() {
        let db = Database::open_in_memory().unwrap();

        // Mod A owns BepInEx/plugins/SharedDir/a.dll
        let mod_a = db
            .insert_mod(
                Some(100),
                Some(200),
                "ModA",
                None,
                "1.0.0",
                "forge",
                None,
                None,
            )
            .unwrap();
        db.insert_file(
            mod_a,
            "BepInEx/plugins/SharedDir/a.dll",
            Some("aaa"),
            Some(100),
        )
        .unwrap();

        // Mod B also has files under BepInEx/plugins/SharedDir/
        let mod_b = db
            .insert_mod(
                Some(101),
                Some(201),
                "ModB",
                None,
                "1.0.0",
                "forge",
                None,
                None,
            )
            .unwrap();
        db.insert_file(
            mod_b,
            "BepInEx/plugins/SharedDir/b.dll",
            Some("bbb"),
            Some(100),
        )
        .unwrap();

        let top_dirs = vec!["BepInEx/plugins/SharedDir".to_string()];
        let (exclusive, shared) = filter_shared_dirs(&db, mod_a, &top_dirs);
        assert!(exclusive.is_empty());
        assert_eq!(shared, vec!["BepInEx/plugins/SharedDir"]);
    }

    #[test]
    fn filter_shared_dirs_exclusive_when_no_overlap() {
        let db = Database::open_in_memory().unwrap();

        let mod_a = db
            .insert_mod(
                Some(100),
                Some(200),
                "ModA",
                None,
                "1.0.0",
                "forge",
                None,
                None,
            )
            .unwrap();
        db.insert_file(
            mod_a,
            "SPT/user/mods/ModA/package.json",
            Some("aaa"),
            Some(100),
        )
        .unwrap();

        let mod_b = db
            .insert_mod(
                Some(101),
                Some(201),
                "ModB",
                None,
                "1.0.0",
                "forge",
                None,
                None,
            )
            .unwrap();
        db.insert_file(
            mod_b,
            "SPT/user/mods/ModB/package.json",
            Some("bbb"),
            Some(100),
        )
        .unwrap();

        let top_dirs = vec!["SPT/user/mods/ModA".to_string()];
        let (exclusive, shared) = filter_shared_dirs(&db, mod_a, &top_dirs);
        assert_eq!(exclusive, vec!["SPT/user/mods/ModA"]);
        assert!(shared.is_empty());
    }

    #[test]
    fn disable_and_enable_mod_moves_to_stash() {
        let spt_dir = setup_spt_dir();
        let dirs = QumaDirs::from_legacy(spt_dir.path().to_path_buf());
        let db = Database::open_in_memory().unwrap();
        let zip = create_test_zip(&[
            ("SPT/user/mods/TestMod/package.json", b"{\"name\":\"test\"}"),
            ("SPT/user/mods/TestMod/src/mod.ts", b"export class Mod {}"),
        ]);

        let db_id = install_mod_from_archive(&InstallRequest {
            db: &db,
            dirs: &dirs,
            config: &Config::default(),
            forge_mod_id: Some(100),
            version_id: Some(200),
            name: "TestMod",
            slug: None,
            version: "1.0.0",
            archive_path: zip.path(),
            source: ModSource::Forge,
            source_url: None,
            guid: None,
        })
        .unwrap();

        assert!(spt_dir
            .path()
            .join("SPT/user/mods/TestMod/package.json")
            .exists());
        assert!(!db.get_mod(db_id).unwrap().unwrap().disabled);

        // Disable
        let prepared = test_prepared(&dirs);
        disable_mod(&prepared, &db, &dirs, &Config::default(), db_id).unwrap();

        // Files moved to stash
        assert!(!spt_dir.path().join("SPT/user/mods/TestMod").exists());
        assert!(spt_dir
            .path()
            .join("quartermaster/disabled/SPT/user/mods/TestMod/package.json")
            .exists());
        assert!(spt_dir
            .path()
            .join("quartermaster/disabled/SPT/user/mods/TestMod/src/mod.ts")
            .exists());

        // DB flag set, but file paths unchanged (canonical)
        let m = db.get_mod(db_id).unwrap().unwrap();
        assert!(m.disabled);
        let files = db.get_files_for_mod(db_id).unwrap();
        assert!(files.iter().all(|f| !f.file_path.contains("quartermaster")));
        assert!(files.iter().all(|f| !f.file_path.contains(".disabled")));

        // Enable with the same held preparation used for disable.
        enable_mod(&prepared, &db, &dirs, &Config::default(), db_id).unwrap();

        // Files restored to canonical location
        assert!(spt_dir
            .path()
            .join("SPT/user/mods/TestMod/package.json")
            .exists());
        assert!(!spt_dir
            .path()
            .join("quartermaster/disabled/SPT/user/mods/TestMod")
            .exists());

        let m = db.get_mod(db_id).unwrap().unwrap();
        assert!(!m.disabled);
    }

    #[test]
    fn disable_mod_handles_loose_files() {
        let spt_dir = setup_spt_dir();
        let dirs = QumaDirs::from_legacy(spt_dir.path().to_path_buf());
        let db = Database::open_in_memory().unwrap();
        let zip = create_test_zip(&[("BepInEx/plugins/loose.dll", b"dll content")]);

        let db_id = install_mod_from_archive(&InstallRequest {
            db: &db,
            dirs: &dirs,
            config: &Config::default(),
            forge_mod_id: Some(100),
            version_id: Some(200),
            name: "LooseMod",
            slug: None,
            version: "1.0.0",
            archive_path: zip.path(),
            source: ModSource::Forge,
            source_url: None,
            guid: None,
        })
        .unwrap();

        assert!(spt_dir.path().join("BepInEx/plugins/loose.dll").exists());

        let prepared = test_prepared(&dirs);
        disable_mod(&prepared, &db, &dirs, &Config::default(), db_id).unwrap();

        assert!(!spt_dir.path().join("BepInEx/plugins/loose.dll").exists());
        assert!(spt_dir
            .path()
            .join("quartermaster/disabled/BepInEx/plugins/loose.dll")
            .exists());

        // DB paths stay canonical
        let files = db.get_files_for_mod(db_id).unwrap();
        assert_eq!(files[0].file_path, "BepInEx/plugins/loose.dll");

        enable_mod(&prepared, &db, &dirs, &Config::default(), db_id).unwrap();

        assert!(spt_dir.path().join("BepInEx/plugins/loose.dll").exists());
        assert!(!spt_dir
            .path()
            .join("quartermaster/disabled/BepInEx/plugins/loose.dll")
            .exists());
    }

    #[test]
    fn disable_already_disabled_mod_errors() {
        let spt_dir = setup_spt_dir();
        let dirs = QumaDirs::from_legacy(spt_dir.path().to_path_buf());
        let db = Database::open_in_memory().unwrap();
        let zip = create_test_zip(&[("SPT/user/mods/TestMod/package.json", b"{}")]);

        let db_id = install_mod_from_archive(&InstallRequest {
            db: &db,
            dirs: &dirs,
            config: &Config::default(),
            forge_mod_id: Some(100),
            version_id: Some(200),
            name: "TestMod",
            slug: None,
            version: "1.0.0",
            archive_path: zip.path(),
            source: ModSource::Forge,
            source_url: None,
            guid: None,
        })
        .unwrap();

        let prepared = test_prepared(&dirs);
        disable_mod(&prepared, &db, &dirs, &Config::default(), db_id).unwrap();
        let result = disable_mod(&prepared, &db, &dirs, &Config::default(), db_id);
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("already disabled"));
    }

    #[test]
    fn disable_mod_shared_dir_moves_only_own_files() {
        let spt_dir = setup_spt_dir();
        let dirs = QumaDirs::from_legacy(spt_dir.path().to_path_buf());
        let db = Database::open_in_memory().unwrap();

        // Install mod A with files under BepInEx/plugins/SharedDir/
        let zip_a = create_test_zip(&[("BepInEx/plugins/SharedDir/a.dll", b"mod a")]);
        let id_a = install_mod_from_archive(&InstallRequest {
            db: &db,
            dirs: &dirs,
            config: &Config::default(),
            forge_mod_id: Some(100),
            version_id: Some(200),
            name: "ModA",
            slug: None,
            version: "1.0.0",
            archive_path: zip_a.path(),
            source: ModSource::Forge,
            source_url: None,
            guid: None,
        })
        .unwrap();

        // Install mod B with files under the same directory
        let zip_b = create_test_zip(&[("BepInEx/plugins/SharedDir/b.dll", b"mod b")]);
        let _id_b = install_mod_from_archive(&InstallRequest {
            db: &db,
            dirs: &dirs,
            config: &Config::default(),
            forge_mod_id: Some(101),
            version_id: Some(201),
            name: "ModB",
            slug: None,
            version: "1.0.0",
            archive_path: zip_b.path(),
            source: ModSource::Forge,
            source_url: None,
            guid: None,
        })
        .unwrap();

        // Disable mod A — should not move mod B's file
        disable_mod(&test_prepared(&dirs), &db, &dirs, &Config::default(), id_a).unwrap();

        // Mod A's file in stash
        assert!(spt_dir
            .path()
            .join("quartermaster/disabled/BepInEx/plugins/SharedDir/a.dll")
            .exists());
        // Mod B's file still at canonical location
        assert!(spt_dir
            .path()
            .join("BepInEx/plugins/SharedDir/b.dll")
            .exists());
    }

    // ── Recovery tests ───────────────────────────────────────────────

    /// Helper: compute the hash the same way the extraction code does.
    fn hash_content(data: &[u8]) -> String {
        crate::spt::mods::compute_hash_public(data)
    }

    #[test]
    fn recover_completes_update_when_new_files_exist() {
        let spt_dir = setup_spt_dir();
        let dirs = QumaDirs::from_legacy(spt_dir.path().to_path_buf());
        let db = Database::open_in_memory().unwrap();

        // Install v1
        let zip_v1 = create_test_zip(&[("SPT/user/mods/TestMod/package.json", b"{\"v\":\"1\"}")]);
        let db_id = install_mod_from_archive(&InstallRequest {
            db: &db,
            dirs: &dirs,
            config: &Config::default(),
            forge_mod_id: Some(100),
            version_id: Some(200),
            name: "TestMod",
            slug: None,
            version: "1.0.0",
            archive_path: zip_v1.path(),
            source: ModSource::Forge,
            source_url: None,
            guid: None,
        })
        .unwrap();

        // Simulate: filesystem has v2 files, but DB still says v1
        let v2_content = b"{\"v\":\"2\"}";
        std::fs::write(
            spt_dir.path().join("SPT/user/mods/TestMod/package.json"),
            v2_content,
        )
        .unwrap();

        let new_files = vec![ExtractedFile {
            path: "SPT/user/mods/TestMod/package.json".to_string(),
            hash: hash_content(v2_content),
            size: v2_content.len() as u64,
        }];
        let old_paths = vec!["SPT/user/mods/TestMod/package.json".to_string()];

        db.insert_pending_update(
            db_id,
            300,
            "2.0.0",
            &serde_json::to_string(&new_files).unwrap(),
            &serde_json::to_string(&old_paths).unwrap(),
        )
        .unwrap();

        // Run recovery
        let prepared = crate::server_transition::test_prepared(&dirs);
        recover_pending_updates(&prepared, &db, &dirs).unwrap();

        // DB should now reflect v2
        let m = db.get_mod(db_id).unwrap().unwrap();
        assert_eq!(m.version, "2.0.0");
        assert_eq!(m.forge_version_id, Some(300));

        // Pending marker should be cleared
        assert!(db.list_pending_updates().unwrap().is_empty());

        // Files in DB should match new version
        let files = db.get_files_for_mod(db_id).unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(
            files[0].file_hash.as_deref(),
            Some(hash_content(v2_content).as_str())
        );
    }

    #[test]
    fn pending_recovery_reopens_database_and_completes_only_exact_target_bytes() {
        let spt_dir = setup_spt_dir();
        let dirs = QumaDirs::from_legacy(spt_dir.path().to_path_buf());
        let path = "SPT/user/mods/Reopen/package.json";
        let target = dirs.mod_overlay().join(path);
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        std::fs::write(&target, b"new").unwrap();
        let mod_id;
        {
            let db = Database::open(&dirs.db_path()).unwrap();
            mod_id = db
                .insert_mod(
                    Some(777),
                    Some(200),
                    "Reopen",
                    None,
                    "1",
                    "forge",
                    None,
                    None,
                )
                .unwrap();
            db.insert_file(mod_id, path, Some(&hash_content(b"old")), Some(3))
                .unwrap();
            let target_file = ExtractedFile {
                path: path.into(),
                hash: hash_content(b"new"),
                size: 3,
            };
            db.insert_pending_update(
                mod_id,
                300,
                "2",
                &serde_json::to_string(&[target_file]).unwrap(),
                &serde_json::to_string(&[path]).unwrap(),
            )
            .unwrap();
        }
        let db = Database::open(&dirs.db_path()).unwrap();
        let prepared = crate::server_transition::test_prepared(&dirs);

        recover_pending_updates(&prepared, &db, &dirs).unwrap();

        assert_eq!(db.get_mod(mod_id).unwrap().unwrap().version, "2");
        assert!(db.list_pending_updates().unwrap().is_empty());
        assert_eq!(std::fs::read(target).unwrap(), b"new");
    }

    #[test]
    fn recover_clears_marker_when_no_new_files() {
        let spt_dir = setup_spt_dir();
        let dirs = QumaDirs::from_legacy(spt_dir.path().to_path_buf());
        let db = Database::open_in_memory().unwrap();

        // Install v1
        let zip_v1 = create_test_zip(&[("SPT/user/mods/TestMod/package.json", b"{\"v\":\"1\"}")]);
        let db_id = install_mod_from_archive(&InstallRequest {
            db: &db,
            dirs: &dirs,
            config: &Config::default(),
            forge_mod_id: Some(100),
            version_id: Some(200),
            name: "TestMod",
            slug: None,
            version: "1.0.0",
            archive_path: zip_v1.path(),
            source: ModSource::Forge,
            source_url: None,
            guid: None,
        })
        .unwrap();

        // Simulate: pending marker exists, but filesystem still has v1 (swap never happened)
        let new_files = vec![ExtractedFile {
            path: "SPT/user/mods/TestMod/new_file.ts".to_string(),
            hash: hash_content(b"new"),
            size: 3,
        }];
        let old_paths = vec!["SPT/user/mods/TestMod/package.json".to_string()];

        db.insert_pending_update(
            db_id,
            300,
            "2.0.0",
            &serde_json::to_string(&new_files).unwrap(),
            &serde_json::to_string(&old_paths).unwrap(),
        )
        .unwrap();

        // Run recovery
        let prepared = crate::server_transition::test_prepared(&dirs);
        recover_pending_updates(&prepared, &db, &dirs).unwrap();

        // DB should still say v1
        let m = db.get_mod(db_id).unwrap().unwrap();
        assert_eq!(m.version, "1.0.0");

        // Pending marker should be cleared
        assert!(db.list_pending_updates().unwrap().is_empty());
    }

    #[test]
    fn recover_handles_orphaned_pending_update() {
        let spt_dir = setup_spt_dir();
        let dirs = QumaDirs::from_legacy(spt_dir.path().to_path_buf());
        let db = Database::open_in_memory().unwrap();

        // Insert a pending update for a mod that doesn't exist (id=999)
        db.insert_pending_update(999, 300, "2.0.0", "[]", "[]")
            .unwrap();

        // Recovery must refuse an orphan marker rather than deleting durable evidence.
        let prepared = crate::server_transition::test_prepared(&dirs);
        assert!(recover_pending_updates(&prepared, &db, &dirs).is_err());
        assert_eq!(db.list_pending_updates().unwrap().len(), 1);
    }

    #[test]
    fn recover_rolls_back_partial_copy() {
        let spt_dir = setup_spt_dir();
        let dirs = QumaDirs::from_legacy(spt_dir.path().to_path_buf());
        let db = Database::open_in_memory().unwrap();

        // Install v1
        let zip_v1 = create_test_zip(&[("SPT/user/mods/TestMod/package.json", b"{\"v\":\"1\"}")]);
        let db_id = install_mod_from_archive(&InstallRequest {
            db: &db,
            dirs: &dirs,
            config: &Config::default(),
            forge_mod_id: Some(100),
            version_id: Some(200),
            name: "TestMod",
            slug: None,
            version: "1.0.0",
            archive_path: zip_v1.path(),
            source: ModSource::Forge,
            source_url: None,
            guid: None,
        })
        .unwrap();

        // Simulate partial copy: one new file exists, another doesn't
        let file_a_content = b"new_a";
        let new_file_a_path = "SPT/user/mods/TestMod/new_a.ts";
        std::fs::write(spt_dir.path().join(new_file_a_path), file_a_content).unwrap();

        let file_b_content = b"new_b";
        let new_file_b_path = "SPT/user/mods/TestMod/new_b.ts";
        // new_b does NOT exist on disk — simulates crash mid-copy

        let new_files = vec![
            ExtractedFile {
                path: new_file_a_path.to_string(),
                hash: hash_content(file_a_content),
                size: file_a_content.len() as u64,
            },
            ExtractedFile {
                path: new_file_b_path.to_string(),
                hash: hash_content(file_b_content),
                size: file_b_content.len() as u64,
            },
        ];
        let old_paths = vec!["SPT/user/mods/TestMod/package.json".to_string()];

        db.insert_pending_update(
            db_id,
            300,
            "2.0.0",
            &serde_json::to_string(&new_files).unwrap(),
            &serde_json::to_string(&old_paths).unwrap(),
        )
        .unwrap();

        // Recovery must preserve partial bytes and the marker for explicit repair.
        let prepared = crate::server_transition::test_prepared(&dirs);
        assert!(recover_pending_updates(&prepared, &db, &dirs).is_err());
        assert!(spt_dir.path().join(new_file_a_path).exists());
        let m = db.get_mod(db_id).unwrap().unwrap();
        assert_eq!(m.version, "1.0.0");
        assert_eq!(db.list_pending_updates().unwrap().len(), 1);
    }

    #[test]
    fn recovery_refuses_empty_target_even_when_old_bytes_are_unchanged() {
        let spt_dir = setup_spt_dir();
        let dirs = QumaDirs::from_legacy(spt_dir.path().to_path_buf());
        let db = Database::open_in_memory().unwrap();
        let zip = create_test_zip(&[("SPT/user/mods/TestMod/package.json", b"old")]);
        let mod_id = install_mod_from_archive(&InstallRequest {
            db: &db,
            dirs: &dirs,
            config: &Config::default(),
            forge_mod_id: Some(100),
            version_id: Some(200),
            name: "TestMod",
            slug: None,
            version: "1",
            archive_path: zip.path(),
            source: ModSource::Forge,
            source_url: None,
            guid: None,
        })
        .unwrap();
        db.insert_pending_update(mod_id, 300, "2", "[]", "[]")
            .unwrap();
        let before = db.list_pending_updates().unwrap();
        let file_before = db.get_files_for_mod(mod_id).unwrap();
        let old_bytes = std::fs::read(
            dirs.mod_overlay()
                .join("SPT/user/mods/TestMod/package.json"),
        )
        .unwrap();

        let result =
            recover_pending_updates(&crate::server_transition::test_prepared(&dirs), &db, &dirs);

        assert!(result.is_err(), "empty target evidence must be ambiguous");
        assert_eq!(db.list_pending_updates().unwrap().len(), before.len());
        assert_eq!(db.get_mod(mod_id).unwrap().unwrap().version, "1");
        let file_after = db.get_files_for_mod(mod_id).unwrap();
        assert_eq!(file_after.len(), file_before.len());
        assert_eq!(file_after[0].file_path, file_before[0].file_path);
        assert_eq!(file_after[0].file_hash, file_before[0].file_hash);
        assert_eq!(file_after[0].file_size, file_before[0].file_size);
        assert_eq!(
            std::fs::read(
                dirs.mod_overlay()
                    .join("SPT/user/mods/TestMod/package.json")
            )
            .unwrap(),
            old_bytes
        );
    }

    #[tokio::test]
    async fn linked_pending_recovery_resolves_exact_old_state_without_target_effects() {
        let root = setup_spt_dir();
        let dirs = QumaDirs::from_legacy(root.path().into());
        let config = Config {
            server_port: Some(1),
            ..Config::default()
        };
        let db = Database::open_in_memory().unwrap();
        let old = create_test_zip(&[("SPT/user/mods/OldState/package.json", b"old")]);
        let mod_id = install_mod_from_archive_async(&InstallRequest {
            db: &db,
            dirs: &dirs,
            config: &config,
            forge_mod_id: Some(900),
            version_id: Some(901),
            name: "OldState",
            slug: None,
            version: "1",
            archive_path: old.path(),
            source: ModSource::Forge,
            source_url: None,
            guid: None,
        })
        .await
        .unwrap();
        let target = create_test_zip(&[("SPT/user/mods/OldState/package.json", b"new")]);
        let staging = staging_tempdir(&dirs).unwrap();
        let extracted = crate::spt::mods::extract_mod_for_layout(
            target.path(),
            staging.path(),
            crate::spt::layout::detect_layout(&dirs.spt_server).unwrap(),
        )
        .unwrap();
        let guard = crate::server_transition::acquire(&dirs).await.unwrap();
        let prepared = crate::server_transition::prepare_update(guard, &config, &dirs, None, None)
            .await
            .unwrap();
        let db = Arc::new(parking_lot::Mutex::new(db));
        assert!(apply_mod_update_with_swap(
            prepared.clone(),
            db.clone(),
            dirs.clone(),
            config,
            staging.path().into(),
            extracted,
            mod_id,
            902,
            "2".into(),
            |_staging, _root, _files| {
                anyhow::bail!("injected failure before filesystem effect")
            },
        )
        .await
        .is_err());
        let pending = db.lock().list_pending_updates().unwrap();
        assert_eq!(pending.len(), 1);
        let write_id = pending[0].publication_id.clone().unwrap();
        recover_pending_updates(&prepared, &db.lock(), &dirs).unwrap();
        assert!(db.lock().list_pending_updates().unwrap().is_empty());
        assert_eq!(db.lock().get_mod(mod_id).unwrap().unwrap().version, "1");
        assert_eq!(
            std::fs::read(
                dirs.mod_overlay()
                    .join("SPT/user/mods/OldState/package.json")
            )
            .unwrap(),
            b"old"
        );
        crate::headless::publication::recover_write(&dirs, &db, &prepared, &write_id).unwrap();
        assert!(db.lock().headless_publication().unwrap().active.is_none());
        assert_eq!(
            db.lock()
                .conn()
                .query_row("SELECT count(*) FROM headless_retirements", [], |row| row
                    .get::<_, i64>(
                    0
                ))
                .unwrap(),
            0
        );
    }

    #[tokio::test]
    async fn linked_addon_recovery_preserves_exact_constraint_transitions() {
        for (old_constraint, new_constraint) in [
            (None, Some("~1.0")),
            (Some("~1.0"), Some("~2.0")),
            (Some("~1.0"), None),
        ] {
            let root = setup_spt_dir();
            let dirs = QumaDirs::from_legacy(root.path().into());
            let config = Config {
                server_port: Some(1),
                ..Config::default()
            };
            let db = Database::open_in_memory().unwrap();
            let parent_archive =
                create_test_zip(&[("SPT/user/mods/Parent/package.json", b"parent")]);
            let parent = install_mod_from_archive_async(&InstallRequest {
                db: &db,
                dirs: &dirs,
                config: &config,
                forge_mod_id: Some(700),
                version_id: Some(701),
                name: "Parent",
                slug: None,
                version: "1",
                archive_path: parent_archive.path(),
                source: ModSource::Forge,
                source_url: None,
                guid: None,
            })
            .await
            .unwrap();
            let old_archive = create_test_zip(&[("SPT/user/mods/Addon/package.json", b"old")]);
            let addon = install_addon_from_archive_async(&InstallAddonRequest {
                db: &db,
                dirs: &dirs,
                config: &config,
                forge_addon_id: Some(800),
                parent_mod_id: parent,
                version_id: Some(801),
                name: "Addon",
                slug: None,
                version: "1",
                mod_version_constraint: old_constraint,
                archive_path: old_archive.path(),
                source: ModSource::Forge,
                source_url: None,
            })
            .await
            .unwrap();
            let old_paths: Vec<_> = db
                .get_files_for_addon(addon)
                .unwrap()
                .iter()
                .map(|file| file.file_path.clone())
                .collect();
            let new_archive = create_test_zip(&[("SPT/user/mods/Addon/package.json", b"new")]);
            let staging = staging_tempdir(&dirs).unwrap();
            let new_files = crate::spt::mods::extract_mod_for_layout(
                new_archive.path(),
                staging.path(),
                crate::spt::layout::detect_layout(&dirs.spt_server).unwrap(),
            )
            .unwrap();
            let guard = crate::server_transition::acquire(&dirs).await.unwrap();
            let prepared =
                crate::server_transition::prepare_update(guard, &config, &dirs, None, None)
                    .await
                    .unwrap();
            let db = Arc::new(parking_lot::Mutex::new(db));
            let failed = apply_addon_update_with_swap(
                prepared.clone(),
                db.clone(),
                dirs.clone(),
                config.clone(),
                staging.path().into(),
                new_files.clone(),
                addon,
                802,
                "2".into(),
                new_constraint.map(str::to_owned),
                800,
                move |staging, root, files| {
                    move_staged_files(staging, root, files)?;
                    anyhow::bail!("injected termination after addon filesystem effect")
                },
            )
            .await;
            assert!(failed.is_err());
            let pending_id = db.lock().list_pending_updates().unwrap()[0].id;
            let write_id = db.lock().list_pending_updates().unwrap()[0]
                .publication_id
                .clone()
                .unwrap();
            assert_eq!(db.lock().get_addon(addon).unwrap().unwrap().version, "1");
            let marker = db.lock().list_pending_updates().unwrap().remove(0);
            db.lock().delete_pending_update(marker.id).unwrap();
            db.lock()
                .insert_linked_pending_addon_update(
                    "unrelated-write-id",
                    addon,
                    marker.version_id,
                    &marker.version_str,
                    &marker.new_file_paths,
                    &marker.old_file_paths,
                    marker.forge_addon_id.unwrap(),
                )
                .unwrap();
            let active_before = db.lock().headless_publication().unwrap().active;
            assert!(recover_pending_updates(&prepared, &db.lock(), &dirs).is_err());
            assert_eq!(
                db.lock().list_pending_updates().unwrap()[0]
                    .publication_id
                    .as_deref(),
                Some("unrelated-write-id")
            );
            assert_eq!(
                db.lock().headless_publication().unwrap().active,
                active_before
            );
            assert_eq!(db.lock().get_addon(addon).unwrap().unwrap().version, "1");
            assert_eq!(
                std::fs::read(dirs.mod_overlay().join("SPT/user/mods/Addon/package.json")).unwrap(),
                b"new"
            );
            let invalid_id = db.lock().list_pending_updates().unwrap()[0].id;
            db.lock().delete_pending_update(invalid_id).unwrap();
            db.lock()
                .insert_linked_pending_addon_update(
                    &write_id,
                    addon,
                    802,
                    "2",
                    &serde_json::to_string(&new_files).unwrap(),
                    &serde_json::to_string(&old_paths).unwrap(),
                    800,
                )
                .unwrap();

            recover_pending_updates(&prepared, &db.lock(), &dirs).unwrap();

            assert!(
                db.lock().list_pending_updates().unwrap().is_empty(),
                "pending row {pending_id}"
            );
            let recovered = db.lock().get_addon(addon).unwrap().unwrap();
            assert_eq!(recovered.version, "2");
            assert_eq!(recovered.mod_version_constraint.as_deref(), new_constraint);
            crate::headless::publication::recover_write(&dirs, &db, &prepared, &write_id).unwrap();
        }
    }

    #[tokio::test]
    async fn pending_update_subprocess_crash_child() {
        if std::env::var_os("QUMA_PENDING_CRASH_CHILD").is_none() {
            return;
        }
        let root = PathBuf::from(std::env::var_os("QUMA_PENDING_CRASH_ROOT").unwrap());
        let archive = PathBuf::from(std::env::var_os("QUMA_PENDING_CRASH_ARCHIVE").unwrap());
        let id: i64 = std::env::var("QUMA_PENDING_CRASH_MOD_ID")
            .unwrap()
            .parse()
            .unwrap();
        let dirs = QumaDirs::from_root(root);
        let mut config = Config {
            server_port: Some(1),
            ..Config::default()
        };
        config.backup.auto_backup = false;
        let db = Database::open(&dirs.db_path()).unwrap();
        let staging = staging_tempdir(&dirs).unwrap();
        let extracted = crate::spt::mods::extract_mod_for_layout(
            &archive,
            staging.path(),
            crate::spt::layout::detect_layout(&dirs.spt_server).unwrap(),
        )
        .unwrap();
        let guard = crate::server_transition::acquire(&dirs).await.unwrap();
        let prepared = crate::server_transition::prepare_update(guard, &config, &dirs, None, None)
            .await
            .unwrap();
        let staging_path = staging.path().to_path_buf();
        let effect = apply_mod_update_with_swap(
            prepared,
            Arc::new(parking_lot::Mutex::new(db)),
            dirs,
            config,
            staging_path,
            extracted,
            id,
            201,
            "2".into(),
            move |staging, root, files| {
                move_staged_files(staging, root, files)?;
                std::process::exit(86);
            },
        );
        let _ = effect.await;
        panic!("crash child returned without process exit");
    }

    #[tokio::test]
    async fn pending_addon_subprocess_crash_child() {
        if std::env::var_os("QUMA_ADDON_CRASH_CHILD").is_none() {
            return;
        }
        let root = PathBuf::from(std::env::var_os("QUMA_ADDON_CRASH_ROOT").unwrap());
        let archive = PathBuf::from(std::env::var_os("QUMA_ADDON_CRASH_ARCHIVE").unwrap());
        let id: i64 = std::env::var("QUMA_ADDON_CRASH_ID")
            .unwrap()
            .parse()
            .unwrap();
        let dirs = QumaDirs::from_legacy(root);
        let mut config = Config {
            server_port: Some(1),
            ..Config::default()
        };
        config.backup.auto_backup = false;
        let db = Database::open(&dirs.db_path()).unwrap();
        let staging = staging_tempdir(&dirs).unwrap();
        let extracted = crate::spt::mods::extract_mod_for_layout(
            &archive,
            staging.path(),
            crate::spt::layout::detect_layout(&dirs.spt_server).unwrap(),
        )
        .unwrap();
        let guard = crate::server_transition::acquire(&dirs).await.unwrap();
        let prepared = crate::server_transition::prepare_update(guard, &config, &dirs, None, None)
            .await
            .unwrap();
        let staging_path = staging.path().to_path_buf();
        let constraint = match std::env::var("QUMA_ADDON_CRASH_CONSTRAINT")
            .unwrap()
            .as_str()
        {
            "__none__" => None,
            value => Some(value.to_owned()),
        };
        let effect = apply_addon_update_with_swap(
            prepared,
            Arc::new(parking_lot::Mutex::new(db)),
            dirs,
            config,
            staging_path,
            extracted,
            id,
            802,
            "2".into(),
            constraint,
            800,
            move |staging, root, files| {
                move_staged_files(staging, root, files)?;
                std::process::exit(87);
            },
        );
        let _ = effect.await;
        panic!("addon crash child returned without process exit");
    }

    #[tokio::test]
    async fn pending_addon_subprocess_exit_recovers_constraint_transition() {
        let root = setup_spt_dir();
        let dirs = QumaDirs::from_legacy(root.path().into());
        let config = Config {
            server_port: Some(1),
            ..Config::default()
        };
        let db = Database::open(&dirs.db_path()).unwrap();
        let parent_archive = create_test_zip(&[("SPT/user/mods/Parent/package.json", b"parent")]);
        let parent = install_mod_from_archive_async(&InstallRequest {
            db: &db,
            dirs: &dirs,
            config: &config,
            forge_mod_id: Some(700),
            version_id: Some(701),
            name: "Parent",
            slug: None,
            version: "1",
            archive_path: parent_archive.path(),
            source: ModSource::Forge,
            source_url: None,
            guid: None,
        })
        .await
        .unwrap();
        let old = create_test_zip(&[("SPT/user/mods/Addon/package.json", b"old")]);
        let addon = install_addon_from_archive_async(&InstallAddonRequest {
            db: &db,
            dirs: &dirs,
            config: &config,
            forge_addon_id: Some(800),
            parent_mod_id: parent,
            version_id: Some(801),
            name: "Addon",
            slug: None,
            version: "1",
            mod_version_constraint: Some("~1.0"),
            archive_path: old.path(),
            source: ModSource::Forge,
            source_url: None,
        })
        .await
        .unwrap();
        drop(db);
        let new = create_test_zip(&[("SPT/user/mods/Addon/package.json", b"new")]);
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "ops::tests::pending_addon_subprocess_crash_child",
                "--nocapture",
            ])
            .env("QUMA_ADDON_CRASH_CHILD", "1")
            .env("QUMA_ADDON_CRASH_ROOT", root.path())
            .env("QUMA_ADDON_CRASH_ARCHIVE", new.path())
            .env("QUMA_ADDON_CRASH_ID", addon.to_string())
            .env("QUMA_ADDON_CRASH_CONSTRAINT", "__none__")
            .status()
            .unwrap();
        assert_eq!(status.code(), Some(87));
        let db = Database::open(&dirs.db_path()).unwrap();
        let pending = db.list_pending_updates().unwrap();
        assert_eq!(pending.len(), 1);
        let write_id = pending[0].publication_id.clone().unwrap();
        assert_eq!(
            db.headless_publication().unwrap().active.as_deref(),
            Some(write_id.as_str())
        );
        assert_eq!(
            db.get_addon(addon)
                .unwrap()
                .unwrap()
                .mod_version_constraint
                .as_deref(),
            Some("~1.0")
        );
        assert_eq!(
            std::fs::read(dirs.mod_overlay().join("SPT/user/mods/Addon/package.json")).unwrap(),
            b"new"
        );
        let guard = crate::server_transition::acquire(&dirs).await.unwrap();
        let prepared = crate::server_transition::prepare_update(guard, &config, &dirs, None, None)
            .await
            .unwrap();
        recover_pending_updates(&prepared, &db, &dirs).unwrap();
        let recovered = db.get_addon(addon).unwrap().unwrap();
        assert_eq!(recovered.version, "2");
        assert_eq!(recovered.mod_version_constraint, None);
        assert!(db.list_pending_updates().unwrap().is_empty());
        let db = Arc::new(parking_lot::Mutex::new(db));
        crate::headless::publication::recover_write(&dirs, &db, &prepared, &write_id).unwrap();
    }

    #[tokio::test]
    async fn pending_update_subprocess_exit_recovers_linked_new_evidence() {
        let root = tempfile::tempdir().unwrap();
        let dirs = QumaDirs::from_root(root.path().to_path_buf());
        std::fs::create_dir_all(dirs.spt_server.join("SPT/user/mods")).unwrap();
        std::fs::create_dir_all(dirs.spt_server.join("SPT_Data/configs")).unwrap();
        std::fs::write(dirs.spt_server.join("SPT/SPT.Server.deps.json"), b"{}").unwrap();
        std::fs::write(dirs.spt_server.join("SPT_Data/configs/core.json"), b"{}").unwrap();
        let mut config = Config {
            server_port: Some(1),
            ..Config::default()
        };
        config.backup.auto_backup = false;
        let db = Database::open(&dirs.db_path()).unwrap();
        let old = create_test_zip(&[("SPT/user/mods/CrashMod/package.json", b"old")]);
        let id = install_mod_from_archive_async(&InstallRequest {
            db: &db,
            dirs: &dirs,
            config: &config,
            forge_mod_id: Some(800),
            version_id: Some(200),
            name: "CrashMod",
            slug: None,
            version: "1",
            archive_path: old.path(),
            source: ModSource::Forge,
            source_url: None,
            guid: None,
        })
        .await
        .unwrap();
        drop(db);
        let new = create_test_zip(&[("SPT/user/mods/CrashMod/package.json", b"new")]);
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "ops::tests::pending_update_subprocess_crash_child",
                "--nocapture",
            ])
            .env("QUMA_PENDING_CRASH_CHILD", "1")
            .env("QUMA_PENDING_CRASH_ROOT", root.path())
            .env("QUMA_PENDING_CRASH_ARCHIVE", new.path())
            .env("QUMA_PENDING_CRASH_MOD_ID", id.to_string())
            .status()
            .unwrap();
        assert_eq!(status.code(), Some(86));

        let db = Database::open(&dirs.db_path()).unwrap();
        let pending = db.list_pending_updates().unwrap();
        assert_eq!(pending.len(), 1);
        let active = db.headless_publication().unwrap().active.unwrap();
        assert_eq!(pending[0].publication_id.as_deref(), Some(active.as_str()));
        assert_eq!(db.get_mod(id).unwrap().unwrap().version, "1");
        assert_eq!(
            std::fs::read(
                dirs.mod_overlay()
                    .join("SPT/user/mods/CrashMod/package.json")
            )
            .unwrap(),
            b"new"
        );
        let guard = crate::server_transition::acquire(&dirs).await.unwrap();
        let prepared = crate::server_transition::prepare_update(guard, &config, &dirs, None, None)
            .await
            .unwrap();
        recover_pending_updates(&prepared, &db, &dirs).unwrap();
        assert!(db.list_pending_updates().unwrap().is_empty());
        assert_eq!(db.get_mod(id).unwrap().unwrap().version, "2");
        let db = Arc::new(parking_lot::Mutex::new(db));
        crate::headless::publication::recover_write(&dirs, &db, &prepared, &active).unwrap();
        assert!(db.lock().headless_publication().unwrap().active.is_none());
    }

    #[test]
    fn recover_noop_when_no_pending_updates() {
        let spt_dir = setup_spt_dir();
        let dirs = QumaDirs::from_legacy(spt_dir.path().to_path_buf());
        let db = Database::open_in_memory().unwrap();

        // Should succeed with nothing to do
        let prepared = crate::server_transition::test_prepared(&dirs);
        recover_pending_updates(&prepared, &db, &dirs).unwrap();
        assert!(db.list_pending_updates().unwrap().is_empty());
    }

    #[test]
    fn duplicate_pending_update_for_same_mod_is_rejected() {
        let db = Database::open_in_memory().unwrap();
        let mod_id = db
            .insert_mod(
                Some(100),
                Some(200),
                "TestMod",
                None,
                "1.0.0",
                "forge",
                None,
                None,
            )
            .unwrap();

        // First insert succeeds
        db.insert_pending_update(mod_id, 300, "2.0.0", "[]", "[]")
            .unwrap();

        // Second insert for the same mod_db_id should fail (UNIQUE constraint)
        let result = db.insert_pending_update(mod_id, 400, "3.0.0", "[]", "[]");
        assert!(result.is_err());

        // Only one record should exist
        assert_eq!(db.list_pending_updates().unwrap().len(), 1);
    }

    #[test]
    fn remove_disabled_mod_deletes_from_stash() {
        let spt_dir = setup_spt_dir();
        let dirs = QumaDirs::from_legacy(spt_dir.path().to_path_buf());
        let db = Database::open_in_memory().unwrap();
        let zip = create_test_zip(&[("SPT/user/mods/TestMod/package.json", b"{}")]);

        let db_id = install_mod_from_archive(&InstallRequest {
            db: &db,
            dirs: &dirs,
            config: &Config::default(),
            forge_mod_id: Some(100),
            version_id: Some(200),
            name: "TestMod",
            slug: None,
            version: "1.0.0",
            archive_path: zip.path(),
            source: ModSource::Forge,
            source_url: None,
            guid: None,
        })
        .unwrap();

        disable_mod(&test_prepared(&dirs), &db, &dirs, &Config::default(), db_id).unwrap();
        assert!(spt_dir
            .path()
            .join("quartermaster/disabled/SPT/user/mods/TestMod/package.json")
            .exists());

        let prepared = test_prepared(&dirs);
        remove_mod_by_id(&prepared, &db, &dirs, &Config::default(), db_id).unwrap();

        // Files should be gone from stash
        assert!(!spt_dir
            .path()
            .join("quartermaster/disabled/SPT/user/mods/TestMod")
            .exists());
        // DB record gone
        assert!(db.get_mod(db_id).unwrap().is_none());
    }

    #[test]
    fn standalone_migration_leaves_addon_only_install_untouched() {
        // Removing the standalone disabled-mod prerequisite would rename these
        // bytes and rewrite the tracked path without lifecycle preparation.
        for layout in ["SPT", "SPT_Runtime"] {
            let root = tempfile::tempdir().unwrap();
            let dirs = QumaDirs::from_root(root.path().into());
            let db = Database::open_in_memory().unwrap();
            let parent = db
                .insert_mod(
                    Some(9002),
                    Some(1),
                    "Parent",
                    None,
                    "1",
                    "forge",
                    None,
                    None,
                )
                .unwrap();
            let addon = db
                .insert_addon(9003, parent, 1, "Addon", None, "1", None)
                .unwrap();
            db.set_addon_disabled(addon, true).unwrap();
            let old = format!("{layout}/user/mods/Addon.disabled/config.json");
            let target = dirs.spt_server.join(&old);
            std::fs::create_dir_all(target.parent().unwrap()).unwrap();
            std::fs::write(&target, b"old").unwrap();
            db.insert_addon_file(addon, &old, Some(&"a".repeat(32)), Some(3))
                .unwrap();
            migrate_disabled_to_stash(&db, &dirs).unwrap();
            assert_eq!(std::fs::read(target).unwrap(), b"old");
            assert!(!dirs
                .disabled_dir()
                .join(format!("{layout}/user/mods/Addon/config.json"))
                .exists());
            let files = db.get_files_for_addon(addon).unwrap();
            assert_eq!(files[0].file_path, old);
            assert_eq!(
                files[0].file_hash.as_deref(),
                Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
            );
        }
    }

    #[test]
    fn removal_refuses_missing_tracked_bytes_without_clearing_owner_or_publication() {
        let spt_dir = setup_spt_dir();
        let dirs = QumaDirs::from_legacy(spt_dir.path().to_path_buf());
        let db = Database::open_in_memory().unwrap();
        let mod_id = db
            .insert_mod(
                Some(100),
                Some(200),
                "TestMod",
                None,
                "1.0.0",
                "forge",
                None,
                None,
            )
            .unwrap();
        let missing = "SPT/user/mods/TestMod/package.json";
        db.insert_file(mod_id, missing, Some("abc"), Some(2))
            .unwrap();
        let before = db.headless_publication().unwrap();

        let result = remove_mod_by_id(
            &test_prepared(&dirs),
            &db,
            &dirs,
            &Config::default(),
            mod_id,
        );

        assert!(
            result.is_err(),
            "removal must not treat missing bytes as deleted"
        );
        assert!(db.get_mod(mod_id).unwrap().is_some());
        assert_eq!(db.get_files_for_mod(mod_id).unwrap()[0].file_path, missing);
        let after = db.headless_publication().unwrap();
        assert_eq!(after.stamp, before.stamp);
        assert!(after.active.is_none());
        assert!(!dirs.headless_policy_publication_dir().exists());
    }

    #[test]
    fn prepared_disabled_stash_migration_refuses_missing_source_without_rewriting_claims() {
        let spt_dir = setup_spt_dir();
        let dirs = QumaDirs::from_legacy(spt_dir.path().to_path_buf());
        let db = Database::open_in_memory().unwrap();
        let mod_id = db
            .insert_mod(
                Some(100),
                Some(200),
                "TestMod",
                None,
                "1.0.0",
                "forge",
                None,
                None,
            )
            .unwrap();
        let old_path = "SPT/user/mods/TestMod.disabled/package.json";
        db.insert_file(mod_id, old_path, Some("abc"), Some(2))
            .unwrap();
        db.set_mod_disabled(mod_id, true).unwrap();

        let result = migrate_disabled_to_stash_prepared(&test_prepared(&dirs), &db, &dirs);

        assert!(
            result.is_err(),
            "missing legacy bytes must refuse migration"
        );
        assert_eq!(db.get_files_for_mod(mod_id).unwrap()[0].file_path, old_path);
        assert!(!dirs
            .disabled_dir()
            .join("SPT/user/mods/TestMod/package.json")
            .exists());
    }

    #[test]
    fn prepared_disabled_stash_migration_refuses_existing_target_without_mutation() {
        let spt_dir = setup_spt_dir();
        let dirs = QumaDirs::from_legacy(spt_dir.path().to_path_buf());
        let db = Database::open_in_memory().unwrap();
        let mod_id = db
            .insert_mod(
                Some(100),
                Some(200),
                "TestMod",
                None,
                "1.0.0",
                "forge",
                None,
                None,
            )
            .unwrap();
        let old_path = "SPT/user/mods/TestMod.disabled/package.json";
        let old_source = dirs.spt_server.join(old_path);
        let stash_target = dirs
            .disabled_dir()
            .join("SPT/user/mods/TestMod/package.json");
        std::fs::create_dir_all(old_source.parent().unwrap()).unwrap();
        std::fs::create_dir_all(stash_target.parent().unwrap()).unwrap();
        std::fs::write(&old_source, b"old").unwrap();
        std::fs::write(&stash_target, b"unclaimed target").unwrap();
        db.insert_file(mod_id, old_path, Some("abc"), Some(2))
            .unwrap();
        db.set_mod_disabled(mod_id, true).unwrap();

        let result = migrate_disabled_to_stash_prepared(&test_prepared(&dirs), &db, &dirs);

        assert!(
            result.is_err(),
            "an existing stash path is not migration proof"
        );
        assert_eq!(std::fs::read(&old_source).unwrap(), b"old");
        assert_eq!(std::fs::read(&stash_target).unwrap(), b"unclaimed target");
        assert_eq!(db.get_files_for_mod(mod_id).unwrap()[0].file_path, old_path);
        assert!(db.headless_publication().unwrap().active.is_none());
    }

    #[test]
    fn prepared_disabled_stash_migration_seals_verified_move() {
        use sha2::Digest;

        let spt_dir = setup_spt_dir();
        let dirs = QumaDirs::from_legacy(spt_dir.path().to_path_buf());
        let db = Database::open_in_memory().unwrap();
        let mod_id = db
            .insert_mod(
                Some(100),
                Some(200),
                "TestMod",
                None,
                "1.0.0",
                "forge",
                None,
                None,
            )
            .unwrap();
        let old_path = "SPT/user/mods/TestMod.disabled/package.json";
        let old_source = dirs.spt_server.join(old_path);
        let stash_target = dirs
            .disabled_dir()
            .join("SPT/user/mods/TestMod/package.json");
        std::fs::create_dir_all(old_source.parent().unwrap()).unwrap();
        std::fs::write(&old_source, b"legacy bytes").unwrap();
        db.insert_file(mod_id, old_path, Some("stale-legacy-hash"), Some(999))
            .unwrap();
        db.set_mod_disabled(mod_id, true).unwrap();
        let before = db.headless_publication().unwrap().stamp;

        migrate_disabled_to_stash_prepared(&test_prepared(&dirs), &db, &dirs).unwrap();

        assert!(!old_source.exists());
        assert_eq!(std::fs::read(&stash_target).unwrap(), b"legacy bytes");
        assert_eq!(
            db.get_files_for_mod(mod_id).unwrap()[0].file_path,
            "SPT/user/mods/TestMod/package.json"
        );
        let after = db.headless_publication().unwrap();
        assert!(after.stamp.revision > before.revision);
        assert!(after.active.is_none());
        let retirements = db
            .headless_retirements_since(&before.lineage, before.revision, after.stamp.revision)
            .unwrap();
        assert_eq!(retirements.len(), 1);
        assert_eq!(retirements[0].path, old_path);
        assert_eq!(
            retirements[0].sha256,
            format!("{:x}", sha2::Sha256::digest(b"legacy bytes"))
        );
    }

    #[test]
    fn migrate_disabled_to_stash_moves_old_scheme_files() {
        let spt_dir = setup_spt_dir();
        let dirs = QumaDirs::from_legacy(spt_dir.path().to_path_buf());
        let db = Database::open_in_memory().unwrap();

        // Simulate old-scheme disabled mod: .disabled suffix in DB paths and on disk
        let mod_id = db
            .insert_mod(
                Some(100),
                Some(200),
                "TestMod",
                None,
                "1.0.0",
                "forge",
                None,
                None,
            )
            .unwrap();
        db.insert_file(
            mod_id,
            "SPT/user/mods/TestMod.disabled/package.json",
            Some("abc"),
            Some(2),
        )
        .unwrap();
        db.set_mod_disabled(mod_id, true).unwrap();

        // Create old-scheme files on disk
        let old_dir = spt_dir.path().join("SPT/user/mods/TestMod.disabled");
        std::fs::create_dir_all(&old_dir).unwrap();
        std::fs::write(old_dir.join("package.json"), b"{}").unwrap();

        migrate_disabled_to_stash(&db, &dirs).unwrap();

        // DB paths should be canonical (stripped .disabled)
        let files = db.get_files_for_mod(mod_id).unwrap();
        assert_eq!(files[0].file_path, "SPT/user/mods/TestMod/package.json");

        // Files should be in the stash
        assert!(spt_dir
            .path()
            .join("quartermaster/disabled/SPT/user/mods/TestMod/package.json")
            .exists());
        // Old location should be gone
        assert!(!spt_dir
            .path()
            .join("SPT/user/mods/TestMod.disabled")
            .exists());
    }

    #[test]
    fn enabling_addon_refuses_existing_destination_without_replacing_it() {
        let spt_dir = setup_spt_dir();
        let dirs = QumaDirs::from_legacy(spt_dir.path().to_path_buf());
        let db = Database::open_in_memory().unwrap();
        let parent = db
            .insert_mod(Some(1), Some(1), "Parent", None, "1", "forge", None, None)
            .unwrap();
        let addon = db
            .insert_addon(2, parent, 1, "Addon", None, "1", None)
            .unwrap();
        let path = "BepInEx/plugins/Addon/plugin.dll";
        let source = dirs.mod_overlay().join(path);
        let target = dirs.disabled_dir().join(path);
        std::fs::create_dir_all(source.parent().unwrap()).unwrap();
        std::fs::write(&source, b"owned addon bytes").unwrap();
        db.insert_addon_file(addon, path, Some(&"a".repeat(32)), Some(17))
            .unwrap();
        let prepared = test_prepared(&dirs);
        disable_addon_under_transition(&prepared, &db, &dirs, &Config::default(), addon).unwrap();
        std::fs::create_dir_all(source.parent().unwrap()).unwrap();
        std::fs::write(&source, b"unowned replacement").unwrap();

        let result =
            enable_addon_under_transition(&prepared, &db, &dirs, &Config::default(), addon);

        assert!(
            result.is_err(),
            "enable must refuse an occupied effective destination"
        );
        assert_eq!(std::fs::read(&source).unwrap(), b"unowned replacement");
        assert_eq!(std::fs::read(&target).unwrap(), b"owned addon bytes");
        assert!(db.get_addon(addon).unwrap().unwrap().disabled);
        assert!(db.headless_publication().unwrap().active.is_none());
    }

    #[test]
    fn disable_mod_handles_stash_collision() {
        let spt_dir = setup_spt_dir();
        let dirs = QumaDirs::from_legacy(spt_dir.path().to_path_buf());
        let db = Database::open_in_memory().unwrap();
        let zip = create_test_zip(&[("SPT/user/mods/TestMod/package.json", b"{}")]);

        let db_id = install_mod_from_archive(&InstallRequest {
            db: &db,
            dirs: &dirs,
            config: &Config::default(),
            forge_mod_id: Some(100),
            version_id: Some(200),
            name: "TestMod",
            slug: None,
            version: "1.0.0",
            archive_path: zip.path(),
            source: ModSource::Forge,
            source_url: None,
            guid: None,
        })
        .unwrap();

        // Pre-create stale stash entry
        let stale = spt_dir
            .path()
            .join("quartermaster/disabled/SPT/user/mods/TestMod");
        std::fs::create_dir_all(&stale).unwrap();
        std::fs::write(stale.join("old_file.txt"), b"stale").unwrap();

        let result = disable_mod(&test_prepared(&dirs), &db, &dirs, &Config::default(), db_id);

        assert!(
            result.is_err(),
            "disable must not replace an unowned stash target"
        );
        assert_eq!(std::fs::read(stale.join("old_file.txt")).unwrap(), b"stale");
        assert_eq!(
            std::fs::read(spt_dir.path().join("SPT/user/mods/TestMod/package.json")).unwrap(),
            b"{}"
        );
        assert!(!db.get_mod(db_id).unwrap().unwrap().disabled);
        assert!(db.headless_publication().unwrap().active.is_none());
    }

    #[test]
    fn update_disabled_mod_updates_in_stash() {
        let spt_dir = setup_spt_dir();
        let dirs = QumaDirs::from_legacy(spt_dir.path().to_path_buf());
        let db = Database::open_in_memory().unwrap();
        let zip_v1 = create_test_zip(&[("SPT/user/mods/TestMod/package.json", b"{\"v\":\"1\"}")]);

        let db_id = install_mod_from_archive(&InstallRequest {
            db: &db,
            dirs: &dirs,
            config: &Config::default(),
            forge_mod_id: Some(100),
            version_id: Some(200),
            name: "TestMod",
            slug: None,
            version: "1.0.0",
            archive_path: zip_v1.path(),
            source: ModSource::Forge,
            source_url: None,
            guid: None,
        })
        .unwrap();

        disable_mod(&test_prepared(&dirs), &db, &dirs, &Config::default(), db_id).unwrap();

        // Update while disabled
        let zip_v2 = create_test_zip(&[
            ("SPT/user/mods/TestMod/package.json", b"{\"v\":\"2\"}"),
            ("SPT/user/mods/TestMod/new_file.ts", b"new"),
        ]);
        update_mod_from_archive(
            &crate::server_transition::test_prepared(&dirs),
            &db,
            &dirs,
            &Config::default(),
            db_id,
            Some(201),
            "2.0.0",
            zip_v2.path(),
            None,
        )
        .unwrap();

        // Files should be in stash, not at canonical location
        assert!(!spt_dir.path().join("SPT/user/mods/TestMod").exists());
        let stash = spt_dir
            .path()
            .join("quartermaster/disabled/SPT/user/mods/TestMod");
        assert_eq!(
            std::fs::read_to_string(stash.join("package.json")).unwrap(),
            "{\"v\":\"2\"}"
        );
        assert!(stash.join("new_file.ts").exists());

        // DB should reflect updated version
        let m = db.get_mod(db_id).unwrap().unwrap();
        assert_eq!(m.version, "2.0.0");
        assert!(m.disabled);
    }

    #[test]
    fn migrate_disabled_to_stash_noop_when_already_migrated() {
        let spt_dir = setup_spt_dir();
        let dirs = QumaDirs::from_legacy(spt_dir.path().to_path_buf());
        let db = Database::open_in_memory().unwrap();

        // Already-migrated mod: canonical DB paths, files in stash
        let mod_id = db
            .insert_mod(
                Some(100),
                Some(200),
                "TestMod",
                None,
                "1.0.0",
                "forge",
                None,
                None,
            )
            .unwrap();
        db.insert_file(
            mod_id,
            "SPT/user/mods/TestMod/package.json",
            Some("abc"),
            Some(2),
        )
        .unwrap();
        db.set_mod_disabled(mod_id, true).unwrap();

        let stash_path = spt_dir
            .path()
            .join("quartermaster/disabled/SPT/user/mods/TestMod");
        std::fs::create_dir_all(&stash_path).unwrap();
        std::fs::write(stash_path.join("package.json"), b"{}").unwrap();

        // Should be a no-op — no .disabled in DB paths
        migrate_disabled_to_stash(&db, &dirs).unwrap();

        // Everything still in place
        assert!(spt_dir
            .path()
            .join("quartermaster/disabled/SPT/user/mods/TestMod/package.json")
            .exists());
        let files = db.get_files_for_mod(mod_id).unwrap();
        assert_eq!(files[0].file_path, "SPT/user/mods/TestMod/package.json");
    }

    #[test]
    fn install_from_file_no_forge_id() {
        let spt_dir = setup_spt_dir();
        let dirs = QumaDirs::from_legacy(spt_dir.path().to_path_buf());
        let db = Database::open_in_memory().unwrap();
        let zip = create_test_zip(&[("BepInEx/plugins/TestMod/test.dll", b"fake dll content")]);

        let db_id = install_mod_from_archive(&InstallRequest {
            db: &db,
            dirs: &dirs,
            config: &Config::default(),
            forge_mod_id: None,
            version_id: None,
            name: "TestFileMod",
            slug: None,
            version: "1.0.0",
            archive_path: zip.path(),
            source: ModSource::File,
            source_url: None,
            guid: None,
        })
        .unwrap();

        let installed = db.get_mod(db_id).unwrap().unwrap();
        assert_eq!(installed.name, "TestFileMod");
        assert_eq!(installed.version, "1.0.0");
        assert_eq!(installed.source, "file");
        assert!(installed.forge_mod_id.is_none());
        assert!(installed.forge_version_id.is_none());

        let files = db.get_files_for_mod(db_id).unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].file_path, "BepInEx/plugins/TestMod/test.dll");

        assert!(spt_dir
            .path()
            .join("BepInEx/plugins/TestMod/test.dll")
            .exists());
    }

    #[test]
    fn mod_source_as_str() {
        assert_eq!(ModSource::Forge.as_str(), "forge");
        assert_eq!(ModSource::Url.as_str(), "url");
        assert_eq!(ModSource::File.as_str(), "file");
    }

    #[test]
    fn mod_source_parse() {
        assert_eq!(ModSource::parse("forge"), Some(ModSource::Forge));
        assert_eq!(ModSource::parse("url"), Some(ModSource::Url));
        assert_eq!(ModSource::parse("file"), Some(ModSource::File));
        assert_eq!(ModSource::parse("unknown"), None);
    }
}
