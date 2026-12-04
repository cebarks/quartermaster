mod hash_recovery;
pub(crate) use hash_recovery::rebaseline_selected_hashes;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result};

use crate::db::mods::InstalledMod;
use crate::db::Database;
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
    std::fs::create_dir_all(&staging_root)
        .with_context(|| format!("failed to create staging dir: {}", staging_root.display()))?;
    tempfile::tempdir_in(&staging_root).context("failed to create staging tempdir")
}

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
pub(crate) fn move_staged_files(
    staging_dir: &Path,
    dest_root: &Path,
    files: &[ExtractedFile],
) -> Result<()> {
    for file in files {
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

/// Compute which files from `old_paths` are not present in `new_files`, delete
/// them from `spt_dir`, and log the count.
fn remove_stale_files(
    root: &Path,
    old_paths: Vec<String>,
    new_files: &[ExtractedFile],
) -> Result<()> {
    let new_paths: std::collections::HashSet<&str> =
        new_files.iter().map(|f| f.path.as_str()).collect();
    let stale_paths: Vec<String> = old_paths
        .into_iter()
        .filter(|p| !new_paths.contains(p.as_str()))
        .collect();
    if !stale_paths.is_empty() {
        tracing::debug!(stale_count = stale_paths.len(), "removing stale files");
        crate::spt::mods::delete_mod_files(root, &stale_paths)?;
    }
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

/// Publish under retained stopped-consumer authority, refusing unknown private
/// shadows before migration, inventory insertion or shared file replacement.
pub fn install_mod_from_archive(
    prepared: &crate::server_transition::PreparedPublication,
    req: &InstallRequest<'_>,
) -> Result<i64> {
    prepared.validate(req.dirs)?;
    tracing::info!(
        mod_name = req.name,
        mod_id = ?req.forge_mod_id,
        version = req.version,
        source = req.source.as_str(),
        "installing mod from archive"
    );

    // Extract to a staging directory on the same filesystem as spt_dir so
    // rename() works instead of cross-device copy.
    let staging_dir = staging_tempdir(req.dirs)?;
    let extracted = crate::spt::mods::extract_mod_for_layout(
        req.archive_path,
        staging_dir.path(),
        crate::spt::layout::detect_layout(&req.dirs.spt_server)?,
    )?;

    prepared.validate_paths(req.dirs, extracted.iter().map(|file| file.path.as_str()))?;
    migrate_disabled_to_stash(prepared, req.db, req.dirs)?;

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
    move_staged_files(staging_dir.path(), &req.dirs.mod_overlay(), &extracted)?;

    tracing::debug!(
        db_id,
        file_count = extracted.len(),
        "mod installed, files recorded"
    );

    // Transition matching request to installed
    if let Some(forge_mod_id) = req.forge_mod_id {
        let _ = req.db.transition_request_by_forge_mod_id(
            forge_mod_id,
            &[
                crate::db::requests::RequestStatus::Approved,
                crate::db::requests::RequestStatus::Queued,
            ],
            crate::db::requests::RequestStatus::Installed,
            None,
            Some("Mod installed"),
        );
    }

    Ok(db_id)
}

/// Addon publication has the same stopped-consumer/path preflight as mod install.
pub fn install_addon_from_archive(
    prepared: &crate::server_transition::PreparedPublication,
    req: &InstallAddonRequest<'_>,
) -> Result<i64> {
    prepared.validate(req.dirs)?;
    tracing::info!(
        addon_name = req.name,
        addon_id = ?req.forge_addon_id,
        parent_mod_id = req.parent_mod_id,
        version = req.version,
        source = req.source.as_str(),
        "installing addon from archive"
    );

    let staging_dir = staging_tempdir(req.dirs)?;
    let extracted = crate::spt::mods::extract_mod_for_layout(
        req.archive_path,
        staging_dir.path(),
        crate::spt::layout::detect_layout(&req.dirs.spt_server)?,
    )?;

    // ponytail: addon source tracking deferred to Task 5, for now only Forge addons exist
    let forge_addon_id = req
        .forge_addon_id
        .ok_or_else(|| anyhow::anyhow!("addon installation requires forge_addon_id"))?;
    let version_id = req
        .version_id
        .ok_or_else(|| anyhow::anyhow!("addon installation requires version_id"))?;

    prepared.validate_paths(req.dirs, extracted.iter().map(|file| file.path.as_str()))?;
    migrate_disabled_to_stash(prepared, req.db, req.dirs)?;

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

    // DB committed — now move files from staging to the live directory.
    move_staged_files(staging_dir.path(), &req.dirs.mod_overlay(), &extracted)?;

    tracing::debug!(
        db_id,
        file_count = extracted.len(),
        "addon installed, files recorded"
    );
    Ok(db_id)
}

/// Replace a mod's files from an archive.
///
/// `version_id` is the Forge version; a mod installed from a URL has none, and
/// passes its new download URL as `source_url` instead. Retained publication
/// authority preflights old and new paths before backup, inventory or shared edits;
/// matching private bytes alone never authorize deleting an unknown copy-up.
#[allow(clippy::too_many_arguments)]
pub fn update_mod_from_archive(
    prepared: &crate::server_transition::PreparedPublication,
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
    tracing::info!(
        mod_db_id,
        version = version_str,
        "updating mod from archive"
    );
    let staging_dir = staging_tempdir(dirs)?;
    let extracted = crate::spt::mods::extract_mod_for_layout(
        archive_path,
        staging_dir.path(),
        crate::spt::layout::detect_layout(&dirs.spt_server)?,
    )?;

    let old_files = db.get_files_for_mod(mod_db_id)?;
    let old_paths: Vec<String> = old_files.into_iter().map(|f| f.file_path).collect();
    prepared.validate_paths(
        dirs,
        old_paths
            .iter()
            .map(String::as_str)
            .chain(extracted.iter().map(|file| file.path.as_str())),
    )?;
    migrate_disabled_to_stash(prepared, db, dirs)?;
    let old_files = db.get_files_for_mod(mod_db_id)?;
    let old_paths: Vec<String> = old_files.into_iter().map(|file| file.file_path).collect();
    tracing::debug!(
        old_file_count = old_paths.len(),
        new_file_count = extracted.len(),
        "replacing mod files"
    );
    crate::backup::auto_backup_mod(db, dirs, config, mod_db_id, "auto_update")?;

    let mod_info = db
        .get_mod(mod_db_id)?
        .ok_or_else(|| anyhow::anyhow!("mod not found for update"))?;
    let effective_root = resolve_mod_root(dirs, mod_info.disabled);

    // Copy new files first (overwriting any shared with old version), so that
    // if copying fails mid-way the old files that weren't overwritten remain
    // intact. This is strictly safer than delete-all-then-copy-all.
    move_staged_files(staging_dir.path(), &effective_root, &extracted)?;
    remove_stale_files(&effective_root, old_paths, &extracted)?;

    let tx = db.begin_transaction()?;
    db.delete_files_for_mod(mod_db_id)?;
    record_extracted_files(db, mod_db_id, &extracted)?;
    match (version_id, source_url) {
        (Some(id), _) => db.update_mod(mod_db_id, id, version_str)?,
        (None, Some(url)) => db.update_mod_source(mod_db_id, version_str, url)?,
        (None, None) => anyhow::bail!("update needs either a Forge version id or a source URL"),
    };
    tx.commit()?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub fn update_addon_from_archive(
    prepared: &crate::server_transition::PreparedPublication,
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
    tracing::info!(
        addon_db_id,
        version = version_str,
        "updating addon from archive"
    );
    let staging_dir = staging_tempdir(dirs)?;
    let extracted = crate::spt::mods::extract_mod_for_layout(
        archive_path,
        staging_dir.path(),
        crate::spt::layout::detect_layout(&dirs.spt_server)?,
    )?;

    let old_files = db.get_files_for_addon(addon_db_id)?;
    let old_paths: Vec<String> = old_files.into_iter().map(|f| f.file_path).collect();
    prepared.validate_paths(
        dirs,
        old_paths
            .iter()
            .map(String::as_str)
            .chain(extracted.iter().map(|file| file.path.as_str())),
    )?;
    migrate_disabled_to_stash(prepared, db, dirs)?;
    let old_files = db.get_files_for_addon(addon_db_id)?;
    let old_paths: Vec<String> = old_files.into_iter().map(|file| file.file_path).collect();
    tracing::debug!(
        old_file_count = old_paths.len(),
        new_file_count = extracted.len(),
        "replacing addon files"
    );

    // Get addon to back up parent mod
    let addon = db
        .get_addon(addon_db_id)?
        .ok_or_else(|| anyhow::anyhow!("addon not found"))?;
    crate::backup::auto_backup_mod(db, dirs, config, addon.parent_mod_id, "auto_update_addon")?;

    let effective_root = resolve_mod_root(dirs, addon.disabled);

    // Copy new files first (overwriting any shared with old version), so that
    // if copying fails mid-way the old files that weren't overwritten remain
    // intact. This is strictly safer than delete-all-then-copy-all.
    move_staged_files(staging_dir.path(), &effective_root, &extracted)?;
    remove_stale_files(&effective_root, old_paths, &extracted)?;

    let tx = db.begin_transaction()?;
    db.delete_files_for_addon(addon_db_id)?;
    record_extracted_addon_files(db, addon_db_id, &extracted)?;
    db.update_addon(addon_db_id, version_id, version_str, mod_version_constraint)?;
    tx.commit()?;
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
pub async fn apply_mod_update(
    prepared: crate::server_transition::PreparedPublication,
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

#[allow(clippy::too_many_arguments)]
async fn apply_mod_update_with_swap(
    prepared: crate::server_transition::PreparedPublication,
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
    // Serialize file metadata for the pending_updates marker
    let new_files_json =
        serde_json::to_string(&extracted).context("failed to serialize new file paths")?;

    // Step 1: Read old file paths, auto-backup, and write pending marker (brief DB lock)
    let db_step1 = db.clone();
    let dirs_backup = dirs.clone();
    let config_backup = config;
    let version_str_step1 = version_str.clone();
    let new_files_json_step1 = new_files_json;
    let new_paths = extracted
        .iter()
        .map(|file| file.path.clone())
        .collect::<Vec<_>>();
    prepared.validate(&dirs)?;
    let ownership = prepared.clone();
    let (old_paths, pending_id, is_disabled) = actix_web::web::block(move || {
        ownership.validate(&dirs_backup)?;
        let _svm = ownership.svm().map(|s| s.write());
        let db = db_step1.lock();
        let mod_info = db
            .get_mod(mod_db_id)?
            .ok_or_else(|| anyhow::anyhow!("mod not found for update"))?;
        let is_disabled = mod_info.disabled;
        let files = db.get_files_for_mod(mod_db_id)?;
        let old_paths: Vec<String> = files.into_iter().map(|file| file.file_path).collect();
        ownership.validate_paths(
            &dirs_backup,
            old_paths
                .iter()
                .map(String::as_str)
                .chain(new_paths.iter().map(String::as_str)),
        )?;
        migrate_disabled_to_stash(&ownership, &db, &dirs_backup)?;
        let files = db.get_files_for_mod(mod_db_id)?;
        let old_paths: Vec<String> = files.into_iter().map(|file| file.file_path).collect();
        crate::backup::auto_backup_mod(
            &db,
            &dirs_backup,
            &config_backup,
            mod_db_id,
            "auto_update",
        )?;
        let old_files_json =
            serde_json::to_string(&old_paths).context("failed to serialize old file paths")?;

        // Write the pending marker before any destructive filesystem work
        let pending_id = db.insert_pending_update(
            mod_db_id,
            version_id,
            &version_str_step1,
            &new_files_json_step1,
            &old_files_json,
        )?;
        tracing::debug!(mod_db_id, pending_id, "pending update marker written");

        Ok::<_, anyhow::Error>((old_paths, pending_id, is_disabled))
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

    // Step 3: DB writes atomically + clear pending marker (brief DB lock)
    let db_step3 = db;
    let result = actix_web::web::block(move || {
        let db = db_step3.lock();
        let tx = db.begin_transaction()?;
        let _ownership = prepared;
        db.delete_files_for_mod(mod_db_id)?;
        record_extracted_files(&db, mod_db_id, &extracted)?;
        db.update_mod(mod_db_id, version_id, &version_str)?;
        db.delete_pending_update(pending_id)?;
        tx.commit()?;
        tracing::debug!(mod_db_id, pending_id, "pending update marker cleared");
        Ok::<_, anyhow::Error>(())
    })
    .await?;

    if let Err(ref e) = result {
        tracing::error!(
            mod_db_id,
            pending_id,
            error = %e,
            "INCONSISTENT_STATE: filesystem updated but DB write failed for mod update. \
             A pending_updates record (id={}) exists — recovery will run on next startup.",
            pending_id
        );
    }

    result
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
    prepared: crate::server_transition::PreparedPublication,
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
    // Serialize file metadata for the pending_updates marker
    let new_files_json =
        serde_json::to_string(&extracted).context("failed to serialize new file paths")?;

    // Step 1: Read old file paths, auto-backup, and write pending marker (brief DB lock)
    let db_step1 = db.clone();
    let dirs_backup = dirs.clone();
    let config_backup = config;
    let version_str_step1 = version_str.clone();
    let new_files_json_step1 = new_files_json;
    let new_paths = extracted
        .iter()
        .map(|file| file.path.clone())
        .collect::<Vec<_>>();
    prepared.validate(&dirs)?;
    let ownership = prepared.clone();
    let (old_paths, pending_id, _parent_mod_id, is_disabled) = actix_web::web::block(move || {
        ownership.validate(&dirs_backup)?;
        let _svm = ownership.svm().map(|s| s.write());
        let db = db_step1.lock();
        let addon = db
            .get_addon(addon_db_id)?
            .ok_or_else(|| anyhow::anyhow!("addon not found"))?;
        let is_disabled = addon.disabled;
        let files = db.get_files_for_addon(addon_db_id)?;
        let old_paths: Vec<String> = files.into_iter().map(|file| file.file_path).collect();
        ownership.validate_paths(
            &dirs_backup,
            old_paths
                .iter()
                .map(String::as_str)
                .chain(new_paths.iter().map(String::as_str)),
        )?;
        migrate_disabled_to_stash(&ownership, &db, &dirs_backup)?;
        let files = db.get_files_for_addon(addon_db_id)?;
        let old_paths: Vec<String> = files.into_iter().map(|file| file.file_path).collect();
        crate::backup::auto_backup_mod(
            &db,
            &dirs_backup,
            &config_backup,
            addon.parent_mod_id,
            "auto_update_addon",
        )?;
        let old_files_json =
            serde_json::to_string(&old_paths).context("failed to serialize old file paths")?;

        // Write the pending marker before any destructive filesystem work
        let pending_id = db.insert_pending_addon_update(
            addon_db_id,
            version_id,
            &version_str_step1,
            &new_files_json_step1,
            &old_files_json,
            forge_addon_id,
        )?;
        tracing::debug!(
            addon_db_id,
            pending_id,
            "pending addon update marker written"
        );

        Ok::<_, anyhow::Error>((old_paths, pending_id, addon.parent_mod_id, is_disabled))
    })
    .await??;

    // Step 2: Filesystem swap (no DB lock held)
    // Copy new files first, then delete stale-only old files. If copying
    // fails partway, old files that weren't overwritten remain intact.
    let dirs_fs = dirs;
    let ownership = prepared.clone();
    let extracted = actix_web::web::block(move || {
        ownership.validate(&dirs_fs)?;
        let _svm = ownership.svm().map(|s| s.write());
        let effective_root = resolve_mod_root(&dirs_fs, is_disabled);
        move_staged_files(&staging_path, &effective_root, &extracted)?;
        remove_stale_files(&effective_root, old_paths, &extracted)?;
        Ok::<_, anyhow::Error>(extracted)
    })
    .await??;

    // Step 3: DB writes atomically + clear pending marker (brief DB lock)
    let db_step3 = db;
    let result = actix_web::web::block(move || {
        let db = db_step3.lock();
        let tx = db.begin_transaction()?;
        let _ownership = prepared;
        db.delete_files_for_addon(addon_db_id)?;
        record_extracted_addon_files(&db, addon_db_id, &extracted)?;
        db.update_addon(
            addon_db_id,
            version_id,
            &version_str,
            mod_version_constraint.as_deref(),
        )?;
        db.delete_pending_update(pending_id)?;
        tx.commit()?;
        tracing::debug!(
            addon_db_id,
            pending_id,
            "pending addon update marker cleared"
        );
        Ok::<_, anyhow::Error>(())
    })
    .await?;

    if let Err(ref e) = result {
        tracing::error!(
            addon_db_id,
            pending_id,
            error = %e,
            "INCONSISTENT_STATE: filesystem updated but DB write failed for addon update. \
             A pending_updates record (id={}) exists — recovery will run on next startup.",
            pending_id
        );
    }

    result
}

/// Recover from interrupted async mod updates on startup.
///
/// Scans the `pending_updates` table for markers left behind by [`apply_mod_update`]
/// if the process crashed or step 3 failed. For each pending record, inspects the
/// filesystem to determine whether to complete the update forward or clear the stale
/// marker.
///
/// This should be called once during server startup, before the HTTP server begins
/// accepting requests.
pub fn recover_pending_updates(
    prepared: &crate::server_transition::PreparedPublication,
    db: &Database,
    dirs: &QumaDirs,
) -> Result<()> {
    prepared.validate(dirs)?;
    let pending = db.list_pending_updates()?;
    if pending.is_empty() {
        return Ok(());
    }

    tracing::info!(
        count = pending.len(),
        "found pending update markers — running recovery"
    );

    for record in &pending {
        let old_paths: Vec<String> = serde_json::from_str(&record.old_file_paths)?;
        let new_files: Vec<ExtractedFile> = serde_json::from_str(&record.new_file_paths)?;
        prepared.validate_paths(
            dirs,
            old_paths
                .iter()
                .map(String::as_str)
                .chain(new_files.iter().map(|file| file.path.as_str())),
        )?;
    }
    for record in &pending {
        recover_single_update(db, dirs, record).with_context(|| {
            format!("failed to recover pending update {}; preserve recovery evidence and resolve the error before retrying startup", record.id)
        })?;
    }

    Ok(())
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

/// Remove partially-copied new files that don't overlap with old files.
/// Used during recovery rollback of interrupted updates.
fn cleanup_partial_copy(root: &Path, new_files: &[ExtractedFile], old_paths: &[String]) {
    let old_set: std::collections::HashSet<&str> = old_paths.iter().map(|p| p.as_str()).collect();
    for file in new_files {
        if !old_set.contains(file.path.as_str()) {
            let path = root.join(&file.path);
            if path.exists() {
                if let Err(e) = std::fs::remove_file(&path) {
                    tracing::warn!(
                        path = %file.path,
                        error = %e,
                        "failed to clean up partially-copied file during recovery"
                    );
                }
            }
        }
    }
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
        tracing::warn!(
            pending_id = record.id,
            mod_db_id = record.mod_db_id,
            "cleared orphaned pending update marker (mod row was deleted)"
        );
        db.delete_pending_update(record.id)?;
        return Ok(());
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
            cleanup_partial_copy(&effective_root, &new_files, &old_paths);
            db.delete_pending_update(record.id)?;
            tracing::warn!(
                mod_db_id = record.mod_db_id,
                pending_id = record.id,
                new_present = present,
                new_total = total,
                "recovered interrupted update: rolled back partial copy. \
                 Restore from backup if mod files are inconsistent."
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
            db.delete_pending_update(record.id)?;
            tracing::warn!(
                mod_db_id = record.mod_db_id,
                pending_id = record.id,
                "recovered interrupted update: ambiguous state (no old or new files found). \
                 Restore from backup if needed."
            );
        }
    }

    Ok(())
}

fn recover_single_addon_update(
    db: &Database,
    dirs: &QumaDirs,
    record: &crate::db::mods::PendingUpdate,
) -> Result<()> {
    let addon_info = db.get_addon(record.mod_db_id)?;
    if addon_info.is_none() {
        tracing::warn!(
            pending_id = record.id,
            addon_db_id = record.mod_db_id,
            "cleared orphaned pending addon update marker (addon row was deleted)"
        );
        db.delete_pending_update(record.id)?;
        return Ok(());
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
            cleanup_partial_copy(&effective_root, &new_files, &old_paths);
            db.delete_pending_update(record.id)?;
            tracing::warn!(
                addon_db_id = record.mod_db_id,
                pending_id = record.id,
                new_present = present,
                new_total = total,
                "recovered interrupted addon update: rolled back partial copy. \
                 Restore from backup if addon files are inconsistent."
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
            db.delete_pending_update(record.id)?;
            tracing::warn!(
                addon_db_id = record.mod_db_id,
                pending_id = record.id,
                "recovered interrupted addon update: ambiguous state (no old or new files found). \
                 Restore from backup if needed."
            );
        }
    }

    Ok(())
}

/// Refuse private shadows across the mod and its child addons before any backup,
/// migration, publication deletion or inventory change, reusing the same authority.
pub fn remove_mod_by_id(
    prepared: &crate::server_transition::PreparedPublication,
    db: &Database,
    dirs: &QumaDirs,
    config: &crate::config::Config,
    mod_db_id: i64,
) -> Result<()> {
    prepared.validate(dirs)?;
    let child_addons = db.list_addons_for_mod(mod_db_id)?;
    let mut affected = db.get_files_for_mod(mod_db_id)?;
    for addon in &child_addons {
        affected.extend(db.get_files_for_addon(addon.id)?);
    }
    prepared.validate_paths(dirs, affected.iter().map(|file| file.file_path.as_str()))?;
    migrate_disabled_to_stash(prepared, db, dirs)?;
    tracing::info!(mod_db_id, "removing mod");

    // Remove child addons first
    for addon in &child_addons {
        tracing::info!(addon_name = %addon.name, "removing child addon before parent mod removal");
        remove_addon_by_id(prepared, db, dirs, config, addon.id)?;
    }

    crate::backup::auto_backup_mod(db, dirs, config, mod_db_id, "auto_remove")?;
    let mod_info_for_disable = db.get_mod(mod_db_id)?;
    let is_disabled = mod_info_for_disable.as_ref().is_some_and(|m| m.disabled);
    let forge_mod_id = mod_info_for_disable.and_then(|m| m.forge_mod_id);
    let files = db.get_files_for_mod(mod_db_id)?;
    let file_paths: Vec<String> = files.into_iter().map(|f| f.file_path).collect();
    tracing::debug!(file_count = file_paths.len(), "deleting mod files");
    let delete_root = resolve_mod_root(dirs, is_disabled);
    crate::spt::mods::delete_mod_files(&delete_root, &file_paths)?;

    let tx = db.begin_transaction()?;
    db.delete_mod(mod_db_id)?;
    tx.commit()?;

    // Group membership cleanup is implicit — deleting the mod row removes its group_id.

    // Transition matching request back to approved
    if let Some(forge_mod_id) = forge_mod_id {
        let _ = db.transition_request_by_forge_mod_id(
            forge_mod_id,
            &[crate::db::requests::RequestStatus::Installed],
            crate::db::requests::RequestStatus::Approved,
            None,
            Some("Mod removed"),
        );
    }

    Ok(())
}

/// Remove an addon by its database ID.
///
/// This function backs up the addon files, deletes them from disk, and removes
/// the database record.
pub fn remove_addon_by_id(
    prepared: &crate::server_transition::PreparedPublication,
    db: &Database,
    dirs: &QumaDirs,
    config: &crate::config::Config,
    addon_db_id: i64,
) -> Result<()> {
    prepared.validate(dirs)?;
    let affected = db.get_files_for_addon(addon_db_id)?;
    prepared.validate_paths(dirs, affected.iter().map(|file| file.file_path.as_str()))?;
    migrate_disabled_to_stash(prepared, db, dirs)?;
    let addon = db
        .get_addon(addon_db_id)?
        .ok_or_else(|| anyhow::anyhow!("addon not found"))?;
    tracing::info!(addon_db_id, addon_name = %addon.name, "removing addon");

    // Back up addon files (via parent mod backup for simplicity)
    crate::backup::auto_backup_mod(db, dirs, config, addon.parent_mod_id, "auto_remove_addon")?;

    let files = db.get_files_for_addon(addon_db_id)?;
    let file_paths: Vec<String> = files.into_iter().map(|f| f.file_path).collect();
    tracing::debug!(file_count = file_paths.len(), "deleting addon files");
    let delete_root = resolve_mod_root(dirs, addon.disabled);
    crate::spt::mods::delete_mod_files(&delete_root, &file_paths)?;

    let tx = db.begin_transaction()?;
    db.delete_addon(addon_db_id)?; // CASCADE deletes file records
    tx.commit()?;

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
/// Enabled: files in the shared mod layer. Disabled: files at the disabled stash.
pub fn resolve_mod_root(dirs: &QumaDirs, disabled: bool) -> PathBuf {
    if disabled {
        dirs.disabled_dir()
    } else {
        dirs.mod_overlay()
    }
}

/// Legacy standalone migration, retaining its disabled-mod prerequisite.
/// Addon-only migration is available only to prepared web/serve startup.
pub fn migrate_disabled_to_stash(
    prepared: &crate::server_transition::PreparedPublication,
    db: &Database,
    dirs: &QumaDirs,
) -> Result<()> {
    prepared.validate(dirs)?;
    migrate_disabled_to_stash_inner(prepared, db, dirs, false)
}

/// Migrate legacy disabled files, including addon-only installations, while
/// startup owns a prepared stopped runtime. The caller retains SVM/DB ordering.
pub(crate) fn migrate_disabled_to_stash_prepared(
    prepared: &crate::server_transition::PreparedPublication,
    db: &Database,
    dirs: &QumaDirs,
) -> Result<()> {
    prepared.validate(dirs)?;
    migrate_disabled_to_stash_inner(prepared, db, dirs, true)
}

pub(crate) fn canonical_disabled_path(path: &str) -> String {
    path.replace(".disabled/", "/").replace(".disabled", "")
}

/// Check the complete migration before the first rename or inventory update.
/// Returned physical paths also bound full-restore profile/config alias checks.
pub(crate) fn preflight_disabled_to_stash(
    prepared: &crate::server_transition::PreparedPublication,
    db: &Database,
    dirs: &QumaDirs,
    include_addon_only: bool,
) -> Result<Vec<PathBuf>> {
    prepared.validate(dirs)?;
    let mods: Vec<_> = db.list_mods()?.into_iter().filter(|m| m.disabled).collect();
    if mods.is_empty() && !include_addon_only {
        return Ok(Vec::new());
    }
    let mut files = Vec::new();
    for m in mods {
        files.extend(db.get_files_for_mod(m.id)?);
    }
    for addon in db.list_addons()?.into_iter().filter(|a| a.disabled) {
        files.extend(db.get_files_for_addon(addon.id)?);
    }
    let root = crate::spt::scoped::ScopedDir::open(&dirs.root)?;
    let mut names = Vec::new();
    let mut physical = Vec::new();
    for file in files
        .into_iter()
        .filter(|file| file.file_path.contains(".disabled"))
    {
        let canonical = canonical_disabled_path(&file.file_path);
        for path in [
            dirs.spt_server.join(&file.file_path),
            dirs.disabled_dir().join(&canonical),
        ] {
            root.require_file_or_absent(path.strip_prefix(&dirs.root)?)?;
            physical.push(path);
        }
        names.push(file.file_path);
        names.push(canonical);
    }
    prepared.validate_paths(dirs, names.iter().map(String::as_str))?;
    Ok(physical)
}

fn migrate_disabled_to_stash_inner(
    prepared: &crate::server_transition::PreparedPublication,
    db: &Database,
    dirs: &QumaDirs,
    include_addon_only: bool,
) -> Result<()> {
    let all_mods = db.list_mods()?;
    let disabled_mods: Vec<_> = all_mods.into_iter().filter(|m| m.disabled).collect();
    if disabled_mods.is_empty() && !include_addon_only {
        return Ok(());
    }
    preflight_disabled_to_stash(prepared, db, dirs, include_addon_only)?;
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

            let canonical = canonical_disabled_path(&file.file_path);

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

            let canonical = canonical_disabled_path(&file.file_path);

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

fn preflight_toggle_moves(
    prepared: &crate::server_transition::PreparedPublication,
    dirs: &QumaDirs,
    renames: &[(PathBuf, PathBuf)],
    enabling: bool,
) -> Result<()> {
    let root = crate::spt::scoped::ScopedDir::open(&dirs.root)?;
    let source_root = resolve_mod_root(dirs, enabling);
    let destination_root = resolve_mod_root(dirs, !enabling);
    let mut affected = Vec::new();
    for (source, destination) in renames {
        let source = source.strip_prefix(&dirs.root)?;
        let destination = destination.strip_prefix(&dirs.root)?;
        for (path, base) in [(source, &source_root), (destination, &destination_root)] {
            let files = root.regular_files_in_tree(path)?;
            for file in files {
                let relative = file.strip_prefix(base.strip_prefix(&dirs.root)?)?;
                affected.push(
                    relative
                        .to_str()
                        .context("non-UTF-8 publication path")?
                        .to_owned(),
                );
            }
        }
        if enabling {
            let source_kind = root.entry_type(source)?;
            let destination_kind = root.entry_type(destination)?;
            if source_kind
                .as_ref()
                .zip(destination_kind.as_ref())
                .is_some_and(|(a, b)| a.is_dir() != b.is_dir())
                || (destination_kind.is_some_and(|kind| kind.is_dir())
                    && !root.file_names(destination)?.is_empty())
            {
                anyhow::bail!("enable destination collision: {}", destination.display());
            }
        }
    }
    prepared.validate_paths(dirs, affected.iter().map(String::as_str))
}

/// Disable a mod by moving its files to the stash directory at
/// `<spt_dir>/quartermaster/disabled/`, preserving relative paths.
/// DB file paths are not modified — they always store the canonical location.
pub fn disable_mod(
    prepared: &crate::server_transition::PreparedPublication,
    db: &Database,
    dirs: &QumaDirs,
    config: &crate::config::Config,
    mod_db_id: i64,
) -> Result<()> {
    prepared.validate(dirs)?;
    let mod_info = db
        .get_mod(mod_db_id)?
        .ok_or_else(|| anyhow::anyhow!("mod not found"))?;
    if mod_info.disabled {
        anyhow::bail!("mod is already disabled");
    }

    let files = db.get_files_for_mod(mod_db_id)?;
    let file_paths: Vec<String> = files.iter().map(|f| f.file_path.clone()).collect();
    prepared.validate_paths(dirs, file_paths.iter().map(String::as_str))?;
    let top_dirs = find_top_level_mod_dirs(&file_paths);
    let loose = find_loose_files(&file_paths, &top_dirs);

    tracing::info!(mod_db_id, mod_name = %mod_info.name, "disabling mod");

    // Detect shared directories — move individual files instead of whole dirs
    let (exclusive_dirs, shared_dirs) = filter_shared_dirs(db, mod_db_id, &top_dirs);

    // For shared dirs, collect individual files to move
    let shared_files: Vec<&str> = files
        .iter()
        .filter(|f| {
            shared_dirs
                .iter()
                .any(|d| f.file_path.starts_with(d.as_str()))
        })
        .map(|f| f.file_path.as_str())
        .collect();

    // Build rename list: exclusive dirs as whole dirs, shared as individual files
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

    preflight_toggle_moves(prepared, dirs, &renames, false)?;
    migrate_disabled_to_stash(prepared, db, dirs)?;
    crate::backup::auto_backup_mod(db, dirs, config, mod_db_id, "auto_disable")?;

    // Handle stash collisions: remove stale stash entries before moving
    for (_, dst) in &renames {
        if dst.exists() {
            tracing::warn!(path = %dst.display(), "removing stale stash entry before disable");
            if dst.is_dir() {
                std::fs::remove_dir_all(dst)?;
            } else {
                std::fs::remove_file(dst)?;
            }
        }
    }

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
    Ok(())
}

/// Enable a previously disabled mod by moving its files from the stash back
/// to their canonical location. DB file paths are already canonical.
///
/// Handles both whole-directory moves (exclusive dirs) and individual file
/// moves (shared dirs that were disabled per-file). Tries whole-dir rename
/// first; if the stash dir doesn't exist (per-file disable), falls back to
/// moving individual files.
pub fn enable_mod(
    prepared: &crate::server_transition::PreparedPublication,
    db: &Database,
    dirs: &QumaDirs,
    config: &crate::config::Config,
    mod_db_id: i64,
) -> Result<()> {
    prepared.validate(dirs)?;
    let mod_info = db
        .get_mod(mod_db_id)?
        .ok_or_else(|| anyhow::anyhow!("mod not found"))?;
    if !mod_info.disabled {
        anyhow::bail!("mod is not disabled");
    }

    let files = db.get_files_for_mod(mod_db_id)?;
    let file_paths: Vec<String> = files
        .iter()
        .map(|f| canonical_disabled_path(&f.file_path))
        .collect();
    prepared.validate_paths(dirs, file_paths.iter().map(String::as_str))?;
    let top_dirs = find_top_level_mod_dirs(&file_paths);
    let loose = find_loose_files(&file_paths, &top_dirs);
    let stash = dirs.disabled_dir();
    let planned: Vec<_> = top_dirs
        .iter()
        .map(String::as_str)
        .chain(loose.iter().copied())
        .map(|path| (stash.join(path), dirs.mod_overlay().join(path)))
        .collect();
    preflight_toggle_moves(prepared, dirs, &planned, true)?;
    migrate_disabled_to_stash(prepared, db, dirs)?;
    let files = db.get_files_for_mod(mod_db_id)?;

    tracing::info!(mod_db_id, mod_name = %mod_info.name, "enabling mod");

    crate::backup::auto_backup_mod(db, dirs, config, mod_db_id, "auto_enable")?;

    // Build renames: try whole-dir for top_dirs, fall back to per-file
    // if the stash doesn't have a whole directory (was disabled per-file)
    let mut renames: Vec<(PathBuf, PathBuf)> = Vec::new();
    for dir in &top_dirs {
        let stash_dir = stash.join(dir);
        if stash_dir.is_dir() {
            renames.push((stash_dir, dirs.mod_overlay().join(dir)));
        } else {
            // Per-file fallback: move individual files that belong to this dir
            for file in &files {
                if file.file_path.starts_with(dir.as_str()) {
                    let src = stash.join(&file.file_path);
                    if src.exists() {
                        renames.push((src, dirs.mod_overlay().join(&file.file_path)));
                    }
                }
            }
        }
    }
    for loose_path in &loose {
        renames.push((stash.join(loose_path), dirs.mod_overlay().join(loose_path)));
    }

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

    // Clean up empty stash directories
    let all_paths: Vec<String> = top_dirs
        .iter()
        .cloned()
        .chain(loose.iter().map(|s| s.to_string()))
        .collect();
    cleanup_empty_stash_dirs(dirs, &all_paths);

    tracing::info!(mod_db_id, mod_name = %mod_info.name, "mod enabled");
    Ok(())
}

/// Disable an addon by moving its files to the stash directory.
/// DB file paths are not modified.
pub fn disable_addon(
    prepared: &crate::server_transition::PreparedPublication,
    db: &Database,
    dirs: &QumaDirs,
    config: &crate::config::Config,
    addon_db_id: i64,
) -> Result<()> {
    prepared.validate(dirs)?;
    let affected = db.get_files_for_addon(addon_db_id)?;
    prepared.validate_paths(dirs, affected.iter().map(|file| file.file_path.as_str()))?;
    migrate_disabled_to_stash(prepared, db, dirs)?;
    let addon_info = db
        .get_addon(addon_db_id)?
        .ok_or_else(|| anyhow::anyhow!("addon not found"))?;
    if addon_info.disabled {
        anyhow::bail!("addon is already disabled");
    }

    let files = db.get_files_for_addon(addon_db_id)?;

    tracing::info!(addon_db_id, addon_name = %addon_info.name, "disabling addon");

    crate::backup::auto_backup_mod(
        db,
        dirs,
        config,
        addon_info.parent_mod_id,
        "auto_disable_addon",
    )?;

    // For addons, always move individual files since the parent mod likely
    // shares the same top-level directory
    let stash = dirs.disabled_dir();
    let mut renames: Vec<(PathBuf, PathBuf)> = Vec::new();
    for file in &files {
        let src = dirs.mod_overlay().join(&file.file_path);
        let dst = stash.join(&file.file_path);
        renames.push((src, dst));
    }

    // Handle stash collisions: remove stale stash entries before moving
    for (_, dst) in &renames {
        if dst.exists() {
            tracing::warn!(path = %dst.display(), "removing stale stash entry before addon disable");
            if dst.is_dir() {
                std::fs::remove_dir_all(dst)?;
            } else {
                std::fs::remove_file(dst)?;
            }
        }
    }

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
    Ok(())
}

/// Enable a previously disabled addon by moving files from stash back to canonical location.
pub fn enable_addon(
    prepared: &crate::server_transition::PreparedPublication,
    db: &Database,
    dirs: &QumaDirs,
    config: &crate::config::Config,
    addon_db_id: i64,
) -> Result<()> {
    prepared.validate(dirs)?;
    let affected = db.get_files_for_addon(addon_db_id)?;
    prepared.validate_paths(dirs, affected.iter().map(|file| file.file_path.as_str()))?;
    migrate_disabled_to_stash(prepared, db, dirs)?;
    let addon_info = db
        .get_addon(addon_db_id)?
        .ok_or_else(|| anyhow::anyhow!("addon not found"))?;
    if !addon_info.disabled {
        anyhow::bail!("addon is not disabled");
    }

    let files = db.get_files_for_addon(addon_db_id)?;
    let file_paths: Vec<String> = files.iter().map(|f| f.file_path.clone()).collect();

    tracing::info!(addon_db_id, addon_name = %addon_info.name, "enabling addon");

    crate::backup::auto_backup_mod(
        db,
        dirs,
        config,
        addon_info.parent_mod_id,
        "auto_enable_addon",
    )?;

    let stash = dirs.disabled_dir();
    let mut renames: Vec<(PathBuf, PathBuf)> = Vec::new();
    for file in &files {
        let src = stash.join(&file.file_path);
        let dst = dirs.mod_overlay().join(&file.file_path);
        renames.push((src, dst));
    }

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
pub async fn resolve_and_install_deps(
    prepared: crate::server_transition::PreparedPublication,
    forge: &crate::forge::client::ForgeClient,
    db: &Arc<parking_lot::Mutex<crate::db::Database>>,
    dirs: &QumaDirs,
    config: &crate::config::Config,
    forge_mod_id: i64,
    selected_version: &crate::forge::models::ForgeVersion,
) -> Result<(Vec<i64>, Vec<crate::forge::models::DependencyNode>)> {
    resolve_and_install_deps_inner(
        prepared,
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
pub async fn resolve_and_install_deps_for_update(
    prepared: crate::server_transition::PreparedPublication,
    forge: &crate::forge::client::ForgeClient,
    db: &Arc<parking_lot::Mutex<crate::db::Database>>,
    dirs: &QumaDirs,
    config: &crate::config::Config,
    forge_mod_id: i64,
    selected_version: &crate::forge::models::ForgeVersion,
) -> Result<(Vec<i64>, Vec<crate::forge::models::DependencyNode>)> {
    prepared.validate(dirs)?;
    resolve_and_install_deps_inner(
        prepared,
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
    prepared: crate::server_transition::PreparedPublication,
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
        let db_id = crate::cli::install::download_and_install_for_update_with_arc(
            prepared.clone(),
            forge,
            db,
            dirs,
            config,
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
pub fn record_dep_edges_from_tree(
    db: &Arc<parking_lot::Mutex<crate::db::Database>>,
    main_mod_db_id: i64,
    dep_nodes: &[crate::forge::models::DependencyNode],
) {
    let db = db.lock();
    record_dep_edges_from_tree_inner(&db, main_mod_db_id, dep_nodes);
}

fn record_dep_edges_from_tree_inner(
    db: &crate::db::Database,
    main_mod_db_id: i64,
    dep_nodes: &[crate::forge::models::DependencyNode],
) {
    for node in dep_nodes {
        if node.conflict {
            continue;
        }

        let dep_mod = db.get_mod_by_forge_id(node.id).ok().flatten();
        let depends_on_mod_id = dep_mod.as_ref().map(|m| m.id);

        let _ = db.insert_dependency(
            main_mod_db_id,
            depends_on_mod_id,
            Some(node.id),
            Some(&node.name),
            None,
        );

        // Recurse into transitive dependencies — record them as deps of
        // the *child* node (not the root), preserving the tree structure
        if let Some(child_mod) = &dep_mod {
            record_dep_edges_from_tree_inner(db, child_mod.id, &node.dependencies);
        }
    }
}

struct PendingDep {
    mod_id: i64,
    version_id: i64,
    name: String,
    version: String,
    slug: Option<String>,
    guid: Option<String>,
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
    fn current_layout_staged_install_tracks_actual_paths_and_toggles() {
        let tmp = TempDir::new().unwrap();
        let dirs = QumaDirs::from_root(tmp.path().to_path_buf());
        std::fs::create_dir_all(dirs.spt_server.join("SPT_Runtime/user/mods")).unwrap();
        let db = Database::open_in_memory().unwrap();
        let mut config = Config::default();
        config.backup.auto_backup = false;
        let archive = create_test_zip(&[("SPT/user/mods/TestMod/package.json", b"{}")]);
        let id = install_mod_from_archive(
            &crate::server_transition::test_publication(&dirs),
            &InstallRequest {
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
            },
        )
        .unwrap();
        let relative = "SPT_Runtime/user/mods/TestMod/package.json";
        assert_eq!(db.get_files_for_mod(id).unwrap()[0].file_path, relative);
        assert!(dirs.mod_overlay().join(relative).is_file());
        assert!(!dirs
            .mod_overlay()
            .join("SPT/user/mods/TestMod/package.json")
            .exists());
        disable_mod(
            &crate::server_transition::test_publication(&dirs),
            &db,
            &dirs,
            &config,
            id,
        )
        .unwrap();
        assert!(dirs.disabled_dir().join(relative).is_file());
        enable_mod(
            &crate::server_transition::test_publication(&dirs),
            &db,
            &dirs,
            &config,
            id,
        )
        .unwrap();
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

        let db_id = install_mod_from_archive(
            &crate::server_transition::test_publication(&dirs),
            &InstallRequest {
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
            },
        )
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
    }

    #[test]
    fn install_does_not_leave_orphan_files_on_db_failure() {
        let spt_dir = setup_spt_dir();
        let dirs = QumaDirs::from_legacy(spt_dir.path().to_path_buf());
        let db = Database::open_in_memory().unwrap();

        // First install succeeds
        let zip1 = create_test_zip(&[("SPT/user/mods/ModA/package.json", b"{\"name\":\"a\"}")]);
        install_mod_from_archive(
            &crate::server_transition::test_publication(&dirs),
            &InstallRequest {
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
            },
        )
        .unwrap();

        // Second install with the SAME forge_mod_id should fail (UNIQUE constraint)
        let zip2 = create_test_zip(&[("SPT/user/mods/ModB/package.json", b"{\"name\":\"b\"}")]);
        let result = install_mod_from_archive(
            &crate::server_transition::test_publication(&dirs),
            &InstallRequest {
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
            },
        );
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
    async fn runtime_update_cancelled_waiter_keeps_lock_until_blocking_swap_finishes() {
        let root = setup_spt_dir();
        let dirs = QumaDirs::from_legacy(root.path().into());
        let config = Config {
            server_port: Some(1),
            ..Config::default()
        };
        let db = Database::open_in_memory().unwrap();
        let old = create_test_zip(&[("SPT/user/mods/TestMod/package.json", b"old")]);
        let id = install_mod_from_archive(
            &crate::server_transition::test_publication(&dirs),
            &InstallRequest {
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
            },
        )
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
        let prepared = crate::server_transition::prepare_publication(prepared, &dirs, None)
            .await
            .unwrap();
        let db = Arc::new(parking_lot::Mutex::new(db));
        let observed_svm = svm.clone();
        let observed_db = db.clone();
        let observed_dirs = dirs.clone();
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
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
                assert_eq!(
                    db.list_pending_updates().unwrap().len(),
                    1,
                    "marker precedes replacement"
                );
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
    }

    #[test]
    fn update_uses_staging_so_failure_preserves_old_files() {
        let spt_dir = setup_spt_dir();
        let dirs = QumaDirs::from_legacy(spt_dir.path().to_path_buf());
        let db = Database::open_in_memory().unwrap();

        // Install v1
        let zip_v1 = create_test_zip(&[("SPT/user/mods/TestMod/package.json", b"{\"v\":\"1\"}")]);
        let db_id = install_mod_from_archive(
            &crate::server_transition::test_publication(&dirs),
            &InstallRequest {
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
            },
        )
        .unwrap();

        // Update to v2
        let zip_v2 = create_test_zip(&[
            ("SPT/user/mods/TestMod/package.json", b"{\"v\":\"2\"}"),
            ("SPT/user/mods/TestMod/new_file.ts", b"new"),
        ]);
        update_mod_from_archive(
            &crate::server_transition::test_publication(&dirs),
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

        let files = db.get_files_for_mod(db_id).unwrap();
        assert_eq!(files.len(), 2);

        let content =
            std::fs::read_to_string(spt_dir.path().join("SPT/user/mods/TestMod/package.json"))
                .unwrap();
        assert!(content.contains("\"v\":\"2\""));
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
        let db_id = install_mod_from_archive(
            &crate::server_transition::test_publication(&dirs),
            &InstallRequest {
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
            },
        )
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
            &crate::server_transition::test_publication(&dirs),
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
        let db_id = install_mod_from_archive(
            &crate::server_transition::test_publication(&dirs),
            &InstallRequest {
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
            },
        )
        .unwrap();

        assert!(spt_dir
            .path()
            .join("SPT/user/mods/TestMod/package.json")
            .exists());

        remove_mod_by_id(
            &crate::server_transition::test_publication(&dirs),
            &db,
            &dirs,
            &Config::default(),
            db_id,
        )
        .unwrap();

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

    fn assert_toggle_refuses_untracked_nested_shadow(disable: bool) {
        let root = tempfile::tempdir().unwrap();
        let dirs = QumaDirs::from_root(root.path().into());
        let db = Database::open_in_memory().unwrap();
        let config = Config::default();
        let tracked = "BepInEx/plugins/Toggle/tracked.dll";
        let extra = "BepInEx/plugins/Toggle/nested/extra.dll";
        let id = db
            .insert_mod(Some(100), Some(1), "Toggle", None, "1", "forge", None, None)
            .unwrap();
        db.insert_file(id, tracked, Some("tracked-hash"), Some(7))
            .unwrap();
        db.set_mod_disabled(id, !disable).unwrap();
        let source = if disable {
            dirs.mod_overlay()
        } else {
            dirs.disabled_dir()
        };
        for (relative, bytes) in [
            (tracked, b"tracked".as_slice()),
            (extra, b"untracked".as_slice()),
        ] {
            let path = source.join(relative);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, bytes).unwrap();
        }
        let stale = dirs.disabled_dir().join("BepInEx/plugins/Toggle/stale.dll");
        std::fs::create_dir_all(stale.parent().unwrap()).unwrap();
        std::fs::write(&stale, b"stale stash").unwrap();
        let legacy = db
            .insert_mod(Some(200), Some(1), "Legacy", None, "1", "forge", None, None)
            .unwrap();
        db.set_mod_disabled(legacy, true).unwrap();
        let old = "SPT_Runtime/user/mods/Legacy.disabled/config.json";
        db.insert_file(legacy, old, Some("legacy-hash"), Some(6))
            .unwrap();
        let old_path = dirs.spt_server.join(old);
        std::fs::create_dir_all(old_path.parent().unwrap()).unwrap();
        std::fs::write(&old_path, b"legacy").unwrap();
        let prepared = crate::server_transition::test_publication_with_consumer(&dirs);
        let shadow = dirs.headless_upper(1).join(extra);
        std::fs::create_dir_all(shadow.parent().unwrap()).unwrap();
        std::fs::write(&shadow, b"private extra").unwrap();

        let result = if disable {
            disable_mod(&prepared, &db, &dirs, &config, id)
        } else {
            enable_mod(&prepared, &db, &dirs, &config, id)
        };

        assert!(
            result.is_err(),
            "an untracked nested consumer shadow must refuse the whole directory move"
        );
        assert_eq!(std::fs::read(source.join(tracked)).unwrap(), b"tracked");
        assert_eq!(std::fs::read(source.join(extra)).unwrap(), b"untracked");
        assert_eq!(std::fs::read(&stale).unwrap(), b"stale stash");
        assert_eq!(std::fs::read(&shadow).unwrap(), b"private extra");
        assert_eq!(db.get_mod(id).unwrap().unwrap().disabled, !disable);
        assert_eq!(db.get_files_for_mod(id).unwrap()[0].file_path, tracked);
        assert_eq!(db.get_files_for_mod(legacy).unwrap()[0].file_path, old);
        assert_eq!(std::fs::read(old_path).unwrap(), b"legacy");
        assert!(!dirs
            .disabled_dir()
            .join("SPT_Runtime/user/mods/Legacy/config.json")
            .exists());
        assert_eq!(
            db.count_backups_for_mod(100).unwrap(),
            0,
            "preflight must run before auto-backup"
        );
    }

    #[test]
    fn disable_refuses_untracked_nested_publication_shadow_before_side_effects() {
        assert_toggle_refuses_untracked_nested_shadow(true);
    }

    #[test]
    fn enable_refuses_untracked_nested_publication_shadow_before_side_effects() {
        assert_toggle_refuses_untracked_nested_shadow(false);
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

        let db_id = install_mod_from_archive(
            &crate::server_transition::test_publication(&dirs),
            &InstallRequest {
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
            },
        )
        .unwrap();

        assert!(spt_dir
            .path()
            .join("SPT/user/mods/TestMod/package.json")
            .exists());
        assert!(!db.get_mod(db_id).unwrap().unwrap().disabled);

        // Disable
        disable_mod(
            &crate::server_transition::test_publication(&dirs),
            &db,
            &dirs,
            &Config::default(),
            db_id,
        )
        .unwrap();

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

        // Enable
        enable_mod(
            &crate::server_transition::test_publication(&dirs),
            &db,
            &dirs,
            &Config::default(),
            db_id,
        )
        .unwrap();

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

        let db_id = install_mod_from_archive(
            &crate::server_transition::test_publication(&dirs),
            &InstallRequest {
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
            },
        )
        .unwrap();

        assert!(spt_dir.path().join("BepInEx/plugins/loose.dll").exists());

        disable_mod(
            &crate::server_transition::test_publication(&dirs),
            &db,
            &dirs,
            &Config::default(),
            db_id,
        )
        .unwrap();

        assert!(!spt_dir.path().join("BepInEx/plugins/loose.dll").exists());
        assert!(spt_dir
            .path()
            .join("quartermaster/disabled/BepInEx/plugins/loose.dll")
            .exists());

        // DB paths stay canonical
        let files = db.get_files_for_mod(db_id).unwrap();
        assert_eq!(files[0].file_path, "BepInEx/plugins/loose.dll");

        enable_mod(
            &crate::server_transition::test_publication(&dirs),
            &db,
            &dirs,
            &Config::default(),
            db_id,
        )
        .unwrap();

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

        let db_id = install_mod_from_archive(
            &crate::server_transition::test_publication(&dirs),
            &InstallRequest {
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
            },
        )
        .unwrap();

        disable_mod(
            &crate::server_transition::test_publication(&dirs),
            &db,
            &dirs,
            &Config::default(),
            db_id,
        )
        .unwrap();
        let result = disable_mod(
            &crate::server_transition::test_publication(&dirs),
            &db,
            &dirs,
            &Config::default(),
            db_id,
        );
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
        let id_a = install_mod_from_archive(
            &crate::server_transition::test_publication(&dirs),
            &InstallRequest {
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
            },
        )
        .unwrap();

        // Install mod B with files under the same directory
        let zip_b = create_test_zip(&[("BepInEx/plugins/SharedDir/b.dll", b"mod b")]);
        let _id_b = install_mod_from_archive(
            &crate::server_transition::test_publication(&dirs),
            &InstallRequest {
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
            },
        )
        .unwrap();

        // Disable mod A — should not move mod B's file
        disable_mod(
            &crate::server_transition::test_publication(&dirs),
            &db,
            &dirs,
            &Config::default(),
            id_a,
        )
        .unwrap();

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
        let db_id = install_mod_from_archive(
            &crate::server_transition::test_publication(&dirs),
            &InstallRequest {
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
            },
        )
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
        let prepared = crate::server_transition::test_publication(&dirs);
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
    fn recover_clears_marker_when_no_new_files() {
        let spt_dir = setup_spt_dir();
        let dirs = QumaDirs::from_legacy(spt_dir.path().to_path_buf());
        let db = Database::open_in_memory().unwrap();

        // Install v1
        let zip_v1 = create_test_zip(&[("SPT/user/mods/TestMod/package.json", b"{\"v\":\"1\"}")]);
        let db_id = install_mod_from_archive(
            &crate::server_transition::test_publication(&dirs),
            &InstallRequest {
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
            },
        )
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
        let prepared = crate::server_transition::test_publication(&dirs);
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

        // Run recovery — should not error
        let prepared = crate::server_transition::test_publication(&dirs);
        recover_pending_updates(&prepared, &db, &dirs).unwrap();

        // Marker should be cleared
        assert!(db.list_pending_updates().unwrap().is_empty());
    }

    #[test]
    fn recover_rolls_back_partial_copy() {
        let spt_dir = setup_spt_dir();
        let dirs = QumaDirs::from_legacy(spt_dir.path().to_path_buf());
        let db = Database::open_in_memory().unwrap();

        // Install v1
        let zip_v1 = create_test_zip(&[("SPT/user/mods/TestMod/package.json", b"{\"v\":\"1\"}")]);
        let db_id = install_mod_from_archive(
            &crate::server_transition::test_publication(&dirs),
            &InstallRequest {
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
            },
        )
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

        // Run recovery
        let prepared = crate::server_transition::test_publication(&dirs);
        recover_pending_updates(&prepared, &db, &dirs).unwrap();

        // The partially-copied new_a.ts (not in old set) should be deleted
        assert!(!spt_dir.path().join(new_file_a_path).exists());

        // DB should still say v1
        let m = db.get_mod(db_id).unwrap().unwrap();
        assert_eq!(m.version, "1.0.0");

        // Pending marker should be cleared
        assert!(db.list_pending_updates().unwrap().is_empty());
    }

    #[test]
    fn recover_noop_when_no_pending_updates() {
        let spt_dir = setup_spt_dir();
        let dirs = QumaDirs::from_legacy(spt_dir.path().to_path_buf());
        let db = Database::open_in_memory().unwrap();

        // Should succeed with nothing to do
        let prepared = crate::server_transition::test_publication(&dirs);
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

        let db_id = install_mod_from_archive(
            &crate::server_transition::test_publication(&dirs),
            &InstallRequest {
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
            },
        )
        .unwrap();

        disable_mod(
            &crate::server_transition::test_publication(&dirs),
            &db,
            &dirs,
            &Config::default(),
            db_id,
        )
        .unwrap();
        assert!(spt_dir
            .path()
            .join("quartermaster/disabled/SPT/user/mods/TestMod/package.json")
            .exists());

        remove_mod_by_id(
            &crate::server_transition::test_publication(&dirs),
            &db,
            &dirs,
            &Config::default(),
            db_id,
        )
        .unwrap();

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
            migrate_disabled_to_stash(
                &crate::server_transition::test_publication(&dirs),
                &db,
                &dirs,
            )
            .unwrap();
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

        migrate_disabled_to_stash(
            &crate::server_transition::test_publication(&dirs),
            &db,
            &dirs,
        )
        .unwrap();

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
    fn disable_mod_handles_stash_collision() {
        let spt_dir = setup_spt_dir();
        let dirs = QumaDirs::from_legacy(spt_dir.path().to_path_buf());
        let db = Database::open_in_memory().unwrap();
        let zip = create_test_zip(&[("SPT/user/mods/TestMod/package.json", b"{}")]);

        let db_id = install_mod_from_archive(
            &crate::server_transition::test_publication(&dirs),
            &InstallRequest {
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
            },
        )
        .unwrap();

        // Pre-create stale stash entry
        let stale = spt_dir
            .path()
            .join("quartermaster/disabled/SPT/user/mods/TestMod");
        std::fs::create_dir_all(&stale).unwrap();
        std::fs::write(stale.join("old_file.txt"), b"stale").unwrap();

        // Disable should succeed despite collision
        disable_mod(
            &crate::server_transition::test_publication(&dirs),
            &db,
            &dirs,
            &Config::default(),
            db_id,
        )
        .unwrap();

        // Stale file should be gone, current file should be in stash
        assert!(!spt_dir
            .path()
            .join("quartermaster/disabled/SPT/user/mods/TestMod/old_file.txt")
            .exists());
        assert!(spt_dir
            .path()
            .join("quartermaster/disabled/SPT/user/mods/TestMod/package.json")
            .exists());
    }

    fn seed_legacy_disabled_update(db: &Database, dirs: &QumaDirs, addon: bool) -> i64 {
        let parent = db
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
        db.set_mod_disabled(parent, true).unwrap();
        let id = if addon {
            // Standalone addon migration requires a disabled mod; keep that prerequisite real.
            let old = "SPT/user/mods/Parent.disabled/package.json";
            let path = dirs.spt_server.join(old);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, b"parent config").unwrap();
            db.insert_file(
                parent,
                old,
                Some(&crate::spt::mods::compute_hash_public(b"parent config")),
                Some(13),
            )
            .unwrap();
            let id = db
                .insert_addon(300, parent, 200, "Addon", None, "1.0.0", None)
                .unwrap();
            db.set_addon_disabled(id, true).unwrap();
            id
        } else {
            parent
        };
        for (name, bytes) in [("keep.dll", b"old keep"), ("obsolete.dll", b"obsolete")] {
            let old = format!("BepInEx/plugins/TestMod.disabled/{name}");
            let path = dirs.spt_server.join(&old);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, bytes).unwrap();
            let hash = crate::spt::mods::compute_hash_public(bytes);
            if addon {
                db.insert_addon_file(id, &old, Some(&hash), Some(bytes.len() as i64))
                    .unwrap();
            } else {
                db.insert_file(id, &old, Some(&hash), Some(bytes.len() as i64))
                    .unwrap();
            }
        }
        for (root, bytes) in [
            (dirs.mod_overlay(), b"unknown shared".as_slice()),
            (dirs.disabled_dir(), b"unknown stash".as_slice()),
        ] {
            let path = root.join("BepInEx/plugins/Unrelated/sentinel.dll");
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, bytes).unwrap();
        }
        id
    }

    fn assert_legacy_update_sentinels(dirs: &QumaDirs) {
        assert_eq!(
            std::fs::read(
                dirs.mod_overlay()
                    .join("BepInEx/plugins/Unrelated/sentinel.dll")
            )
            .unwrap(),
            b"unknown shared"
        );
        assert_eq!(
            std::fs::read(
                dirs.disabled_dir()
                    .join("BepInEx/plugins/Unrelated/sentinel.dll")
            )
            .unwrap(),
            b"unknown stash"
        );
    }

    fn assert_legacy_disabled_update_succeeded(
        prepared: &crate::server_transition::PreparedPublication,
        db: &Database,
        dirs: &QumaDirs,
        id: i64,
        addon: bool,
    ) {
        let mut files = if addon {
            let item = db.get_addon(id).unwrap().unwrap();
            assert_eq!(item.version, "2.0.0");
            assert_eq!(item.forge_version_id, 201);
            assert_eq!(item.mod_version_constraint.as_deref(), Some(">=1.0.0"));
            assert!(item.disabled);
            let parent = db.get_mod(item.parent_mod_id).unwrap().unwrap();
            assert!(parent.disabled);
            assert_eq!(parent.version, "1.0.0");
            assert_eq!(
                db.get_files_for_mod(parent.id).unwrap()[0].file_path,
                "SPT/user/mods/Parent/package.json"
            );
            assert_eq!(
                std::fs::read(
                    dirs.disabled_dir()
                        .join("SPT/user/mods/Parent/package.json")
                )
                .unwrap(),
                b"parent config"
            );
            db.get_files_for_addon(id).unwrap()
        } else {
            let item = db.get_mod(id).unwrap().unwrap();
            assert_eq!(item.version, "2.0.0");
            assert_eq!(item.forge_version_id, Some(201));
            assert!(item.disabled);
            db.get_files_for_mod(id).unwrap()
        };
        files.sort_by(|a, b| a.file_path.cmp(&b.file_path));
        let wanted: [(&str, &[u8]); 2] = [
            ("BepInEx/plugins/TestMod/keep.dll", b"new keep"),
            ("BepInEx/plugins/TestMod/new.dll", b"new file"),
        ];
        assert_eq!(files.len(), wanted.len());
        for (file, (path, bytes)) in files.iter().zip(wanted) {
            assert_eq!(file.file_path, path);
            assert_eq!(
                file.file_hash,
                Some(crate::spt::mods::compute_hash_public(bytes))
            );
            assert_eq!(file.file_size, Some(bytes.len() as i64));
            assert_eq!(
                std::fs::read(dirs.disabled_dir().join(path)).unwrap(),
                bytes
            );
            assert!(!dirs.mod_overlay().join(path).exists());
        }
        for old in [
            "BepInEx/plugins/TestMod.disabled/keep.dll",
            "BepInEx/plugins/TestMod.disabled/obsolete.dll",
        ] {
            assert!(
                !dirs.spt_server.join(old).exists(),
                "legacy source did not migrate: {old}"
            );
        }
        assert!(db.list_pending_updates().unwrap().is_empty());
        let obsolete = "BepInEx/plugins/TestMod/obsolete.dll";
        let stale_in_stash = dirs.disabled_dir().join(obsolete).try_exists().unwrap();

        // Enable even on the buggy source, so whole-directory mod resurrection is exercised.
        if addon {
            enable_addon(prepared, db, dirs, &Config::default(), id).unwrap();
            assert!(!db.get_addon(id).unwrap().unwrap().disabled);
        } else {
            enable_mod(prepared, db, dirs, &Config::default(), id).unwrap();
            assert!(!db.get_mod(id).unwrap().unwrap().disabled);
        }
        for (path, bytes) in wanted {
            assert_eq!(std::fs::read(dirs.mod_overlay().join(path)).unwrap(), bytes);
            assert!(!dirs.disabled_dir().join(path).exists());
        }
        assert_legacy_update_sentinels(dirs);
        let published_obsolete = dirs.mod_overlay().join(obsolete).try_exists().unwrap();
        assert!(
            !stale_in_stash,
            "update succeeded but left canonical obsolete.dll in stash; obsolete published after enable: {published_obsolete}"
        );
        assert!(!published_obsolete, "enable republished an obsolete DLL");
        assert!(!dirs.disabled_dir().join(obsolete).exists());
    }

    #[test]
    fn legacy_disabled_update_sync_mod_removes_obsolete_before_enable() {
        let root = setup_spt_dir();
        let dirs = QumaDirs::from_legacy(root.path().into());
        let prepared = crate::server_transition::test_publication(&dirs);
        let db = Database::open_in_memory().unwrap();
        let id = seed_legacy_disabled_update(&db, &dirs, false);
        let archive = create_test_zip(&[
            ("BepInEx/plugins/TestMod/keep.dll", b"new keep"),
            ("BepInEx/plugins/TestMod/new.dll", b"new file"),
        ]);
        update_mod_from_archive(
            &prepared,
            &db,
            &dirs,
            &Config::default(),
            id,
            Some(201),
            "2.0.0",
            archive.path(),
            None,
        )
        .expect("legacy disabled mod update must succeed before stale-byte assertions");
        assert_legacy_disabled_update_succeeded(&prepared, &db, &dirs, id, false);
    }

    #[test]
    fn legacy_disabled_update_sync_addon_removes_obsolete_before_enable() {
        let root = setup_spt_dir();
        let dirs = QumaDirs::from_legacy(root.path().into());
        let prepared = crate::server_transition::test_publication(&dirs);
        let db = Database::open_in_memory().unwrap();
        let id = seed_legacy_disabled_update(&db, &dirs, true);
        let archive = create_test_zip(&[
            ("BepInEx/plugins/TestMod/keep.dll", b"new keep"),
            ("BepInEx/plugins/TestMod/new.dll", b"new file"),
        ]);
        update_addon_from_archive(
            &prepared,
            &db,
            &dirs,
            &Config::default(),
            id,
            201,
            "2.0.0",
            Some(">=1.0.0"),
            archive.path(),
        )
        .expect("legacy disabled addon update must succeed before stale-byte assertions");
        assert_legacy_disabled_update_succeeded(&prepared, &db, &dirs, id, true);
    }

    #[tokio::test]
    async fn legacy_disabled_update_async_mod_removes_obsolete_before_enable() {
        let root = setup_spt_dir();
        let dirs = QumaDirs::from_legacy(root.path().into());
        let prepared = crate::server_transition::test_publication(&dirs);
        let db = Database::open_in_memory().unwrap();
        let id = seed_legacy_disabled_update(&db, &dirs, false);
        let archive = create_test_zip(&[
            ("BepInEx/plugins/TestMod/keep.dll", b"new keep"),
            ("BepInEx/plugins/TestMod/new.dll", b"new file"),
        ]);
        let staging = staging_tempdir(&dirs).unwrap();
        let extracted = crate::spt::mods::extract_mod_for_layout(
            archive.path(),
            staging.path(),
            crate::spt::layout::detect_layout(&dirs.spt_server).unwrap(),
        )
        .unwrap();
        let db = Arc::new(parking_lot::Mutex::new(db));
        apply_mod_update(
            prepared.clone(),
            db.clone(),
            dirs.clone(),
            Config::default(),
            staging.path().into(),
            extracted,
            id,
            201,
            "2.0.0".into(),
        )
        .await
        .expect("legacy disabled async mod update must complete all three phases");
        assert_legacy_disabled_update_succeeded(&prepared, &db.lock(), &dirs, id, false);
    }

    #[tokio::test]
    async fn legacy_disabled_update_async_addon_removes_obsolete_before_enable() {
        let root = setup_spt_dir();
        let dirs = QumaDirs::from_legacy(root.path().into());
        let prepared = crate::server_transition::test_publication(&dirs);
        let db = Database::open_in_memory().unwrap();
        let id = seed_legacy_disabled_update(&db, &dirs, true);
        let archive = create_test_zip(&[
            ("BepInEx/plugins/TestMod/keep.dll", b"new keep"),
            ("BepInEx/plugins/TestMod/new.dll", b"new file"),
        ]);
        let staging = staging_tempdir(&dirs).unwrap();
        let extracted = crate::spt::mods::extract_mod_for_layout(
            archive.path(),
            staging.path(),
            crate::spt::layout::detect_layout(&dirs.spt_server).unwrap(),
        )
        .unwrap();
        let db = Arc::new(parking_lot::Mutex::new(db));
        apply_addon_update(
            prepared.clone(),
            db.clone(),
            dirs.clone(),
            Config::default(),
            staging.path().into(),
            extracted,
            id,
            201,
            "2.0.0".into(),
            Some(">=1.0.0".into()),
            300,
        )
        .await
        .expect("legacy disabled async addon update must complete all three phases");
        assert_legacy_disabled_update_succeeded(&prepared, &db.lock(), &dirs, id, true);
    }

    #[tokio::test]
    async fn legacy_disabled_update_async_mod_marker_uses_canonical_old_paths() {
        let root = setup_spt_dir();
        let dirs = QumaDirs::from_legacy(root.path().into());
        let prepared = crate::server_transition::test_publication(&dirs);
        let db = Database::open_in_memory().unwrap();
        let id = seed_legacy_disabled_update(&db, &dirs, false);
        let archive = create_test_zip(&[
            ("BepInEx/plugins/TestMod/keep.dll", b"new keep"),
            ("BepInEx/plugins/TestMod/new.dll", b"new file"),
        ]);
        let staging = staging_tempdir(&dirs).unwrap();
        let extracted = crate::spt::mods::extract_mod_for_layout(
            archive.path(),
            staging.path(),
            crate::spt::layout::detect_layout(&dirs.spt_server).unwrap(),
        )
        .unwrap();
        let db = Arc::new(parking_lot::Mutex::new(db));
        let error = apply_mod_update_with_swap(
            prepared.clone(),
            db.clone(),
            dirs.clone(),
            Config::default(),
            staging.path().into(),
            extracted,
            id,
            201,
            "2.0.0".into(),
            |_, _, _| anyhow::bail!("R1: stop at mod swap after pending marker"),
        )
        .await
        .expect_err("existing swap seam must retain a real pending marker");
        assert_eq!(
            error.to_string(),
            "R1: stop at mod swap after pending marker"
        );
        let db = db.lock();
        let item = db.get_mod(id).unwrap().unwrap();
        assert_eq!(item.version, "1.0.0");
        assert_eq!(item.forge_version_id, Some(200));
        assert!(item.disabled);
        let mut inventory: Vec<_> = db
            .get_files_for_mod(id)
            .unwrap()
            .into_iter()
            .map(|file| file.file_path)
            .collect();
        inventory.sort();
        assert_eq!(
            inventory,
            [
                "BepInEx/plugins/TestMod/keep.dll",
                "BepInEx/plugins/TestMod/obsolete.dll"
            ]
        );
        for (name, bytes) in [("keep.dll", b"old keep"), ("obsolete.dll", b"obsolete")] {
            assert_eq!(
                std::fs::read(
                    dirs.disabled_dir()
                        .join(format!("BepInEx/plugins/TestMod/{name}"))
                )
                .unwrap(),
                bytes
            );
            assert!(!dirs
                .spt_server
                .join(format!("BepInEx/plugins/TestMod.disabled/{name}"))
                .exists());
        }
        assert!(!dirs
            .disabled_dir()
            .join("BepInEx/plugins/TestMod/new.dll")
            .exists());
        assert!(!dirs.mod_overlay().join("BepInEx/plugins/TestMod").exists());
        assert_legacy_update_sentinels(&dirs);
        let pending = db.list_pending_updates().unwrap();
        assert_eq!(
            pending.len(),
            1,
            "must reach marker insertion, not fail preflight or migration"
        );
        let marker = &pending[0];
        assert_eq!(marker.mod_db_id, id);
        assert_eq!(marker.item_type, "mod");
        assert_eq!(marker.version_id, 201);
        assert_eq!(marker.version_str, "2.0.0");
        assert_eq!(marker.forge_addon_id, None);
        let mut old_paths: Vec<String> = serde_json::from_str(&marker.old_file_paths).unwrap();
        old_paths.sort();
        assert_eq!(
            old_paths,
            [
                "BepInEx/plugins/TestMod/keep.dll",
                "BepInEx/plugins/TestMod/obsolete.dll"
            ],
            "pending_updates.old_file_paths must describe canonical migrated originals"
        );
    }

    #[tokio::test]
    async fn legacy_disabled_update_async_addon_marker_uses_canonical_old_paths() {
        let root = setup_spt_dir();
        let dirs = QumaDirs::from_legacy(root.path().into());
        let prepared = crate::server_transition::test_publication(&dirs);
        let db = Database::open_in_memory().unwrap();
        let id = seed_legacy_disabled_update(&db, &dirs, true);
        let archive = create_test_zip(&[
            ("BepInEx/plugins/TestMod/keep.dll", b"new keep"),
            ("BepInEx/plugins/TestMod/new.dll", b"new file"),
        ]);
        let staging = staging_tempdir(&dirs).unwrap();
        let extracted = crate::spt::mods::extract_mod_for_layout(
            archive.path(),
            staging.path(),
            crate::spt::layout::detect_layout(&dirs.spt_server).unwrap(),
        )
        .unwrap();
        // Lose actual extracted sources deterministically, before the real swap, not via a failpoint.
        for file in &extracted {
            std::fs::remove_file(staging.path().join(&file.path)).unwrap();
        }
        let db = Arc::new(parking_lot::Mutex::new(db));
        let error = apply_addon_update(
            prepared.clone(),
            db.clone(),
            dirs.clone(),
            Config::default(),
            staging.path().into(),
            extracted,
            id,
            201,
            "2.0.0".into(),
            Some(">=1.0.0".into()),
            300,
        )
        .await
        .expect_err("missing staged sources must fail after marker insertion");
        assert_eq!(
            error
                .downcast_ref::<std::io::Error>()
                .expect("real missing-source I/O failure")
                .kind(),
            std::io::ErrorKind::NotFound
        );
        let db = db.lock();
        let item = db.get_addon(id).unwrap().unwrap();
        assert_eq!(item.version, "1.0.0");
        assert_eq!(item.forge_version_id, 200);
        assert_eq!(item.mod_version_constraint, None);
        assert!(item.disabled);
        assert!(db.get_mod(item.parent_mod_id).unwrap().unwrap().disabled);
        assert_eq!(
            db.get_files_for_mod(item.parent_mod_id).unwrap()[0].file_path,
            "SPT/user/mods/Parent/package.json"
        );
        assert_eq!(
            std::fs::read(
                dirs.disabled_dir()
                    .join("SPT/user/mods/Parent/package.json")
            )
            .unwrap(),
            b"parent config"
        );
        let mut inventory: Vec<_> = db
            .get_files_for_addon(id)
            .unwrap()
            .into_iter()
            .map(|file| file.file_path)
            .collect();
        inventory.sort();
        assert_eq!(
            inventory,
            [
                "BepInEx/plugins/TestMod/keep.dll",
                "BepInEx/plugins/TestMod/obsolete.dll"
            ]
        );
        for (name, bytes) in [("keep.dll", b"old keep"), ("obsolete.dll", b"obsolete")] {
            assert_eq!(
                std::fs::read(
                    dirs.disabled_dir()
                        .join(format!("BepInEx/plugins/TestMod/{name}"))
                )
                .unwrap(),
                bytes
            );
            assert!(!dirs
                .spt_server
                .join(format!("BepInEx/plugins/TestMod.disabled/{name}"))
                .exists());
        }
        assert!(!dirs
            .disabled_dir()
            .join("BepInEx/plugins/TestMod/new.dll")
            .exists());
        assert!(!dirs.mod_overlay().join("BepInEx/plugins/TestMod").exists());
        assert_legacy_update_sentinels(&dirs);
        let pending = db.list_pending_updates().unwrap();
        assert_eq!(
            pending.len(),
            1,
            "must reach marker insertion, not fail preflight or migration"
        );
        let marker = &pending[0];
        assert_eq!(marker.mod_db_id, id);
        assert_eq!(marker.item_type, "addon");
        assert_eq!(marker.version_id, 201);
        assert_eq!(marker.version_str, "2.0.0");
        assert_eq!(marker.forge_addon_id, Some(300));
        let mut old_paths: Vec<String> = serde_json::from_str(&marker.old_file_paths).unwrap();
        old_paths.sort();
        assert_eq!(
            old_paths,
            [
                "BepInEx/plugins/TestMod/keep.dll",
                "BepInEx/plugins/TestMod/obsolete.dll"
            ],
            "pending_updates.old_file_paths must describe canonical migrated originals"
        );
    }

    #[test]
    fn update_disabled_mod_updates_in_stash() {
        let spt_dir = setup_spt_dir();
        let dirs = QumaDirs::from_legacy(spt_dir.path().to_path_buf());
        let db = Database::open_in_memory().unwrap();
        let zip_v1 = create_test_zip(&[("SPT/user/mods/TestMod/package.json", b"{\"v\":\"1\"}")]);

        let db_id = install_mod_from_archive(
            &crate::server_transition::test_publication(&dirs),
            &InstallRequest {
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
            },
        )
        .unwrap();

        disable_mod(
            &crate::server_transition::test_publication(&dirs),
            &db,
            &dirs,
            &Config::default(),
            db_id,
        )
        .unwrap();

        // Update while disabled
        let zip_v2 = create_test_zip(&[
            ("SPT/user/mods/TestMod/package.json", b"{\"v\":\"2\"}"),
            ("SPT/user/mods/TestMod/new_file.ts", b"new"),
        ]);
        update_mod_from_archive(
            &crate::server_transition::test_publication(&dirs),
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
        migrate_disabled_to_stash(
            &crate::server_transition::test_publication(&dirs),
            &db,
            &dirs,
        )
        .unwrap();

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

        let db_id = install_mod_from_archive(
            &crate::server_transition::test_publication(&dirs),
            &InstallRequest {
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
            },
        )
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
