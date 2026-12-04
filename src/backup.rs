use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use rand::RngExt;
use serde::{Deserialize, Serialize};

use crate::db::mods::InstalledFile;
use crate::dirs::QumaDirs;

/// Manifest entry for a single mod in a full backup.
#[derive(Debug, Serialize, Deserialize)]
struct ManifestMod {
    forge_mod_id: Option<i64>,
    forge_version_id: Option<i64>,
    name: String,
    slug: Option<String>,
    version: String,
    file_paths: Vec<String>,
}

/// Manifest entry for a single addon in a full backup.
#[derive(Debug, Serialize, Deserialize)]
struct ManifestAddon {
    forge_addon_id: i64,
    parent_forge_mod_id: Option<i64>,
    forge_version_id: i64,
    name: String,
    slug: Option<String>,
    version: String,
    mod_version_constraint: Option<String>,
    file_paths: Vec<String>,
}

/// Manifest written into every full backup, recording which mods and files
/// existed at backup time so we can reconstruct the DB state on restore.
#[derive(Debug, Serialize, Deserialize)]
struct BackupManifest {
    mods: Vec<ManifestMod>,
    #[serde(default)]
    addons: Vec<ManifestAddon>,
}

/// Generate a backup ID from the current UTC timestamp.
/// Format: `YYYYMMDDTHHMMSS` (15 characters).
pub fn generate_backup_id() -> String {
    chrono::Utc::now().format("%Y%m%dT%H%M%S").to_string()
}

/// Generate a unique backup ID within `base_dir`, appending a numeric suffix
/// if the timestamp-based directory already exists.
fn unique_backup_id(base_dir: &Path) -> String {
    let id = generate_backup_id();
    if !base_dir.join(&id).exists() {
        return id;
    }
    for suffix in 1..100 {
        let candidate = format!("{id}_{suffix}");
        if !base_dir.join(&candidate).exists() {
            return candidate;
        }
    }
    format!("{id}_{}", rand::rng().random::<u16>())
}

/// Resolve the backup directory path from dirs and config.
///
/// Validates that the resolved path is safe to prevent path
/// traversal via crafted `backup_dir` config values.
pub fn resolve_backup_dir(dirs: &QumaDirs, config: &crate::config::Config) -> Result<PathBuf> {
    let backup_dir = &config.backup.backup_dir;
    if Path::new(backup_dir).is_absolute() {
        anyhow::bail!("backup_dir must be a relative path (got absolute: {backup_dir})");
    }
    for component in Path::new(backup_dir).components() {
        if matches!(component, std::path::Component::ParentDir) {
            anyhow::bail!("backup_dir must not contain '..' components");
        }
    }
    Ok(dirs.backup_dir(backup_dir))
}

/// Copy a list of tracked files from `base_dir` into a backup `dest` directory,
/// preserving relative paths. Returns the total size of successfully copied files.
fn copy_files_to_backup(files: &[InstalledFile], base_dir: &Path, dest: &Path) -> Result<i64> {
    let mut total_size: i64 = 0;
    for file in files {
        let src = base_dir.join(&file.file_path);
        let dst = dest.join(&file.file_path);
        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent)?;
        }
        if src.exists() {
            std::fs::copy(&src, &dst)
                .with_context(|| format!("failed to copy {} to backup", src.display()))?;
            total_size += file.file_size.unwrap_or(0);
        } else {
            tracing::warn!(path = %file.file_path, "backup: source file missing, skipping");
        }
    }
    Ok(total_size)
}

/// Copy a list of tracked files into a backup directory under a `subdir` prefix,
/// collecting the relative paths of files that were actually copied.
/// Returns `(total_size, copied_file_paths)`.
fn copy_files_for_manifest(
    files: &[InstalledFile],
    base_dir: &Path,
    dest_subdir: &Path,
) -> Result<(i64, Vec<String>)> {
    let mut total_size: i64 = 0;
    let mut file_paths: Vec<String> = Vec::new();
    for file in files {
        let src = base_dir.join(&file.file_path);
        let dst = dest_subdir.join(&file.file_path);
        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent)?;
        }
        if src.exists() {
            std::fs::copy(&src, &dst)?;
            total_size += file.file_size.unwrap_or(0);
            file_paths.push(file.file_path.clone());
        }
    }
    Ok((total_size, file_paths))
}

/// Restore files from a backup manifest entry into `dst_root`, computing hashes
/// and recording each file via the provided `record_file` callback.
fn restore_manifest_files(
    rel_paths: &[String],
    src_dir: &Path,
    dst_root: &Path,
    mut record_file: impl FnMut(&str, &str, i64) -> Result<()>,
) -> Result<()> {
    for rel_path in rel_paths {
        let src = src_dir.join(rel_path);
        if !src.exists() {
            tracing::warn!(path = %rel_path, "manifest file missing from backup, skipping");
            continue;
        }
        let dst = dst_root.join(rel_path);
        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::copy(&src, &dst)?;

        let content = std::fs::read(&dst)?;
        let hash = crate::spt::mods::compute_hash_public(&content);
        let size = content.len() as i64;
        record_file(rel_path, &hash, size)?;
    }
    Ok(())
}

/// Back up a single mod's files to the backup directory.
///
/// Copies all files tracked in the database for the given mod, records the backup
/// in the DB, and enforces per-mod retention limits.
///
/// Returns the database ID of the new backup record.
pub fn backup_mod(
    db: &crate::db::Database,
    dirs: &QumaDirs,
    config: &crate::config::Config,
    mod_db_id: i64,
    trigger: &str,
) -> Result<i64> {
    let mod_info = db
        .get_mod(mod_db_id)?
        .ok_or_else(|| anyhow::anyhow!("mod {mod_db_id} not found"))?;

    let files = db.get_files_for_mod(mod_db_id)?;

    // Also get addon files for this mod
    let addons = db.list_addons_for_mod(mod_db_id)?;

    let backup_dir = resolve_backup_dir(dirs, config)?;
    let mod_backup_dir = backup_dir.join("mods").join(
        mod_info
            .forge_mod_id
            .map(|id| id.to_string())
            .unwrap_or_else(|| mod_info.id.to_string()),
    );
    std::fs::create_dir_all(&mod_backup_dir)
        .with_context(|| format!("failed to create backup dir: {}", mod_backup_dir.display()))?;

    let bid = unique_backup_id(&mod_backup_dir);
    let dest = mod_backup_dir.join(&bid);

    let base_dir = crate::ops::resolve_mod_root(dirs, mod_info.disabled);
    let mut total_size = copy_files_to_backup(&files, &base_dir, &dest)?;
    // For addon files, only use stash if the addon itself is disabled.
    // Disabling a parent mod does NOT move addon files — they stay at
    // canonical paths unless the addon is independently disabled.
    for addon in &addons {
        let addon_files = db.get_files_for_addon(addon.id)?;
        let addon_base = crate::ops::resolve_mod_root(dirs, addon.disabled);
        total_size += copy_files_to_backup(&addon_files, &addon_base, &dest)?;
    }

    let backup_path = dest
        .strip_prefix(&dirs.root)
        .context("backup path not under root")?
        .to_string_lossy()
        .to_string();

    let backup_db_id = db.insert_backup(
        "mod",
        trigger,
        &bid,
        Some(mod_db_id),
        mod_info.forge_mod_id,
        mod_info.forge_version_id,
        Some(&mod_info.name),
        mod_info.slug.as_deref(),
        Some(&mod_info.version),
        &backup_path,
        Some(total_size),
    )?;

    let addon_file_count: usize = addons
        .iter()
        .map(|a| db.get_files_for_addon(a.id).unwrap_or_default().len())
        .sum();
    tracing::info!(
        mod_db_id,
        backup_id = %bid,
        file_count = files.len() + addon_file_count,
        total_size,
        "mod backed up"
    );

    if let Some(forge_mod_id) = mod_info.forge_mod_id {
        enforce_retention_mod(db, dirs, config, forge_mod_id)?;
    }

    Ok(backup_db_id)
}

/// Back up all installed mods, addons, player profiles, and the Quartermaster config file.
///
/// Creates a single "full" backup containing:
/// 1. All files for every installed mod (under `mods/`)
/// 2. All files for every installed addon (under `mods/`)
/// 3. All `.json` profile files from `user/profiles/` (under `profiles/`)
/// 4. The `quartermaster.toml` config file
///
/// Returns the database ID of the new backup record.
pub fn backup_full(
    db: &crate::db::Database,
    dirs: &QumaDirs,
    config: &crate::config::Config,
) -> Result<i64> {
    let profiles = crate::spt::profile_store::ProfileReader::open(dirs)?;
    let backup_dir = resolve_backup_dir(dirs, config)?;
    let full_dir = backup_dir.join("full");
    std::fs::create_dir_all(&full_dir)?;
    let bid = unique_backup_id(&full_dir);
    let dest = full_dir.join(&bid);
    std::fs::create_dir_all(&dest)?;

    let mut total_size: i64 = 0;
    let mut manifest_mods: Vec<ManifestMod> = Vec::new();
    let mut manifest_addons: Vec<ManifestAddon> = Vec::new();

    // 1. Copy all mod files and build manifest
    let mods_dest = dest.join("mods");
    let mods = db.list_mods()?;
    for m in &mods {
        let files = db.get_files_for_mod(m.id)?;
        let base = crate::ops::resolve_mod_root(dirs, m.disabled);
        let (size, file_paths) = copy_files_for_manifest(&files, &base, &mods_dest)?;
        total_size += size;
        manifest_mods.push(ManifestMod {
            forge_mod_id: m.forge_mod_id,
            forge_version_id: m.forge_version_id,
            name: m.name.clone(),
            slug: m.slug.clone(),
            version: m.version.clone(),
            file_paths,
        });
    }

    // 2. Copy all addon files and build manifest
    let all_addons = db.list_addons()?;
    for addon in &all_addons {
        // Look up the parent mod to get its forge_mod_id
        let parent_mod = db
            .get_mod(addon.parent_mod_id)?
            .ok_or_else(|| anyhow::anyhow!("addon parent mod {} not found", addon.parent_mod_id))?;

        let addon_files = db.get_files_for_addon(addon.id)?;
        let addon_base = crate::ops::resolve_mod_root(dirs, addon.disabled);
        let (size, file_paths) = copy_files_for_manifest(&addon_files, &addon_base, &mods_dest)?;
        total_size += size;
        manifest_addons.push(ManifestAddon {
            forge_addon_id: addon.forge_addon_id,
            parent_forge_mod_id: parent_mod.forge_mod_id,
            forge_version_id: addon.forge_version_id,
            name: addon.name.clone(),
            slug: addon.slug.clone(),
            version: addon.version.clone(),
            mod_version_constraint: addon.mod_version_constraint.clone(),
            file_paths,
        });
    }

    // Write manifest so restore can reconstruct DB state for removed mods/addons
    let manifest = BackupManifest {
        mods: manifest_mods,
        addons: manifest_addons,
    };
    let manifest_json =
        serde_json::to_string_pretty(&manifest).context("failed to serialize backup manifest")?;
    std::fs::write(dest.join("manifest.json"), manifest_json)
        .context("failed to write backup manifest")?;

    // 3. Copy the visible profile union, keeping only one source file open at a time.
    let profiles_dst = dest.join("profiles");
    std::fs::create_dir_all(&profiles_dst)?;
    for name in profiles.candidate_names()? {
        let Some(mut source) = profiles.read(Path::new(&name))? else {
            continue;
        };
        let mut target = std::fs::File::create(profiles_dst.join(name))?;
        target.set_permissions(source.metadata()?.permissions())?;
        total_size += i64::try_from(std::io::copy(&mut source, &mut target)?)
            .context("profile backup size exceeds supported range")?;
    }

    // 4. Copy config
    let config_src = dirs.config_path();
    if config_src.exists() {
        std::fs::copy(&config_src, dest.join("quartermaster.toml"))?;
    }

    let backup_path = dest
        .strip_prefix(&dirs.root)
        .context("backup path not under root")?
        .to_string_lossy()
        .to_string();
    let backup_db_id = db.insert_backup(
        "full",
        "manual",
        &bid,
        None,
        None,
        None,
        None,
        None,
        None,
        &backup_path,
        Some(total_size),
    )?;

    tracing::info!(backup_id = %bid, mod_count = mods.len(), total_size, "full backup created");

    enforce_retention_full(db, dirs, config)?;

    Ok(backup_db_id)
}

/// Hook for automatic mod backup before updates/removals.
///
/// When `config.backup.auto_backup` is true, attempts to back up the mod.
/// If the backup fails and `config.backup.require_backup` is true, the error
/// propagates (blocking the operation). Otherwise, the error is logged and
/// swallowed so the operation can proceed.
pub fn auto_backup_mod(
    db: &crate::db::Database,
    dirs: &QumaDirs,
    config: &crate::config::Config,
    mod_db_id: i64,
    trigger: &str,
) -> Result<()> {
    if !config.backup.auto_backup {
        return Ok(());
    }
    match backup_mod(db, dirs, config, mod_db_id, trigger) {
        Ok(_) => Ok(()),
        Err(e) => {
            if config.backup.require_backup {
                Err(e).with_context(|| "auto-backup failed and require_backup is enabled")
            } else {
                tracing::warn!(mod_db_id, err = %e, "auto-backup failed, continuing");
                Ok(())
            }
        }
    }
}

/// Restore a single mod from a mod-type backup.
///
/// Looks up the backup record, locates the backup files on disk, deletes the
/// mod's current files (if the mod still exists), copies the backup files back
/// into the SPT directory, re-records them in the database, and marks the
/// backup as restored.
///
/// If the mod was previously removed, re-inserts it from the backup metadata.
pub fn restore_mod_backup(
    prepared: &crate::server_transition::PreparedPublication,
    db: &crate::db::Database,
    dirs: &QumaDirs,
    _config: &crate::config::Config,
    backup_db_id: i64,
) -> Result<()> {
    prepared.validate(dirs)?;
    let backup = db
        .get_backup(backup_db_id)?
        .ok_or_else(|| anyhow::anyhow!("backup {backup_db_id} not found"))?;

    if backup.backup_type != "mod" {
        anyhow::bail!("backup {} is a full backup, not a mod backup", backup_db_id);
    }

    let forge_mod_id = backup
        .forge_mod_id
        .ok_or_else(|| anyhow::anyhow!("mod backup missing forge_mod_id"))?;

    let backup_files_dir = dirs.root.join(&backup.backup_path);
    if !backup_files_dir.exists() {
        anyhow::bail!("backup directory missing: {}", backup_files_dir.display());
    }

    preflight_restore_payload(prepared, dirs, &backup_files_dir, std::iter::empty())?;
    if let Some(current) = db.get_mod_by_forge_id(forge_mod_id)? {
        preflight_restore_deletions(prepared, db, dirs, std::slice::from_ref(&current), false)?;
    }
    crate::ops::migrate_disabled_to_stash(prepared, db, dirs)?;

    // Wrap all DB mutations in a single transaction
    let tx = db.begin_transaction()?;

    // Find or re-create the mod row
    let mod_db_id = match db.get_mod_by_forge_id(forge_mod_id)? {
        Some(existing) => {
            // Delete current files from disk and DB
            let current_files = db.get_files_for_mod(existing.id)?;
            let paths: Vec<String> = current_files.into_iter().map(|f| f.file_path).collect();
            let delete_root = crate::ops::resolve_mod_root(dirs, existing.disabled);
            crate::spt::mods::delete_mod_files(&delete_root, &paths)?;
            db.delete_files_for_mod(existing.id)?;
            existing.id
        }
        None => {
            // Re-insert mod from backup metadata
            let name = backup
                .mod_name
                .as_deref()
                .ok_or_else(|| anyhow::anyhow!("backup missing mod_name"))?;
            let version_id = backup
                .forge_version_id
                .ok_or_else(|| anyhow::anyhow!("backup missing forge_version_id"))?;
            let version = backup
                .mod_version
                .as_deref()
                .ok_or_else(|| anyhow::anyhow!("backup missing mod_version"))?;
            db.insert_mod(
                Some(forge_mod_id),
                Some(version_id),
                name,
                backup.mod_slug.as_deref(),
                version,
                "forge",
                None,
                None,
            )?
        }
    };

    // Publish backup files to the shared mod layer and record them
    let mut restored_count = 0u64;
    copy_backup_tree_and_record(
        db,
        &dirs.mod_overlay(),
        &backup_files_dir,
        &backup_files_dir,
        mod_db_id,
        &mut restored_count,
    )?;

    // Update mod version to the backup's version
    if let (Some(version_id), Some(version)) =
        (backup.forge_version_id, backup.mod_version.as_deref())
    {
        db.update_mod(mod_db_id, version_id, version)?;
    }

    // Restored files are placed at canonical paths (enabled state)
    db.set_mod_disabled(mod_db_id, false)?;

    db.set_backup_restored(backup_db_id)?;
    tx.commit()?;

    tracing::info!(
        backup_db_id,
        mod_db_id,
        restored_count,
        "mod restored from backup"
    );

    Ok(())
}

/// Restore all mods, profiles, and config from a full backup.
///
/// Uses the backup manifest to reconstruct the DB state, including mods that
/// were removed after the backup was created. Deletes all current mod files,
/// copies everything back from the backup directory, and re-records file
/// metadata. Also restores player profiles and the `quartermaster.toml`
/// config file if present in the backup.
pub fn restore_full_backup(
    prepared: &crate::server_transition::PreparedPublication,
    db: &crate::db::Database,
    dirs: &QumaDirs,
    _config: &crate::config::Config,
    backup_db_id: i64,
) -> Result<()> {
    prepared.validate(dirs)?;
    let _runtime = dirs.server_runtime_dir()?;
    let backup = db
        .get_backup(backup_db_id)?
        .ok_or_else(|| anyhow::anyhow!("backup {backup_db_id} not found"))?;

    if backup.backup_type != "full" {
        anyhow::bail!("backup {} is not a full backup", backup_db_id);
    }

    let backup_dir = dirs.root.join(&backup.backup_path);
    if !backup_dir.exists() {
        anyhow::bail!("backup directory missing: {}", backup_dir.display());
    }

    let namespace = crate::spt::scoped::ScopedDir::open(&dirs.root)?;
    namespace.require_unaliased_directories(backup_dir.strip_prefix(&dirs.root)?)?;
    let mods_dir = backup_dir.join("mods");
    let manifest_path = backup_dir.join("manifest.json");
    let manifest: Option<BackupManifest> = if mods_dir.is_dir() && manifest_path.exists() {
        let relative = manifest_path.strip_prefix(&dirs.root)?;
        namespace.require_unaliased_directories(relative)?;
        let mut data = String::new();
        std::io::Read::read_to_string(&mut namespace.read_file(relative)?, &mut data)
            .context("failed to read backup manifest")?;
        Some(serde_json::from_str(&data).context("failed to parse backup manifest")?)
    } else {
        None
    };
    let mut publication = Vec::new();
    if mods_dir.is_dir() {
        let paths = manifest.iter().flat_map(|manifest| {
            manifest
                .mods
                .iter()
                .flat_map(|entry| entry.file_paths.iter())
                .chain(
                    manifest
                        .addons
                        .iter()
                        .flat_map(|entry| entry.file_paths.iter()),
                )
        });
        publication.extend(preflight_restore_payload(
            prepared,
            dirs,
            &mods_dir,
            paths.map(String::as_str),
        )?);
        publication.extend(preflight_restore_deletions(
            prepared,
            db,
            dirs,
            &db.list_mods()?,
            true,
        )?);
    }
    publication.extend(crate::ops::preflight_disabled_to_stash(
        prepared, db, dirs, false,
    )?);
    preflight_auxiliary_publication_aliases(dirs, &backup_dir, &publication)?;
    crate::ops::migrate_disabled_to_stash(prepared, db, dirs)?;

    // Wrap all DB mutations in a transaction
    let tx = db.begin_transaction()?;

    // Restore mod files
    if mods_dir.is_dir() {
        // Delete all current mod files and DB records
        let all_mods = db.list_mods()?;
        for m in &all_mods {
            let files = db.get_files_for_mod(m.id)?;
            let paths: Vec<String> = files.into_iter().map(|f| f.file_path).collect();
            let delete_root = crate::ops::resolve_mod_root(dirs, m.disabled);
            crate::spt::mods::delete_mod_files(&delete_root, &paths)?;
            db.delete_files_for_mod(m.id)?;
            db.delete_mod(m.id)?;
        }

        // Read manifest to know which mods and addons existed at backup time
        let manifest = if let Some(manifest) = manifest {
            manifest
        } else {
            // Legacy backup without manifest — fall back to copying the
            // mods/ tree without DB file records. This is lossy but avoids
            // a hard failure on old backups.
            tracing::warn!("full backup has no manifest.json — file-to-mod mapping will be lost");
            copy_backup_subtree(&mods_dir, &dirs.mod_overlay())?;
            BackupManifest {
                mods: vec![],
                addons: vec![],
            }
        };

        // For each mod in the manifest: re-insert the mod row, copy files,
        // and record file metadata.
        for mm in &manifest.mods {
            let mod_db_id = db.insert_mod(
                mm.forge_mod_id,
                mm.forge_version_id,
                &mm.name,
                mm.slug.as_deref(),
                &mm.version,
                "forge",
                None,
                None,
            )?;

            restore_manifest_files(
                &mm.file_paths,
                &mods_dir,
                &dirs.mod_overlay(),
                |rel_path, hash, size| {
                    db.insert_file(mod_db_id, rel_path, Some(hash), Some(size))?;
                    Ok(())
                },
            )?;
        }

        // Build a map from forge_mod_id to mod_db_id for addon restoration
        let mut mod_id_map: std::collections::HashMap<i64, i64> = std::collections::HashMap::new();
        for mm in &manifest.mods {
            if let Some(forge_id) = mm.forge_mod_id {
                if let Ok(Some(m)) = db.get_mod_by_forge_id(forge_id) {
                    mod_id_map.insert(forge_id, m.id);
                }
            }
        }

        // For each addon in the manifest: re-insert the addon row, copy files,
        // and record file metadata.
        for ma in &manifest.addons {
            // Look up the parent mod's current DB id using the forge_mod_id
            let parent_mod_db_id = match ma.parent_forge_mod_id.and_then(|id| mod_id_map.get(&id)) {
                Some(&id) => id,
                None => {
                    tracing::warn!(
                        addon_name = %ma.name,
                        parent_forge_mod_id = ?ma.parent_forge_mod_id,
                        "parent mod not found for addon, skipping"
                    );
                    continue;
                }
            };

            let addon_db_id = db.insert_addon(
                ma.forge_addon_id,
                parent_mod_db_id,
                ma.forge_version_id,
                &ma.name,
                ma.slug.as_deref(),
                &ma.version,
                ma.mod_version_constraint.as_deref(),
            )?;

            restore_manifest_files(
                &ma.file_paths,
                &mods_dir,
                &dirs.mod_overlay(),
                |rel_path, hash, size| {
                    db.insert_addon_file(addon_db_id, rel_path, Some(hash), Some(size))?;
                    Ok(())
                },
            )?;
        }
    }

    // Restore profiles
    let profiles_dir = backup_dir.join("profiles");
    if profiles_dir.is_dir() {
        let writer = crate::spt::profile_store::ProfileWriter::open(dirs)?;
        let source =
            crate::spt::scoped::ScopedDir::open(&backup_dir)?.child(Path::new("profiles"))?;
        for entry in std::fs::read_dir(&profiles_dir)? {
            let name = entry?.file_name();
            let mut file = source.read_file(Path::new(&name))?;
            writer.copy_from(Path::new(&name), &mut file)?;
        }
    }

    // Restore config
    let config_src = backup_dir.join("quartermaster.toml");
    if config_src.exists() {
        let config_dst = dirs.config_path();
        std::fs::copy(&config_src, &config_dst)?;
        tracing::warn!("quartermaster.toml restored — restart the web server to reload config");
    }

    db.set_backup_restored(backup_db_id)?;
    tx.commit()?;

    tracing::info!(backup_db_id, "full backup restored");

    Ok(())
}

/// Full restores replace addon inventory as well; single-mod restores do not.
fn preflight_restore_deletions(
    prepared: &crate::server_transition::PreparedPublication,
    db: &crate::db::Database,
    dirs: &QumaDirs,
    mods: &[crate::db::mods::InstalledMod],
    include_addons: bool,
) -> Result<Vec<PathBuf>> {
    let namespace = crate::spt::scoped::ScopedDir::open(&dirs.root)?;
    let mut files = Vec::new();
    for m in mods {
        files.extend(
            db.get_files_for_mod(m.id)?
                .into_iter()
                .map(|file| (m.disabled, file)),
        );
        if include_addons {
            for addon in db.list_addons_for_mod(m.id)? {
                files.extend(
                    db.get_files_for_addon(addon.id)?
                        .into_iter()
                        .map(|file| (addon.disabled, file)),
                );
            }
        }
    }
    let mut names = Vec::new();
    let mut physical = Vec::new();
    for (disabled, file) in files {
        let name = if disabled {
            crate::ops::canonical_disabled_path(&file.file_path)
        } else {
            file.file_path
        };
        let path = crate::ops::resolve_mod_root(dirs, disabled).join(&name);
        namespace.require_file_or_absent(path.strip_prefix(&dirs.root)?)?;
        physical.push(path);
        names.push(name);
    }
    prepared.validate_paths(dirs, names.iter().map(String::as_str))?;
    Ok(physical)
}

fn preflight_auxiliary_publication_aliases(
    dirs: &QumaDirs,
    backup_dir: &Path,
    publication: &[PathBuf],
) -> Result<()> {
    use std::collections::HashSet;
    use std::os::unix::fs::MetadataExt;
    if publication.is_empty() {
        return Ok(());
    }
    let namespace = crate::spt::scoped::ScopedDir::open(&dirs.root)?;
    let names: HashSet<_> = publication.iter().cloned().collect();
    let inodes: HashSet<_> = publication
        .iter()
        .filter_map(|path| std::fs::metadata(path).ok())
        .map(|metadata| (metadata.dev(), metadata.ino()))
        .collect();
    let check = |path: &Path| -> Result<()> {
        let aliases_name = namespace
            .resolve(path.strip_prefix(&dirs.root)?)
            .is_ok_and(|relative| names.contains(&dirs.root.join(relative)));
        let aliases_inode = std::fs::metadata(path)
            .is_ok_and(|metadata| inodes.contains(&(metadata.dev(), metadata.ino())));
        if aliases_name || aliases_inode {
            anyhow::bail!(
                "profile/config destination aliases restored publication: {}",
                path.display()
            );
        }
        Ok(())
    };
    // Unrelated profile/config failures retain their existing late-failure semantics.
    if let Ok(entries) = std::fs::read_dir(backup_dir.join("profiles")) {
        let target = dirs.profiles_dir()?;
        for entry in entries.flatten() {
            check(&target.join(entry.file_name()))?;
        }
    }
    if backup_dir.join("quartermaster.toml").exists() {
        check(&dirs.config_path())?;
    }
    Ok(())
}

fn preflight_restore_payload<'a>(
    prepared: &crate::server_transition::PreparedPublication,
    dirs: &QumaDirs,
    source: &Path,
    manifest_paths: impl IntoIterator<Item = &'a str>,
) -> Result<Vec<PathBuf>> {
    let root = crate::spt::scoped::ScopedDir::open(&dirs.root)?;
    let source_relative = source.strip_prefix(&dirs.root)?;
    root.require_unaliased_directories(source_relative)?;
    let destination = dirs.mod_overlay();
    let destination = destination.strip_prefix(&dirs.root)?;
    let mut physical = Vec::new();
    let mut validate = |relative: &Path| -> Result<()> {
        let name = relative.to_str().context("non-UTF-8 backup path")?;
        if crate::spt::scoped::relative_path(name)?.as_os_str() != relative.as_os_str() {
            anyhow::bail!("noncanonical backup path: {name}");
        }
        prepared.validate_paths(dirs, [name])?;
        for path in [source_relative.join(relative), destination.join(relative)] {
            root.require_file_or_absent(&path)?;
        }
        physical.push(dirs.root.join(destination.join(relative)));
        Ok(())
    };
    let mut pending = vec![source.to_path_buf()];
    while let Some(directory) = pending.pop() {
        for entry in std::fs::read_dir(directory)? {
            let entry = entry?;
            let kind = entry.file_type()?;
            if kind.is_dir() {
                pending.push(entry.path());
            } else if !kind.is_symlink() {
                validate(entry.path().strip_prefix(source)?)?;
            }
        }
    }
    for path in manifest_paths {
        validate(Path::new(path))?;
    }
    Ok(physical)
}

/// Recursively walk a backup directory tree, copying each file to `dst_root`
/// while preserving relative paths. Symlinks are skipped. For each copied file
/// the `on_file` callback is invoked with the relative path and destination path.
fn walk_backup_tree(
    current_dir: &Path,
    src_root: &Path,
    dst_root: &Path,
    on_file: &mut dyn FnMut(&Path, &Path) -> Result<()>,
) -> Result<()> {
    for entry in std::fs::read_dir(current_dir)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        if file_type.is_symlink() {
            tracing::debug!(path = %entry.path().display(), "skipping symlink during backup restore");
            continue;
        }
        let path = entry.path();
        if file_type.is_dir() {
            walk_backup_tree(&path, src_root, dst_root, on_file)?;
        } else {
            let relative = path
                .strip_prefix(src_root)
                .context("failed to compute relative path")?;
            let dst = dst_root.join(relative);
            if let Some(parent) = dst.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::copy(&path, &dst)?;
            on_file(relative, &dst)?;
        }
    }
    Ok(())
}

/// Copy an entire backup subtree into dst_root, preserving relative paths.
/// Used as a fallback for legacy backups that lack a manifest.
fn copy_backup_subtree(src_root: &Path, dst_root: &Path) -> Result<()> {
    walk_backup_tree(src_root, src_root, dst_root, &mut |_, _| Ok(()))
}

/// Recursively copy files from a backup directory tree into the SPT directory,
/// recording each file in the database.
fn copy_backup_tree_and_record(
    db: &crate::db::Database,
    dst_root: &Path,
    current_dir: &Path,
    backup_root: &Path,
    mod_db_id: i64,
    count: &mut u64,
) -> Result<()> {
    walk_backup_tree(current_dir, backup_root, dst_root, &mut |relative, dst| {
        let content = std::fs::read(dst)?;
        let hash = crate::spt::mods::compute_hash_public(&content);
        let size = content.len() as i64;
        let rel_str = relative.to_string_lossy();
        db.insert_file(mod_db_id, &rel_str, Some(&hash), Some(size))?;
        *count += 1;
        Ok(())
    })
}

/// Prune backups that exceed the retention limit.
///
/// `count_fn` returns the current number of backups, `oldest_fn` returns the
/// oldest backup record. The caller decides which category of backups to query
/// (per-mod or full).
fn enforce_retention(
    db: &crate::db::Database,
    dirs: &QumaDirs,
    max_backups: u32,
    mut count_fn: impl FnMut() -> Result<i64>,
    mut oldest_fn: impl FnMut() -> Result<Option<crate::db::backups::BackupRecord>>,
) -> Result<()> {
    if max_backups == 0 {
        return Ok(());
    }
    while count_fn()? > max_backups as i64 {
        if let Some(oldest) = oldest_fn()? {
            let dir = dirs.root.join(&oldest.backup_path);
            if dir.exists() {
                std::fs::remove_dir_all(&dir).ok();
            }
            db.delete_backup(oldest.id)?;
            tracing::debug!(backup_id = %oldest.backup_id, "pruned old backup");
        } else {
            break;
        }
    }
    Ok(())
}

/// Prune per-mod backups that exceed the retention limit.
fn enforce_retention_mod(
    db: &crate::db::Database,
    dirs: &QumaDirs,
    config: &crate::config::Config,
    forge_mod_id: i64,
) -> Result<()> {
    enforce_retention(
        db,
        dirs,
        config.backup.max_backups,
        || Ok(db.count_backups_for_mod(forge_mod_id)?),
        || Ok(db.oldest_backup_for_mod(forge_mod_id)?),
    )
}

/// Prune full backups that exceed the retention limit.
fn enforce_retention_full(
    db: &crate::db::Database,
    dirs: &QumaDirs,
    config: &crate::config::Config,
) -> Result<()> {
    enforce_retention(
        db,
        dirs,
        config.backup.max_backups,
        || Ok(db.count_full_backups()?),
        || Ok(db.oldest_full_backup()?),
    )
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::dirs::QumaDirs;

    /// Create a standard test environment: a temp SPT dir with one mod
    /// ("TestMod") containing a single `package.json`, an in-memory DB with
    /// that mod tracked, and a default config.
    fn test_backup_env() -> (
        tempfile::TempDir,
        crate::db::Database,
        i64,
        crate::config::Config,
    ) {
        let spt_dir = tempfile::TempDir::new().unwrap();
        std::fs::create_dir_all(spt_dir.path().join("SPT/user/mods/TestMod")).unwrap();
        std::fs::write(
            spt_dir.path().join("SPT/user/mods/TestMod/package.json"),
            b"{}",
        )
        .unwrap();

        let db = crate::db::Database::open_in_memory().unwrap();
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

        let config = crate::config::Config::default();
        (spt_dir, db, mod_id, config)
    }

    #[test]
    fn backup_id_format() {
        let id = generate_backup_id();
        // Format: YYYYMMDDTHHMMSS — 15 chars
        assert_eq!(id.len(), 15);
        assert_eq!(&id[8..9], "T");
    }

    #[test]
    fn backup_mod_copies_files_and_records() {
        let (spt_dir, db, mod_id, config) = test_backup_env();
        let dirs = QumaDirs::from_legacy(spt_dir.path().to_path_buf());
        let backup_id = backup_mod(&db, &dirs, &config, mod_id, "manual").unwrap();

        let backup = db.get_backup(backup_id).unwrap().unwrap();
        assert_eq!(backup.backup_type, "mod");
        assert_eq!(backup.trigger, "manual");
        assert_eq!(backup.forge_mod_id, Some(100));

        let backup_dir = spt_dir.path().join(&backup.backup_path);
        assert!(backup_dir
            .join("SPT/user/mods/TestMod/package.json")
            .exists());
    }

    #[test]
    fn backup_mod_enforces_retention() {
        let (spt_dir, db, mod_id, mut config) = test_backup_env();
        let dirs = QumaDirs::from_legacy(spt_dir.path().to_path_buf());
        config.backup.max_backups = 2;

        // Create 3 backups — first should be pruned
        backup_mod(&db, &dirs, &config, mod_id, "manual").unwrap();
        backup_mod(&db, &dirs, &config, mod_id, "manual").unwrap();
        backup_mod(&db, &dirs, &config, mod_id, "manual").unwrap();

        let backups = db.list_backups_for_mod(100).unwrap();
        assert_eq!(backups.len(), 2);
    }

    #[test]
    fn backup_full_rejects_ambiguous_layout() {
        let tmp = tempfile::tempdir().unwrap();
        let dirs = QumaDirs::from_root(tmp.path().to_path_buf());
        for runtime in ["SPT_Runtime", "SPT"] {
            let path = dirs.spt_server.join(runtime);
            std::fs::create_dir_all(path.join("SPT_Data/configs")).unwrap();
            std::fs::write(path.join("SPT.Server.deps.json"), "{}").unwrap();
            std::fs::write(path.join("SPT_Data/configs/core.json"), "{}").unwrap();
        }
        let db = crate::db::Database::open_in_memory().unwrap();
        assert!(backup_full(&db, &dirs, &crate::config::Config::default()).is_err());
    }

    #[test]
    fn backup_full_includes_current_runtime_profiles() {
        let tmp = tempfile::tempdir().unwrap();
        let dirs = QumaDirs::from_root(tmp.path().to_path_buf());
        let profiles = dirs.spt_server.join("SPT_Runtime/user/profiles");
        std::fs::create_dir_all(&profiles).unwrap();
        std::fs::write(profiles.join("player.json"), b"{\"profile\":true}").unwrap();
        let db = crate::db::Database::open_in_memory().unwrap();
        let id = backup_full(&db, &dirs, &crate::config::Config::default()).unwrap();
        let backup = db.get_backup(id).unwrap().unwrap();
        assert_eq!(
            std::fs::read(
                dirs.root
                    .join(backup.backup_path)
                    .join("profiles/player.json")
            )
            .unwrap(),
            b"{\"profile\":true}"
        );
    }

    #[test]
    fn review_regression_full_backup_merges_unmounted_profiles() {
        let tmp = tempfile::tempdir().unwrap();
        let dirs = QumaDirs::from_root(tmp.path().to_path_buf());
        let relative = Path::new("SPT_Runtime/user/profiles");
        let base = dirs.spt_server.join(relative);
        let upper = dirs.runtime_upper().join(relative);
        std::fs::create_dir_all(&base).unwrap();
        std::fs::create_dir_all(&upper).unwrap();
        for (name, contents) in [
            ("base.json", "base"),
            ("shared.json", "old"),
            ("deleted.json", "deleted"),
        ] {
            std::fs::write(base.join(name), contents).unwrap();
        }
        for (name, contents) in [
            ("upper.json", "upper"),
            ("shared.json", "new"),
            (".wh.deleted.json", ""),
        ] {
            std::fs::write(upper.join(name), contents).unwrap();
        }
        let db = crate::db::Database::open_in_memory().unwrap();
        let id = backup_full(&db, &dirs, &crate::config::Config::default()).unwrap();
        let backup = db.get_backup(id).unwrap().unwrap();
        let saved = dirs.root.join(backup.backup_path).join("profiles");
        assert_eq!(
            std::fs::read_to_string(saved.join("base.json")).unwrap(),
            "base"
        );
        assert_eq!(
            std::fs::read_to_string(saved.join("upper.json")).unwrap(),
            "upper"
        );
        assert_eq!(
            std::fs::read_to_string(saved.join("shared.json")).unwrap(),
            "new"
        );
        assert!(!saved.join("deleted.json").exists());
        assert!(!saved.join(".wh.deleted.json").exists());
    }

    #[test]
    fn full_profile_restore_writes_upper_and_preserves_base_and_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let dirs = QumaDirs::from_root(tmp.path().to_path_buf());
        let relative = Path::new("SPT_Runtime/user/profiles/player.json");
        let base = dirs.spt_server.join(relative);
        std::fs::create_dir_all(base.parent().unwrap()).unwrap();
        std::fs::write(&base, "saved").unwrap();
        std::fs::set_permissions(&base, std::fs::Permissions::from_mode(0o600)).unwrap();
        let db = crate::db::Database::open_in_memory().unwrap();
        let id = backup_full(&db, &dirs, &crate::config::Config::default()).unwrap();
        let backup = db.get_backup(id).unwrap().unwrap();
        let saved = dirs
            .root
            .join(backup.backup_path)
            .join("profiles/player.json");
        assert_eq!(
            std::fs::metadata(saved).unwrap().permissions().mode() & 0o777,
            0o600
        );
        std::fs::write(&base, "base-after-backup").unwrap();
        restore_full_backup(
            &crate::server_transition::test_publication(&dirs),
            &db,
            &dirs,
            &crate::config::Config::default(),
            id,
        )
        .unwrap();
        assert_eq!(std::fs::read_to_string(&base).unwrap(), "base-after-backup");
        assert_eq!(
            std::fs::read_to_string(dirs.runtime_upper().join(relative)).unwrap(),
            "saved"
        );
        let reader = crate::spt::profile_store::ProfileReader::open(&dirs).unwrap();
        assert_eq!(
            std::io::read_to_string(reader.read_id("player").unwrap().unwrap()).unwrap(),
            "saved"
        );
    }

    #[test]
    fn review_two_profile_restore_rejects_escaping_leaf_and_parent_aliases() {
        use std::os::unix::fs::symlink;
        for alias_kind in ["base", "outside", "parent"] {
            let tmp = tempfile::tempdir().unwrap();
            let dirs = QumaDirs::from_root(tmp.path().to_path_buf());
            let relative = Path::new("SPT_Runtime/user/profiles/player.json");
            let base = dirs.spt_server.join(relative);
            std::fs::create_dir_all(base.parent().unwrap()).unwrap();
            std::fs::write(&base, "saved").unwrap();
            let db = crate::db::Database::open_in_memory().unwrap();
            let config = crate::config::Config::default();
            let id = backup_full(&db, &dirs, &config).unwrap();
            let outside = tmp.path().join("outside/player.json");
            std::fs::create_dir_all(outside.parent().unwrap()).unwrap();
            std::fs::write(&base, "preserved").unwrap();
            std::fs::write(&outside, "preserved").unwrap();
            let upper = dirs.runtime_upper().join(relative);
            std::fs::create_dir_all(upper.parent().unwrap()).unwrap();
            if alias_kind == "parent" {
                std::fs::remove_dir(upper.parent().unwrap()).unwrap();
                symlink(outside.parent().unwrap(), upper.parent().unwrap()).unwrap();
            } else {
                symlink(
                    if alias_kind == "base" {
                        &base
                    } else {
                        &outside
                    },
                    &upper,
                )
                .unwrap();
            }
            let result = restore_full_backup(
                &crate::server_transition::test_publication(&dirs),
                &db,
                &dirs,
                &config,
                id,
            );
            assert_eq!(std::fs::read_to_string(&base).unwrap(), "preserved");
            assert_eq!(std::fs::read_to_string(&outside).unwrap(), "preserved");
            assert!(result.is_err());
        }
    }

    #[test]
    fn backup_full_copies_mods_profiles_config() {
        let (spt_dir, db, _mod_id, config) = test_backup_env();
        let dirs = QumaDirs::from_legacy(spt_dir.path().to_path_buf());
        // Add profiles and config for full backup test
        std::fs::create_dir_all(spt_dir.path().join("SPT/user/profiles")).unwrap();
        std::fs::write(
            spt_dir.path().join("SPT/user/profiles/abc123.json"),
            b"{\"info\":{}}",
        )
        .unwrap();
        std::fs::write(
            spt_dir.path().join("quartermaster.toml"),
            b"[backup]\nauto_backup = true\n",
        )
        .unwrap();

        let backup_id = backup_full(&db, &dirs, &config).unwrap();

        let backup = db.get_backup(backup_id).unwrap().unwrap();
        assert_eq!(backup.backup_type, "full");
        let backup_dir = spt_dir.path().join(&backup.backup_path);
        assert!(backup_dir
            .join("mods/SPT/user/mods/TestMod/package.json")
            .exists());
        assert!(backup_dir.join("profiles/abc123.json").exists());
        assert!(backup_dir.join("quartermaster.toml").exists());

        // Manifest should be written
        let manifest_path = backup_dir.join("manifest.json");
        assert!(manifest_path.exists());
        let manifest: BackupManifest =
            serde_json::from_str(&std::fs::read_to_string(&manifest_path).unwrap()).unwrap();
        assert_eq!(manifest.mods.len(), 1);
        assert_eq!(manifest.mods[0].forge_mod_id, Some(100));
        assert_eq!(manifest.mods[0].name, "TestMod");
        assert_eq!(
            manifest.mods[0].file_paths,
            vec!["SPT/user/mods/TestMod/package.json"]
        );
    }

    #[test]
    fn auto_backup_skips_when_disabled() {
        let spt_dir = tempfile::TempDir::new().unwrap();
        let dirs = QumaDirs::from_legacy(spt_dir.path().to_path_buf());
        let db = crate::db::Database::open_in_memory().unwrap();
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
        let mut config = crate::config::Config::default();
        config.backup.auto_backup = false;

        auto_backup_mod(&db, &dirs, &config, mod_id, "auto_update").unwrap();
        assert_eq!(db.list_backups_for_mod(100).unwrap().len(), 0);
    }

    #[test]
    fn auto_backup_require_backup_propagates_error() {
        let spt_dir = tempfile::TempDir::new().unwrap();
        let dirs = QumaDirs::from_legacy(spt_dir.path().to_path_buf());
        let db = crate::db::Database::open_in_memory().unwrap();
        // mod_id 999 doesn't exist — will error
        let mut config = crate::config::Config::default();
        config.backup.require_backup = true;

        let result = auto_backup_mod(&db, &dirs, &config, 999, "auto_update");
        assert!(result.is_err());
    }

    #[test]
    fn auto_backup_swallows_error_when_not_required() {
        let spt_dir = tempfile::TempDir::new().unwrap();
        let dirs = QumaDirs::from_legacy(spt_dir.path().to_path_buf());
        let db = crate::db::Database::open_in_memory().unwrap();
        let mut config = crate::config::Config::default();
        config.backup.require_backup = false;

        let result = auto_backup_mod(&db, &dirs, &config, 999, "auto_update");
        assert!(result.is_ok());
    }

    #[test]
    fn modern_restore_publishes_mod_bytes_to_shared_layer() {
        for full in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let dirs = QumaDirs::from_root(root.path().into());
            let runtime = dirs.spt_server.join("SPT_Runtime");
            std::fs::create_dir_all(&runtime).unwrap();
            std::fs::write(runtime.join("SPT.Server.deps.json"), "{}").unwrap();
            let path = "BepInEx/plugins/restore.dll";
            let shared = dirs.mod_overlay().join(path);
            std::fs::create_dir_all(shared.parent().unwrap()).unwrap();
            std::fs::write(&shared, b"original").unwrap();
            let db = crate::db::Database::open_in_memory().unwrap();
            let id = db
                .insert_mod(
                    Some(100),
                    Some(200),
                    "Restore",
                    None,
                    "1",
                    "forge",
                    None,
                    None,
                )
                .unwrap();
            db.insert_file(id, path, Some("original"), Some(8)).unwrap();
            let config = crate::config::Config::default();
            let backup = if full {
                backup_full(&db, &dirs, &config).unwrap()
            } else {
                backup_mod(&db, &dirs, &config, id, "manual").unwrap()
            };
            std::fs::write(&shared, b"updated").unwrap();
            let prepared = crate::server_transition::test_publication(&dirs);
            if full {
                restore_full_backup(&prepared, &db, &dirs, &config, backup).unwrap();
            } else {
                restore_mod_backup(&prepared, &db, &dirs, &config, backup).unwrap();
            }
            assert_eq!(
                std::fs::read(&shared).unwrap(),
                b"original",
                "restores must publish to the shared lower"
            );
            assert!(
                !dirs.spt_server.join(path).exists(),
                "restores must not modify the server base"
            );
        }
    }

    struct PublicationRestoreFixture {
        _root: tempfile::TempDir,
        dirs: QumaDirs,
        db: crate::db::Database,
        config: crate::config::Config,
        mod_id: i64,
        backup: i64,
    }

    impl PublicationRestoreFixture {
        fn new(full: bool) -> Self {
            let root = tempfile::tempdir().unwrap();
            let dirs = QumaDirs::from_root(root.path().into());
            let runtime = dirs.spt_server.join("SPT_Runtime");
            std::fs::create_dir_all(runtime.join("user/profiles")).unwrap();
            std::fs::write(runtime.join("SPT.Server.deps.json"), "{}").unwrap();
            std::fs::write(runtime.join("user/profiles/keep.json"), b"saved profile").unwrap();
            std::fs::write(dirs.config_path(), b"# saved config\n").unwrap();
            let shared = dirs.mod_overlay().join("BepInEx/plugins/Restore/keep.json");
            std::fs::create_dir_all(shared.parent().unwrap()).unwrap();
            std::fs::write(&shared, b"backup mod").unwrap();
            let db = crate::db::Database::open_in_memory().unwrap();
            let mod_id = db
                .insert_mod(
                    Some(100),
                    Some(1),
                    "Restore",
                    None,
                    "1",
                    "forge",
                    None,
                    None,
                )
                .unwrap();
            db.insert_file(
                mod_id,
                "BepInEx/plugins/Restore/keep.json",
                Some("backup-hash"),
                Some(10),
            )
            .unwrap();
            let config = crate::config::Config::default();
            let backup = if full {
                backup_full(&db, &dirs, &config).unwrap()
            } else {
                backup_mod(&db, &dirs, &config, mod_id, "manual").unwrap()
            };
            std::fs::write(shared, b"current mod").unwrap();
            db.update_mod(mod_id, 2, "2").unwrap();
            Self {
                _root: root,
                dirs,
                db,
                config,
                mod_id,
                backup,
            }
        }

        fn restore(
            &self,
            prepared: &crate::server_transition::PreparedPublication,
            full: bool,
        ) -> Result<()> {
            if full {
                restore_full_backup(prepared, &self.db, &self.dirs, &self.config, self.backup)
            } else {
                restore_mod_backup(prepared, &self.db, &self.dirs, &self.config, self.backup)
            }
        }
    }

    #[test]
    fn single_mod_restore_ignores_unrelated_consumer_shadow() {
        let fixture = PublicationRestoreFixture::new(false);
        let unrelated = "BepInEx/plugins/Unrelated.dll";
        let other = fixture
            .db
            .insert_mod(
                Some(200),
                Some(1),
                "Unrelated",
                None,
                "1",
                "forge",
                None,
                None,
            )
            .unwrap();
        fixture
            .db
            .insert_file(other, unrelated, Some("other-hash"), Some(5))
            .unwrap();
        let shared = fixture.dirs.mod_overlay().join(unrelated);
        std::fs::write(&shared, b"other").unwrap();
        let prepared = crate::server_transition::test_publication_with_consumer(&fixture.dirs);
        let shadow = fixture.dirs.headless_upper(1).join(unrelated);
        std::fs::create_dir_all(shadow.parent().unwrap()).unwrap();
        std::fs::write(&shadow, b"private other").unwrap();

        fixture.restore(&prepared, false).unwrap();

        assert_eq!(
            std::fs::read(
                fixture
                    .dirs
                    .mod_overlay()
                    .join("BepInEx/plugins/Restore/keep.json")
            )
            .unwrap(),
            b"backup mod"
        );
        assert_eq!(std::fs::read(shared).unwrap(), b"other");
        assert_eq!(std::fs::read(shadow).unwrap(), b"private other");
        assert!(fixture
            .db
            .get_backup(fixture.backup)
            .unwrap()
            .unwrap()
            .restored_at
            .is_some());
    }

    #[test]
    fn restore_refuses_current_only_deletion_alias_before_changing_mods() {
        use std::os::unix::fs::symlink;
        for full in [false, true] {
            for disabled in [false, true] {
                let fixture = PublicationRestoreFixture::new(full);
                let root = crate::ops::resolve_mod_root(&fixture.dirs, disabled);
                let keep = "BepInEx/plugins/Restore/keep.json";
                if disabled {
                    let stash = root.join(keep);
                    std::fs::create_dir_all(stash.parent().unwrap()).unwrap();
                    std::fs::rename(fixture.dirs.mod_overlay().join(keep), &stash).unwrap();
                    fixture.db.set_mod_disabled(fixture.mod_id, true).unwrap();
                }
                let private = fixture.dirs.root.join("unowned-private");
                std::fs::create_dir_all(&private).unwrap();
                std::fs::write(private.join("obsolete.dll"), b"private bytes").unwrap();
                let alias = root.join("BepInEx/plugins/ZCurrentOnly");
                std::fs::create_dir_all(alias.parent().unwrap()).unwrap();
                symlink(&private, &alias).unwrap();
                fixture
                    .db
                    .insert_file(
                        fixture.mod_id,
                        "BepInEx/plugins/ZCurrentOnly/obsolete.dll",
                        Some("current-only-hash"),
                        Some(13),
                    )
                    .unwrap();
                let prepared = crate::server_transition::test_publication(&fixture.dirs);

                let result = fixture.restore(&prepared, full);

                assert!(
                    result.is_err(),
                    "current-only deletion aliases must be rejected in preflight"
                );
                assert_eq!(std::fs::read(root.join(keep)).unwrap(), b"current mod");
                assert_eq!(
                    std::fs::read(private.join("obsolete.dll")).unwrap(),
                    b"private bytes"
                );
                assert_eq!(
                    fixture.db.get_files_for_mod(fixture.mod_id).unwrap().len(),
                    2
                );
                let current = fixture.db.get_mod(fixture.mod_id).unwrap().unwrap();
                assert_eq!(current.version, "2");
                assert_eq!(current.disabled, disabled);
                assert!(fixture
                    .db
                    .get_backup(fixture.backup)
                    .unwrap()
                    .unwrap()
                    .restored_at
                    .is_none());
                assert!(
                    !fixture.dirs.runtime_upper().exists(),
                    "preflight must not create a profile writer"
                );
            }
        }
    }

    #[test]
    fn restore_refuses_legacy_canonical_shadow_before_migration() {
        for full in [false, true] {
            for addon in [false, true] {
                let fixture = PublicationRestoreFixture::new(full);
                let legacy = fixture
                    .db
                    .insert_mod(Some(300), Some(1), "Legacy", None, "1", "forge", None, None)
                    .unwrap();
                fixture.db.set_mod_disabled(legacy, true).unwrap();
                let earlier = "BepInEx/plugins/AFirst.disabled/first.dll";
                fixture
                    .db
                    .insert_file(legacy, earlier, Some("first-hash"), Some(5))
                    .unwrap();
                let old = "BepInEx/plugins/ZLegacy.disabled/nested/extra.dll";
                let addon_id = if addon {
                    let id = fixture
                        .db
                        .insert_addon(301, legacy, 1, "Legacy addon", None, "1", None)
                        .unwrap();
                    fixture.db.set_addon_disabled(id, true).unwrap();
                    fixture
                        .db
                        .insert_addon_file(id, old, Some("legacy-hash"), Some(6))
                        .unwrap();
                    Some(id)
                } else {
                    fixture
                        .db
                        .insert_file(legacy, old, Some("legacy-hash"), Some(6))
                        .unwrap();
                    None
                };
                for (path, bytes) in [(earlier, b"first".as_slice()), (old, b"legacy".as_slice())] {
                    let target = fixture.dirs.spt_server.join(path);
                    std::fs::create_dir_all(target.parent().unwrap()).unwrap();
                    std::fs::write(target, bytes).unwrap();
                }
                let prepared =
                    crate::server_transition::test_publication_with_consumer(&fixture.dirs);
                let shadow = fixture
                    .dirs
                    .headless_upper(1)
                    .join("BepInEx/plugins/ZLegacy/nested/extra.dll");
                std::fs::create_dir_all(shadow.parent().unwrap()).unwrap();
                std::fs::write(&shadow, b"private canonical").unwrap();

                let result = fixture.restore(&prepared, full);

                assert!(result.is_err(), "all canonical migration destinations must be preflighted before the first rename");
                assert_eq!(
                    std::fs::read(
                        fixture
                            .dirs
                            .mod_overlay()
                            .join("BepInEx/plugins/Restore/keep.json")
                    )
                    .unwrap(),
                    b"current mod"
                );
                assert_eq!(
                    std::fs::read(fixture.dirs.spt_server.join(earlier)).unwrap(),
                    b"first"
                );
                assert_eq!(
                    std::fs::read(fixture.dirs.spt_server.join(old)).unwrap(),
                    b"legacy"
                );
                assert_eq!(std::fs::read(shadow).unwrap(), b"private canonical");
                assert!(!fixture
                    .dirs
                    .disabled_dir()
                    .join("BepInEx/plugins/AFirst/first.dll")
                    .exists());
                assert!(!fixture
                    .dirs
                    .disabled_dir()
                    .join("BepInEx/plugins/ZLegacy/nested/extra.dll")
                    .exists());
                assert!(fixture
                    .db
                    .get_files_for_mod(legacy)
                    .unwrap()
                    .iter()
                    .any(|file| file.file_path == earlier));
                let files = if let Some(id) = addon_id {
                    fixture.db.get_files_for_addon(id).unwrap()
                } else {
                    fixture.db.get_files_for_mod(legacy).unwrap()
                };
                assert!(files.iter().any(|file| file.file_path == old));
                assert!(fixture
                    .db
                    .get_backup(fixture.backup)
                    .unwrap()
                    .unwrap()
                    .restored_at
                    .is_none());
            }
        }
    }

    #[test]
    fn restore_refuses_legacy_stash_alias_before_migration() {
        use std::os::unix::fs::symlink;
        for full in [false, true] {
            for addon in [false, true] {
                let fixture = PublicationRestoreFixture::new(full);
                let legacy = fixture
                    .db
                    .insert_mod(Some(300), Some(1), "Legacy", None, "1", "forge", None, None)
                    .unwrap();
                fixture.db.set_mod_disabled(legacy, true).unwrap();
                let first = "BepInEx/plugins/AFirst.disabled/first.dll";
                let last = "BepInEx/plugins/ZLegacy.disabled/extra.dll";
                fixture
                    .db
                    .insert_file(legacy, first, Some("first-hash"), Some(5))
                    .unwrap();
                let addon_id = if addon {
                    let id = fixture
                        .db
                        .insert_addon(301, legacy, 1, "Legacy addon", None, "1", None)
                        .unwrap();
                    fixture.db.set_addon_disabled(id, true).unwrap();
                    fixture
                        .db
                        .insert_addon_file(id, last, Some("legacy-hash"), Some(6))
                        .unwrap();
                    Some(id)
                } else {
                    fixture
                        .db
                        .insert_file(legacy, last, Some("legacy-hash"), Some(6))
                        .unwrap();
                    None
                };
                for (path, bytes) in [(first, b"first".as_slice()), (last, b"legacy".as_slice())] {
                    let target = fixture.dirs.spt_server.join(path);
                    std::fs::create_dir_all(target.parent().unwrap()).unwrap();
                    std::fs::write(target, bytes).unwrap();
                }
                let private = fixture.dirs.root.join("unowned-private");
                std::fs::create_dir_all(&private).unwrap();
                std::fs::write(private.join("sentinel"), b"private bytes").unwrap();
                let stash_alias = fixture.dirs.disabled_dir().join("BepInEx/plugins/ZLegacy");
                std::fs::create_dir_all(stash_alias.parent().unwrap()).unwrap();
                symlink(&private, &stash_alias).unwrap();
                let prepared = crate::server_transition::test_publication(&fixture.dirs);

                let result = fixture.restore(&prepared, full);

                assert!(result.is_err(), "canonical stash aliases must be preflighted before any legacy rename or inventory update");
                assert_eq!(
                    std::fs::read(
                        fixture
                            .dirs
                            .mod_overlay()
                            .join("BepInEx/plugins/Restore/keep.json")
                    )
                    .unwrap(),
                    b"current mod"
                );
                assert_eq!(
                    std::fs::read(fixture.dirs.spt_server.join(first)).unwrap(),
                    b"first"
                );
                assert_eq!(
                    std::fs::read(fixture.dirs.spt_server.join(last)).unwrap(),
                    b"legacy"
                );
                assert_eq!(
                    std::fs::read(private.join("sentinel")).unwrap(),
                    b"private bytes"
                );
                assert!(!private.join("extra.dll").exists());
                assert!(!fixture
                    .dirs
                    .disabled_dir()
                    .join("BepInEx/plugins/AFirst/first.dll")
                    .exists());
                assert!(fixture
                    .db
                    .get_files_for_mod(legacy)
                    .unwrap()
                    .iter()
                    .any(|file| file.file_path == first));
                let files = if let Some(id) = addon_id {
                    fixture.db.get_files_for_addon(id).unwrap()
                } else {
                    fixture.db.get_files_for_mod(legacy).unwrap()
                };
                assert!(files.iter().any(|file| file.file_path == last));
                assert!(fixture
                    .db
                    .get_backup(fixture.backup)
                    .unwrap()
                    .unwrap()
                    .restored_at
                    .is_none());
            }
        }
    }

    #[test]
    fn full_restore_refuses_profile_or_config_alias_into_publication_before_mod_changes() {
        use std::os::unix::fs::symlink;
        for alias in ["profile-leaf", "profile-parent", "config"] {
            let fixture = PublicationRestoreFixture::new(true);
            let shared = fixture
                .dirs
                .mod_overlay()
                .join("BepInEx/plugins/Restore/keep.json");
            if alias == "config" {
                std::fs::remove_file(fixture.dirs.config_path()).unwrap();
                symlink(&shared, fixture.dirs.config_path()).unwrap();
            } else {
                let profile = fixture
                    .dirs
                    .runtime_upper()
                    .join("SPT_Runtime/user/profiles/keep.json");
                if alias == "profile-parent" {
                    std::fs::create_dir_all(profile.parent().unwrap().parent().unwrap()).unwrap();
                    symlink(shared.parent().unwrap(), profile.parent().unwrap()).unwrap();
                } else {
                    std::fs::create_dir_all(profile.parent().unwrap()).unwrap();
                    symlink(&shared, profile).unwrap();
                }
            }
            let prepared = crate::server_transition::test_publication(&fixture.dirs);

            let result = fixture.restore(&prepared, true);

            assert!(
                result.is_err(),
                "{alias} must not alias the shared publication being restored"
            );
            assert_eq!(
                std::fs::read(&shared).unwrap(),
                b"current mod",
                "{alias} must refuse before mod publication"
            );
            assert_eq!(
                fixture.db.get_mod(fixture.mod_id).unwrap().unwrap().version,
                "2"
            );
            assert!(fixture
                .db
                .get_backup(fixture.backup)
                .unwrap()
                .unwrap()
                .restored_at
                .is_none());
        }
    }

    #[test]
    fn restore_mod_backup_replaces_files() {
        let (spt_dir, db, mod_id, config) = test_backup_env();
        let dirs = QumaDirs::from_legacy(spt_dir.path().to_path_buf());
        let backup_db_id = backup_mod(&db, &dirs, &config, mod_id, "manual").unwrap();

        // Simulate an update — overwrite the file
        std::fs::write(
            spt_dir.path().join("SPT/user/mods/TestMod/package.json"),
            b"{\"v\":\"2\"}",
        )
        .unwrap();
        db.update_mod(mod_id, 300, "2.0.0").unwrap();

        // Restore
        restore_mod_backup(
            &crate::server_transition::test_publication(&dirs),
            &db,
            &dirs,
            &config,
            backup_db_id,
        )
        .unwrap();

        // File should be restored to original content from backup (not the updated "v":"2")
        let content =
            std::fs::read_to_string(spt_dir.path().join("SPT/user/mods/TestMod/package.json"))
                .unwrap();
        assert_eq!(
            content, "{}",
            "file should be restored to original backup content"
        );
        assert!(
            !content.contains("\"v\":\"2\""),
            "updated content should be gone"
        );

        let m = db.get_mod(mod_id).unwrap().unwrap();
        assert_eq!(m.version, "1.0.0");

        let backup = db.get_backup(backup_db_id).unwrap().unwrap();
        assert!(backup.restored_at.is_some());
    }

    #[test]
    fn restore_mod_backup_reinstalls_removed_mod() {
        let (spt_dir, db, mod_id, config) = test_backup_env();
        let dirs = QumaDirs::from_legacy(spt_dir.path().to_path_buf());
        let backup_db_id = backup_mod(&db, &dirs, &config, mod_id, "auto_remove").unwrap();

        // Simulate removal
        crate::spt::mods::delete_mod_files(
            spt_dir.path(),
            &["SPT/user/mods/TestMod/package.json".to_string()],
        )
        .unwrap();
        db.delete_mod(mod_id).unwrap();
        assert!(db.get_mod(mod_id).unwrap().is_none());

        // Restore
        restore_mod_backup(
            &crate::server_transition::test_publication(&dirs),
            &db,
            &dirs,
            &config,
            backup_db_id,
        )
        .unwrap();

        assert!(spt_dir
            .path()
            .join("SPT/user/mods/TestMod/package.json")
            .exists());
        // Mod should be re-inserted
        let m = db.get_mod_by_forge_id(100).unwrap().unwrap();
        assert_eq!(m.name, "TestMod");
        assert_eq!(m.version, "1.0.0");
    }

    #[test]
    fn backup_mod_finds_disabled_files_in_stash() {
        let tmp = tempfile::tempdir().unwrap();
        let spt_dir = tmp.path();
        let dirs = QumaDirs::from_legacy(spt_dir.to_path_buf());
        std::fs::create_dir_all(spt_dir.join("SPT/user/mods")).unwrap();
        std::fs::create_dir_all(spt_dir.join("BepInEx/plugins")).unwrap();

        let db = crate::db::Database::open_in_memory().unwrap();
        let config = crate::config::Config::default();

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

        // Create file in stash (as if disabled)
        let stash_path = spt_dir.join("quartermaster/disabled/SPT/user/mods/TestMod/package.json");
        std::fs::create_dir_all(stash_path.parent().unwrap()).unwrap();
        std::fs::write(&stash_path, b"{}").unwrap();

        // DB stores canonical path
        db.insert_file(
            mod_id,
            "SPT/user/mods/TestMod/package.json",
            Some("abc"),
            Some(2),
        )
        .unwrap();
        db.set_mod_disabled(mod_id, true).unwrap();

        let backup_id = backup_mod(&db, &dirs, &config, mod_id, "manual").unwrap();
        let backup = db.get_backup(backup_id).unwrap().unwrap();
        assert!(
            backup.backup_size.unwrap_or(0) > 0,
            "backup should have found files in stash"
        );
    }

    #[test]
    fn restore_full_backup_restores_removed_mods() {
        let spt_dir = tempfile::TempDir::new().unwrap();
        let dirs = QumaDirs::from_legacy(spt_dir.path().to_path_buf());
        std::fs::create_dir_all(spt_dir.path().join("SPT/user/mods/ModA")).unwrap();
        std::fs::write(
            spt_dir.path().join("SPT/user/mods/ModA/package.json"),
            b"{\"a\":1}",
        )
        .unwrap();
        std::fs::create_dir_all(spt_dir.path().join("SPT/user/mods/ModB")).unwrap();
        std::fs::write(
            spt_dir.path().join("SPT/user/mods/ModB/package.json"),
            b"{\"b\":1}",
        )
        .unwrap();

        let db = crate::db::Database::open_in_memory().unwrap();
        let mod_a = db
            .insert_mod(
                Some(100),
                Some(200),
                "ModA",
                Some("mod-a"),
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
            Some(7),
        )
        .unwrap();
        let mod_b = db
            .insert_mod(
                Some(101),
                Some(201),
                "ModB",
                Some("mod-b"),
                "2.0.0",
                "forge",
                None,
                None,
            )
            .unwrap();
        db.insert_file(
            mod_b,
            "SPT/user/mods/ModB/package.json",
            Some("bbb"),
            Some(7),
        )
        .unwrap();

        let config = crate::config::Config::default();
        let backup_db_id = backup_full(&db, &dirs, &config).unwrap();

        // Simulate removing ModB after backup
        crate::spt::mods::delete_mod_files(
            spt_dir.path(),
            &["SPT/user/mods/ModB/package.json".to_string()],
        )
        .unwrap();
        db.delete_files_for_mod(mod_b).unwrap();
        db.delete_mod(mod_b).unwrap();
        assert!(db.get_mod(mod_b).unwrap().is_none());

        // Restore full backup — ModB should come back
        restore_full_backup(
            &crate::server_transition::test_publication(&dirs),
            &db,
            &dirs,
            &config,
            backup_db_id,
        )
        .unwrap();

        // Both mods should exist
        let restored_a = db.get_mod_by_forge_id(100).unwrap().unwrap();
        assert_eq!(restored_a.name, "ModA");
        let restored_b = db.get_mod_by_forge_id(101).unwrap().unwrap();
        assert_eq!(restored_b.name, "ModB");

        // Files should be on disk
        assert!(spt_dir
            .path()
            .join("SPT/user/mods/ModA/package.json")
            .exists());
        assert!(spt_dir
            .path()
            .join("SPT/user/mods/ModB/package.json")
            .exists());

        // File records should exist
        let a_files = db.get_files_for_mod(restored_a.id).unwrap();
        assert_eq!(a_files.len(), 1);
        let b_files = db.get_files_for_mod(restored_b.id).unwrap();
        assert_eq!(b_files.len(), 1);
    }
}
