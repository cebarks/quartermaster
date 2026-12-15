use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use rand::RngExt;
use serde::{Deserialize, Serialize};

use crate::db::mods::InstalledFile;
use crate::dirs::QumaDirs;

#[derive(Debug, Serialize, Deserialize)]
struct ModBackupOwnership {
    mod_paths: Vec<String>,
    addon_paths: Vec<String>,
}

const MOD_BACKUP_OWNERSHIP: &str = ".quma-mod-ownership.json";

fn validate_backup_tree(root: &Path) -> Result<Vec<String>> {
    fn visit(
        root: &Path,
        current: &Path,
        scope: &crate::spt::scoped::ScopedDir,
        out: &mut Vec<String>,
    ) -> Result<()> {
        for entry in std::fs::read_dir(current)? {
            let entry = entry?;
            let path = entry.path();
            let ty = entry.file_type()?;
            if ty.is_symlink() {
                anyhow::bail!("backup contains a symbolic link: {}", path.display());
            }
            if ty.is_dir() {
                visit(root, &path, scope, out)?;
            } else if ty.is_file() {
                let relative = path
                    .strip_prefix(root)?
                    .to_str()
                    .context("backup path is not UTF-8")?
                    .to_owned();
                let relative_path = crate::spt::scoped::relative_path(&relative)?;
                let _file = scope.read_file_no_alias(&relative_path)?;
                out.push(relative);
            } else {
                anyhow::bail!(
                    "backup contains an unsupported filesystem object: {}",
                    path.display()
                );
            }
        }
        Ok(())
    }
    let scope = crate::spt::scoped::ScopedDir::open(root)?;
    let mut files = Vec::new();
    visit(root, root, &scope, &mut files)?;
    files.sort();
    anyhow::ensure!(!files.is_empty(), "backup contains no restorable files");
    Ok(files)
}

fn source_facts_for_paths(
    root: &Path,
    paths: &[String],
    layer: crate::headless::publication::SourceLayer,
) -> Result<Vec<crate::headless::publication::SourceFact>> {
    paths
        .iter()
        .map(|relative| {
            crate::headless::publication::source_fact_from_staged_file(
                root,
                relative,
                layer.clone(),
            )
        })
        .collect()
}

/// Manifest entry for a single mod in a full backup.
#[derive(Debug, Serialize, Deserialize)]
struct ManifestMod {
    forge_mod_id: Option<i64>,
    forge_version_id: Option<i64>,
    name: String,
    slug: Option<String>,
    version: String,
    #[serde(default)]
    source: Option<String>,
    #[serde(default)]
    source_url: Option<String>,
    #[serde(default)]
    guid: Option<String>,
    #[serde(default)]
    group_id: Option<i64>,
    #[serde(default)]
    disabled: bool,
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
    #[serde(default)]
    disabled: bool,
    file_paths: Vec<String>,
}

/// Manifest written into every full backup, recording which mods and files
/// existed at backup time so we can reconstruct the DB state on restore.
#[derive(Debug, Serialize, Deserialize)]
struct BackupManifest {
    mods: Vec<ManifestMod>,
    #[serde(default)]
    addons: Vec<ManifestAddon>,
    #[serde(default)]
    dependencies: Option<Vec<ManifestDependency>>,
}

#[derive(Debug, Serialize, Deserialize)]
struct ManifestDependency {
    mod_forge_id: Option<i64>,
    mod_name: String,
    mod_version: String,
    mod_source: String,
    depends_on_mod_forge_id: Option<i64>,
    depends_on_mod_name: Option<String>,
    depends_on_mod_version: Option<String>,
    depends_on_mod_source: Option<String>,
    #[serde(default)]
    depends_on_installed: bool,
    version_constraint: Option<String>,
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
    let addon_files = addons
        .iter()
        .map(|addon| db.get_files_for_addon(addon.id))
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mod_paths: Vec<String> = files.iter().map(|file| file.file_path.clone()).collect();
    let addon_paths: Vec<String> = addon_files
        .iter()
        .flatten()
        .map(|file| file.file_path.clone())
        .collect();
    let mod_set: std::collections::BTreeSet<_> = mod_paths.iter().collect();
    let addon_set: std::collections::BTreeSet<_> = addon_paths.iter().collect();
    anyhow::ensure!(
        !mod_paths.iter().any(|path| path == MOD_BACKUP_OWNERSHIP)
            && !addon_paths.iter().any(|path| path == MOD_BACKUP_OWNERSHIP)
            && mod_set.len() == mod_paths.len()
            && addon_set.len() == addon_paths.len()
            && mod_set.is_disjoint(&addon_set),
        "mod backup paths collide or duplicate ownership evidence"
    );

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
    for (addon, files) in addons.iter().zip(&addon_files) {
        let addon_base = crate::ops::resolve_mod_root(dirs, addon.disabled);
        total_size += copy_files_to_backup(files, &addon_base, &dest)?;
    }
    let ownership = ModBackupOwnership {
        mod_paths,
        addon_paths,
    };
    std::fs::create_dir_all(&dest)?;
    let backup_scope = crate::spt::scoped::ScopedDir::open(&dest)?;
    let mut ownership_file = backup_scope.create_new_file(Path::new(MOD_BACKUP_OWNERSHIP))?;
    std::io::Write::write_all(
        &mut ownership_file,
        &serde_json::to_vec(&ownership).context("serialize mod backup ownership")?,
    )?;
    ownership_file.sync_all()?;
    backup_scope.sync_all()?;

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
            source: Some(m.source.clone()),
            source_url: m.source_url.clone(),
            guid: m.guid.clone(),
            group_id: m.group_id,
            disabled: m.disabled,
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
            disabled: addon.disabled,
            file_paths,
        });
    }

    let dependencies = db
        .get_all_dependencies()?
        .into_iter()
        .map(|dependency| {
            let owner = db.get_mod(dependency.mod_id)?.ok_or_else(|| {
                anyhow::anyhow!("dependency owner {} not found", dependency.mod_id)
            })?;
            let target = dependency
                .depends_on_mod_id
                .map(|id| {
                    db.get_mod(id)?
                        .ok_or_else(|| anyhow::anyhow!("dependency target {id} not found"))
                })
                .transpose()?;
            Ok::<_, anyhow::Error>(ManifestDependency {
                mod_forge_id: owner.forge_mod_id,
                mod_name: owner.name,
                mod_version: owner.version,
                mod_source: owner.source,
                depends_on_mod_forge_id: target
                    .as_ref()
                    .and_then(|mod_info| mod_info.forge_mod_id)
                    .or(dependency.depends_on_forge_id),
                depends_on_mod_name: target
                    .as_ref()
                    .map(|mod_info| mod_info.name.clone())
                    .or(dependency.depends_on_name),
                depends_on_mod_version: target.as_ref().map(|mod_info| mod_info.version.clone()),
                depends_on_mod_source: target.as_ref().map(|mod_info| mod_info.source.clone()),
                depends_on_installed: target.is_some(),
                version_constraint: dependency.version_constraint,
            })
        })
        .collect::<Result<Vec<_>>>()?;

    // Write manifest so restore can reconstruct the DB state for removed mods/addons.
    let manifest = BackupManifest {
        mods: manifest_mods,
        addons: manifest_addons,
        dependencies: Some(dependencies),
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
#[cfg(test)]
pub fn restore_mod_backup(
    db: &crate::db::Database,
    dirs: &QumaDirs,
    config: &crate::config::Config,
    backup_db_id: i64,
) -> Result<()> {
    let prepared = crate::server_transition::test_prepared(dirs);
    restore_mod_backup_prepared(&prepared, db, dirs, config, backup_db_id)
}

fn open_backup_root(
    dirs: &QumaDirs,
    backup_path: &str,
) -> Result<(PathBuf, crate::spt::scoped::ScopedDir)> {
    anyhow::ensure!(
        !Path::new(backup_path).is_absolute(),
        "backup path must be relative to the Quartermaster root"
    );
    let relative = crate::spt::scoped::relative_path(backup_path)?;
    let path = dirs.root.join(relative);
    let scope = crate::spt::scoped::ScopedDir::open(&path)
        .with_context(|| format!("open backup root {}", path.display()))?;
    Ok((path, scope))
}

pub(crate) fn restore_mod_backup_prepared(
    prepared: &crate::server_transition::PreparedUpdate,
    db: &crate::db::Database,
    dirs: &QumaDirs,
    _config: &crate::config::Config,
    backup_db_id: i64,
) -> Result<()> {
    prepared.validate(dirs)?;
    let transition = prepared.retained_transition();
    let backup = db
        .get_backup(backup_db_id)?
        .ok_or_else(|| anyhow::anyhow!("backup {backup_db_id} not found"))?;

    if backup.backup_type != "mod" {
        anyhow::bail!("backup {} is a full backup, not a mod backup", backup_db_id);
    }

    let forge_mod_id = backup
        .forge_mod_id
        .ok_or_else(|| anyhow::anyhow!("mod backup missing forge_mod_id"))?;

    let (backup_files_dir, backup_scope) = open_backup_root(dirs, &backup.backup_path)?;
    let mut backup_tree = validate_backup_tree(&backup_files_dir)?;
    let ownership_path = backup_files_dir.join(MOD_BACKUP_OWNERSHIP);
    let ownership = if ownership_path.is_file() {
        let mut source = backup_scope.read_file_no_alias(Path::new(MOD_BACKUP_OWNERSHIP))?;
        let mut bytes = Vec::new();
        std::io::Read::read_to_end(&mut source, &mut bytes)?;
        Some(
            serde_json::from_slice::<ModBackupOwnership>(&bytes)
                .context("invalid mod-backup ownership evidence")?,
        )
    } else {
        None
    };
    backup_tree.retain(|path| path != MOD_BACKUP_OWNERSHIP);
    if let Some(ownership) = &ownership {
        let mod_set: std::collections::BTreeSet<_> = ownership.mod_paths.iter().collect();
        let addon_set: std::collections::BTreeSet<_> = ownership.addon_paths.iter().collect();
        let tree_set: std::collections::BTreeSet<_> = backup_tree.iter().collect();
        anyhow::ensure!(
            mod_set.len() == ownership.mod_paths.len()
                && addon_set.len() == ownership.addon_paths.len()
                && mod_set.is_disjoint(&addon_set)
                && mod_set
                    .union(&addon_set)
                    .copied()
                    .collect::<std::collections::BTreeSet<_>>()
                    == tree_set,
            "mod backup ownership evidence does not partition its files; use a full backup"
        );
        anyhow::ensure!(ownership.addon_paths.is_empty(), "this mod backup also contains add-on files and cannot safely reconstruct their owners; use a full backup");
    } else {
        anyhow::bail!("mod backup predates owner-partition evidence; ownership cannot be verified safely. Use a full backup or recover files manually");
    }
    let existing = db.get_mod_by_forge_id(forge_mod_id)?;
    let old_files = if let Some(owner) = &existing {
        let addons = db.list_addons_for_mod(owner.id)?;
        anyhow::ensure!(addons.is_empty(), "single-mod restore cannot reconstruct add-on ownership from this backup format; restore a full backup instead");
        db.get_files_for_mod(owner.id)?
    } else {
        Vec::new()
    };
    let old_layer = if existing.as_ref().is_some_and(|owner| owner.disabled) {
        crate::headless::publication::SourceLayer::Disabled
    } else {
        crate::headless::publication::SourceLayer::ModOverlay
    };
    let old_root = existing
        .as_ref()
        .map(|owner| crate::ops::resolve_mod_root(dirs, owner.disabled));
    let owned_paths: std::collections::HashSet<_> =
        if existing.as_ref().is_some_and(|owner| !owner.disabled) {
            old_files
                .iter()
                .map(|file| file.file_path.as_str())
                .collect()
        } else {
            std::collections::HashSet::new()
        };
    for path in &backup_tree {
        let relative = crate::spt::scoped::relative_path(path)?;
        let owned = owned_paths.contains(path.as_str());
        let target = dirs.mod_overlay().join(&relative);
        match std::fs::symlink_metadata(&target) {
            Ok(metadata) if !owned || metadata.file_type().is_symlink() || !metadata.is_file() => {
                anyhow::bail!("restore target is occupied by an unrelated or unsafe entry: {path}");
            }
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error.into()),
            _ => {}
        }
        for layer_root in [dirs.runtime_upper(), dirs.mod_overlay()] {
            if let Some(file_name) = relative.file_name() {
                let whiteout = relative
                    .parent()
                    .unwrap_or_else(|| Path::new("."))
                    .join(format!(".wh.{}", file_name.to_string_lossy()));
                anyhow::ensure!(
                    !layer_root.join(whiteout).exists(),
                    "restore target is masked by a whiteout: {path}"
                );
            }
        }
        let mut fallback_roots = vec![
            dirs.runtime_upper(),
            dirs.disabled_dir(),
            dirs.spt_server.clone(),
        ];
        fallback_roots.sort();
        fallback_roots.dedup();
        for fallback in fallback_roots {
            if fallback == dirs.mod_overlay() || old_root.as_ref() == Some(&fallback) {
                continue;
            }
            let path_at_fallback = fallback.join(&relative);
            match std::fs::symlink_metadata(&path_at_fallback) {
                Ok(_) if !owned => anyhow::bail!(
                    "restore target conflicts with an untracked fallback or whiteout layer: {path}"
                ),
                Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                    return Err(error.into())
                }
                _ => {}
            }
        }
    }
    let restored_metadata_files = backup_tree
        .iter()
        .map(|path| {
            let mut source = backup_scope.read_file_no_alias(Path::new(path))?;
            let mut bytes = Vec::new();
            std::io::Read::read_to_end(&mut source, &mut bytes)?;
            Ok(crate::headless::publication::MetadataFile {
                path: path.clone(),
                hash: Some(crate::spt::mods::compute_hash_public(&bytes)),
                size: Some(i64::try_from(bytes.len())?),
                source: "archive".into(),
            })
        })
        .collect::<Result<Vec<_>>>()?;

    let after_owner = if let Some(owner) = &existing {
        let mut metadata = crate::ops::metadata_mod(owner, &old_files);
        metadata.forge_version_id = backup.forge_version_id.or(metadata.forge_version_id);
        metadata.version = backup.mod_version.clone().unwrap_or(metadata.version);
        metadata.disabled = false;
        metadata.files = restored_metadata_files;
        metadata
    } else {
        crate::headless::publication::MetadataOwner {
            kind: "mod".into(),
            id: None,
            forge_id: Some(forge_mod_id),
            forge_version_id: backup.forge_version_id,
            parent_mod_id: None,
            parent_forge_id: None,
            name: backup.mod_name.clone().context("backup missing mod_name")?,
            slug: backup.mod_slug.clone(),
            version: backup
                .mod_version
                .clone()
                .context("backup missing mod_version")?,
            disabled: false,
            source: Some("forge".into()),
            source_url: None,
            guid: None,
            group_id: None,
            mod_version_constraint: None,
            files: restored_metadata_files,
        }
    };
    if existing.is_none() {
        anyhow::ensure!(
            backup.forge_version_id.is_some(),
            "mod backup missing forge_version_id"
        );
    }
    let before_metadata = if let Some(owner) = &existing {
        crate::headless::publication::MetadataState::Present(crate::ops::metadata_mod(
            owner, &old_files,
        ))
    } else {
        crate::headless::publication::MetadataState::Absent(after_owner.clone())
    };
    let old_by_path: std::collections::HashMap<_, _> = old_files
        .iter()
        .map(|file| (file.file_path.as_str(), file))
        .collect();
    let target_paths: std::collections::HashSet<_> =
        backup_tree.iter().map(String::as_str).collect();
    let union_paths: std::collections::BTreeSet<_> = old_by_path
        .keys()
        .copied()
        .chain(target_paths.iter().copied())
        .collect();
    let mut before_facts = Vec::with_capacity(union_paths.len());
    let mut affected_facts = Vec::with_capacity(union_paths.len());
    for path in union_paths {
        let old_fact = match (old_by_path.get(path), old_root.as_ref()) {
            (Some(_), Some(root)) => full_existing_fact(dirs, root, old_layer.clone(), path)?,
            _ => source_fact_for_effective_layers(dirs, path)?,
        };
        let final_fact = if target_paths.contains(path) {
            crate::headless::publication::source_fact_from_staged_file(
                &backup_files_dir,
                path,
                crate::headless::publication::SourceLayer::ModOverlay,
            )?
        } else {
            let old_claim = old_root.as_ref().map(|root| FullFileClaim {
                path: path.to_owned(),
                root: root.clone(),
                layer: old_layer.clone(),
                owner_key: format!("mod:forge:{forge_mod_id}"),
            });
            source_fact_after_claim_removal(dirs, path, old_claim.as_ref())?
        };
        before_facts.push(old_fact);
        affected_facts.push(final_fact);
    }
    let publication = crate::headless::publication::PublicationWrite::begin(
        dirs,
        db,
        &transition,
        crate::headless::publication::WriteIntent::new(
            crate::headless::publication::next_write_id("mod-restore"),
            None,
            affected_facts.clone(),
            Some(crate::headless::publication::BootFence::Stopped),
        )
        .with_before(before_facts.clone())
        .with_metadata(crate::headless::publication::MetadataEvidence::new(
            before_metadata,
            crate::headless::publication::MetadataState::Present(after_owner),
        ))
        .with_retirements(
            before_facts
                .iter()
                .filter(|old| old.present && !target_paths.contains(old.path.as_str()))
                .filter_map(|old| {
                    Some(crate::headless::publication::RetirementWitness {
                        source_path: old.path.clone(),
                        prior_sha256: old.sha256.clone()?,
                        role: crate::headless::provisioning::inventory::locator_role(
                            std::path::Path::new(&old.path),
                        )
                        .into(),
                        reason: "backup restore replacement".into(),
                    })
                })
                .collect(),
        ),
    )?;

    // Perform guarded file I/O without holding a SQLite transaction.
    if let Some(owner) = &existing {
        let old_paths: Vec<String> = old_files
            .iter()
            .map(|file| file.file_path.clone())
            .collect();
        let delete_root = crate::ops::resolve_mod_root(dirs, owner.disabled);
        prepared.validate(dirs)?;
        crate::spt::mods::delete_mod_files(&delete_root, &old_paths)?;
        sync_existing_parent_dirs(&delete_root, &old_paths)?;
    }
    prepared.validate(dirs)?;
    let restored_files =
        copy_backup_tree_collect(&backup_files_dir, &dirs.mod_overlay(), &backup_tree)?;
    let restored_count = restored_files.len() as u64;

    prepared.validate(dirs)?;
    let tx = db.begin_transaction()?;
    let mod_db_id = match &existing {
        Some(owner) => {
            db.delete_files_for_mod(owner.id)?;
            owner.id
        }
        None => db.insert_mod(
            Some(forge_mod_id),
            backup.forge_version_id,
            backup
                .mod_name
                .as_deref()
                .context("backup missing mod_name")?,
            backup.mod_slug.as_deref(),
            backup
                .mod_version
                .as_deref()
                .context("backup missing mod_version")?,
            "forge",
            None,
            None,
        )?,
    };
    for (path, hash, size) in &restored_files {
        db.insert_file(mod_db_id, path, Some(hash), Some(*size))?;
    }
    if let (Some(version_id), Some(version)) =
        (backup.forge_version_id, backup.mod_version.as_deref())
    {
        db.update_mod(mod_db_id, version_id, version)?;
    }
    db.set_mod_disabled(mod_db_id, false)?;
    tx.commit()?;

    prepared.validate(dirs)?;
    publication.seal(db, &transition)?;
    db.set_backup_restored(backup_db_id)?;
    tracing::info!(
        backup_db_id,
        mod_db_id,
        restored_count,
        "mod restored from backup"
    );

    Ok(())
}

#[derive(Debug, Clone)]
struct FullFileClaim {
    path: String,
    root: PathBuf,
    layer: crate::headless::publication::SourceLayer,
    owner_key: String,
}

fn full_owner_key(kind: &str, forge_id: Option<i64>, name: &str, version: &str) -> String {
    match (kind, forge_id) {
        ("addon", Some(id)) => format!("addon:forge:{id}"),
        ("mod", Some(id)) => format!("mod:forge:{id}"),
        _ => format!("{kind}:name:{name}:{version}"),
    }
}

fn full_file_metadata(
    root: &Path,
    paths: &[String],
) -> Result<Vec<crate::headless::publication::MetadataFile>> {
    let scope = crate::spt::scoped::ScopedDir::open(root)?;
    let mut files = Vec::with_capacity(paths.len());
    for path in paths {
        let relative = crate::spt::scoped::relative_path(path)?;
        let mut source = scope.read_file_no_alias(&relative)?;
        let mut bytes = Vec::new();
        std::io::Read::read_to_end(&mut source, &mut bytes)?;
        files.push(crate::headless::publication::MetadataFile {
            path: path.clone(),
            hash: Some(crate::spt::mods::compute_hash_public(&bytes)),
            size: Some(i64::try_from(bytes.len())?),
            source: "archive".into(),
        });
    }
    files.sort_by(|left, right| left.path.cmp(&right.path));
    Ok(files)
}

fn full_existing_fact(
    dirs: &QumaDirs,
    root: &Path,
    layer: crate::headless::publication::SourceLayer,
    path: &str,
) -> Result<crate::headless::publication::SourceFact> {
    let target = root.join(crate::spt::scoped::relative_path(path)?);
    match std::fs::symlink_metadata(&target) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_file() => {
            anyhow::bail!("full restore owner path is not a regular file: {path}")
        }
        Ok(_) => crate::headless::publication::source_fact_from_file_at_layer(dirs, layer, path),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            Ok(crate::headless::publication::source_fact_absent(path))
        }
        Err(error) => Err(error.into()),
    }
}

fn full_remove_claim(claim: &FullFileClaim) -> Result<()> {
    let scope = match crate::spt::scoped::ScopedDir::open(&claim.root) {
        Ok(scope) => scope,
        Err(error)
            if error
                .downcast_ref::<std::io::Error>()
                .is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound) =>
        {
            return Ok(())
        }
        Err(error) => return Err(error),
    };
    let path = crate::spt::scoped::relative_path(&claim.path)?;
    match scope.entry_type(&path)? {
        Some(kind) if kind.is_file() || kind.is_symlink() => {
            scope.remove_file(&path)?;
            scope.sync_all()?;
            Ok(())
        }
        Some(_) => anyhow::bail!("full restore owner path changed type: {}", claim.path),
        None => Ok(()),
    }
}

fn source_fact_for_effective_layers(
    dirs: &QumaDirs,
    path: &str,
) -> Result<crate::headless::publication::SourceFact> {
    for (root, layer) in [
        (
            dirs.runtime_upper(),
            crate::headless::publication::SourceLayer::RuntimeUpper,
        ),
        (
            dirs.mod_overlay(),
            crate::headless::publication::SourceLayer::ModOverlay,
        ),
        (
            dirs.spt_server.clone(),
            crate::headless::publication::SourceLayer::Installed,
        ),
    ] {
        let target = root.join(crate::spt::scoped::relative_path(path)?);
        if std::fs::symlink_metadata(&target).is_ok() {
            return crate::headless::publication::source_fact_from_file_at_layer(dirs, layer, path);
        }
    }
    Ok(crate::headless::publication::source_fact_absent(path))
}

fn source_fact_after_claim_removal(
    dirs: &QumaDirs,
    path: &str,
    old: Option<&FullFileClaim>,
) -> Result<crate::headless::publication::SourceFact> {
    for (root, layer) in [
        (
            dirs.runtime_upper(),
            crate::headless::publication::SourceLayer::RuntimeUpper,
        ),
        (
            dirs.mod_overlay(),
            crate::headless::publication::SourceLayer::ModOverlay,
        ),
        (
            dirs.spt_server.clone(),
            crate::headless::publication::SourceLayer::Installed,
        ),
    ] {
        if old.is_some_and(|claim| claim.root == root) {
            continue;
        }
        let target = root.join(crate::spt::scoped::relative_path(path)?);
        if std::fs::symlink_metadata(&target).is_ok() {
            return crate::headless::publication::source_fact_from_file_at_layer(dirs, layer, path);
        }
    }
    Ok(crate::headless::publication::source_fact_absent(path))
}

/// Restore all mods, profiles, and config from a full backup.
///
/// Uses the backup manifest to reconstruct the DB state, including mods that
/// were removed after the backup was created. Deletes all current mod files,
/// copies everything back from the backup directory, and re-records file
/// metadata. Also restores player profiles and the `quartermaster.toml`
/// config file if present in the backup.
#[cfg(test)]
pub fn restore_full_backup(
    db: &crate::db::Database,
    dirs: &QumaDirs,
    config: &crate::config::Config,
    backup_db_id: i64,
) -> Result<()> {
    let prepared = crate::server_transition::test_prepared(dirs);
    restore_full_backup_prepared(&prepared, db, dirs, config, backup_db_id)
}

pub(crate) fn restore_full_backup_prepared(
    prepared: &crate::server_transition::PreparedUpdate,
    db: &crate::db::Database,
    dirs: &QumaDirs,
    _config: &crate::config::Config,
    backup_db_id: i64,
) -> Result<()> {
    prepared.validate(dirs)?;
    let transition = prepared.retained_transition();
    let _runtime = dirs.server_runtime_dir()?;
    let backup = db
        .get_backup(backup_db_id)?
        .ok_or_else(|| anyhow::anyhow!("backup {backup_db_id} not found"))?;
    anyhow::ensure!(
        backup.backup_type == "full",
        "backup {} is not a full backup",
        backup_db_id
    );

    let (backup_dir, backup_scope) = open_backup_root(dirs, &backup.backup_path)?;
    let mods_entry = backup_scope.entry_type(Path::new("mods"))?;
    let mods_present = match mods_entry {
        Some(kind) if kind.is_dir() => true,
        Some(_) => anyhow::bail!("full backup mods entry is not a directory"),
        None => false,
    };
    let (manifest_present, manifest) = match backup_scope.entry_type(Path::new("manifest.json"))? {
        Some(kind) if kind.is_file() => {
            let mut source = backup_scope.read_file_no_alias(Path::new("manifest.json"))?;
            let mut data = String::new();
            std::io::Read::read_to_string(&mut source, &mut data)
                .context("failed to read backup manifest")?;
            (
                true,
                serde_json::from_str(&data).context("failed to parse backup manifest")?,
            )
        }
        Some(_) => anyhow::bail!("full backup manifest is not a regular file"),
        None if mods_present => {
            anyhow::bail!("full backup has no manifest.json; refusing lossy restore")
        }
        None => (
            false,
            BackupManifest {
                mods: Vec::new(),
                addons: Vec::new(),
                dependencies: None,
            },
        ),
    };
    if mods_present {
        validate_full_manifest(&backup_dir.join("mods"), &manifest)?;
    } else {
        anyhow::ensure!(
            manifest.mods.is_empty()
                && manifest.addons.is_empty()
                && manifest.dependencies.as_ref().map_or(true, Vec::is_empty),
            "full backup is missing its mods directory but contains owner metadata"
        );
    }
    let mods_present = mods_present || manifest_present;
    let mods_dir = backup_dir.join("mods");

    // Preflight all source members and owner relationships before any deletion.
    let current_mods = db.list_mods()?;
    let current_addons = db.list_addons()?;
    let current_mod_ids: std::collections::HashSet<_> = current_mods.iter().map(|m| m.id).collect();
    let mut current_owners = Vec::new();
    if mods_present {
        for addon in &current_addons {
            anyhow::ensure!(
                current_mod_ids.contains(&addon.parent_mod_id),
                "full restore found addon {} with unknown parent {}",
                addon.forge_addon_id,
                addon.parent_mod_id
            );
        }
    }
    let mut old_claims = Vec::new();
    let mut old_by_path = std::collections::HashMap::new();
    if mods_present {
        for owner in &current_mods {
            let files = db.get_files_for_mod(owner.id)?;
            current_owners.push(crate::ops::metadata_mod(owner, &files));
            let root = crate::ops::resolve_mod_root(dirs, owner.disabled);
            let layer = if owner.disabled {
                crate::headless::publication::SourceLayer::Disabled
            } else {
                crate::headless::publication::SourceLayer::ModOverlay
            };
            for file in files {
                let claim = FullFileClaim {
                    path: file.file_path,
                    root: root.clone(),
                    layer: layer.clone(),
                    owner_key: full_owner_key(
                        "mod",
                        owner.forge_mod_id,
                        &owner.name,
                        &owner.version,
                    ),
                };
                anyhow::ensure!(
                    old_by_path
                        .insert(claim.path.clone(), claim.owner_key.clone())
                        .is_none(),
                    "duplicate current owner path: {}",
                    claim.path
                );
                old_claims.push(claim);
            }
        }
    }
    if mods_present {
        for owner in &current_addons {
            let files = db.get_files_for_addon(owner.id)?;
            current_owners.push(crate::ops::metadata_addon(owner, &files));
            let parent = db
                .get_mod(owner.parent_mod_id)?
                .context("addon parent disappeared during full restore preflight")?;
            let root = crate::ops::resolve_mod_root(dirs, owner.disabled);
            let layer = if owner.disabled {
                crate::headless::publication::SourceLayer::Disabled
            } else {
                crate::headless::publication::SourceLayer::ModOverlay
            };
            for file in files {
                let claim = FullFileClaim {
                    path: file.file_path,
                    root: root.clone(),
                    layer: layer.clone(),
                    owner_key: full_owner_key(
                        "addon",
                        Some(owner.forge_addon_id),
                        &owner.name,
                        &owner.version,
                    ),
                };
                anyhow::ensure!(
                    old_by_path
                        .insert(claim.path.clone(), claim.owner_key.clone())
                        .is_none(),
                    "duplicate current owner path: {}",
                    claim.path
                );
                old_claims.push(claim);
            }
            anyhow::ensure!(
                parent.forge_mod_id.is_some() || owner.parent_mod_id > 0,
                "addon parent binding is not provable"
            );
        }
    }

    let mut target_owners = Vec::new();
    let mut target_claims = Vec::new();
    let mut target_by_path = std::collections::HashMap::new();
    let mut target_claim_by_path = std::collections::HashMap::new();
    let mut target_mod_parent_keys = std::collections::HashSet::new();
    for owner in &manifest.mods {
        let key = full_owner_key("mod", owner.forge_mod_id, &owner.name, &owner.version);
        anyhow::ensure!(
            target_mod_parent_keys.insert(key.clone()),
            "duplicate full-backup mod owner"
        );
        let files = full_file_metadata(&mods_dir, &owner.file_paths)?;
        target_owners.push(crate::headless::publication::MetadataOwner {
            kind: "mod".into(),
            id: None,
            forge_id: owner.forge_mod_id,
            forge_version_id: owner.forge_version_id,
            parent_mod_id: None,
            parent_forge_id: None,
            name: owner.name.clone(),
            slug: owner.slug.clone(),
            version: owner.version.clone(),
            disabled: owner.disabled,
            source: owner.source.clone().or_else(|| Some("forge".into())),
            source_url: owner.source_url.clone(),
            guid: owner.guid.clone(),
            group_id: owner.group_id,
            mod_version_constraint: None,
            files,
        });
        let root = crate::ops::resolve_mod_root(dirs, owner.disabled);
        let layer = if owner.disabled {
            crate::headless::publication::SourceLayer::Disabled
        } else {
            crate::headless::publication::SourceLayer::ModOverlay
        };
        for path in &owner.file_paths {
            anyhow::ensure!(
                target_by_path.insert(path.clone(), key.clone()).is_none(),
                "duplicate full-backup owner path: {path}"
            );
            let claim = FullFileClaim {
                path: path.clone(),
                root: root.clone(),
                layer: layer.clone(),
                owner_key: key.clone(),
            };
            target_claim_by_path.insert(path.clone(), claim.clone());
            target_claims.push(claim);
        }
    }
    for owner in &manifest.addons {
        let parent_forge_id = owner
            .parent_forge_mod_id
            .context("full-backup addon has no parent binding")?;
        let parent_key = full_owner_key("mod", Some(parent_forge_id), "", "");
        anyhow::ensure!(
            target_mod_parent_keys.contains(&parent_key),
            "full-backup addon {} has unknown parent {}",
            owner.forge_addon_id,
            parent_forge_id
        );
        let files = full_file_metadata(&mods_dir, &owner.file_paths)?;
        let key = full_owner_key(
            "addon",
            Some(owner.forge_addon_id),
            &owner.name,
            &owner.version,
        );
        target_owners.push(crate::headless::publication::MetadataOwner {
            kind: "addon".into(),
            id: None,
            forge_id: Some(owner.forge_addon_id),
            forge_version_id: Some(owner.forge_version_id),
            parent_mod_id: None,
            parent_forge_id: Some(parent_forge_id),
            name: owner.name.clone(),
            slug: owner.slug.clone(),
            version: owner.version.clone(),
            disabled: owner.disabled,
            source: None,
            source_url: None,
            guid: None,
            group_id: None,
            mod_version_constraint: owner.mod_version_constraint.clone(),
            files,
        });
        let root = crate::ops::resolve_mod_root(dirs, owner.disabled);
        let layer = if owner.disabled {
            crate::headless::publication::SourceLayer::Disabled
        } else {
            crate::headless::publication::SourceLayer::ModOverlay
        };
        for path in &owner.file_paths {
            anyhow::ensure!(
                target_by_path.insert(path.clone(), key.clone()).is_none(),
                "duplicate full-backup owner path: {path}"
            );
            let claim = FullFileClaim {
                path: path.clone(),
                root: root.clone(),
                layer: layer.clone(),
                owner_key: key.clone(),
            };
            target_claim_by_path.insert(path.clone(), claim.clone());
            target_claims.push(claim);
        }
    }

    if mods_present {
        for owner in &manifest.mods {
            if owner.forge_mod_id.is_none() {
                anyhow::ensure!(
                    owner.source.is_some(),
                    "standalone full-backup mod is missing source identity"
                );
            }
            if let Some(group_id) = owner.group_id {
                let exists: bool = db.conn().query_row(
                    "SELECT EXISTS(SELECT 1 FROM mod_groups WHERE id = ?1)",
                    [group_id],
                    |row| row.get(0),
                )?;
                anyhow::ensure!(
                    exists,
                    "full-backup mod references missing group {group_id}"
                );
            }
        }
        let dependencies: &[ManifestDependency] = match &manifest.dependencies {
            Some(dependencies) => dependencies,
            None if db.get_all_dependencies()?.is_empty() => &[],
            None => {
                anyhow::bail!("full backup has no dependency evidence for installed dependencies")
            }
        };
        let target_mod_keys: std::collections::HashSet<_> = manifest
            .mods
            .iter()
            .map(|owner| full_owner_key("mod", owner.forge_mod_id, &owner.name, &owner.version))
            .collect();
        for dependency in dependencies {
            let owner_key = full_owner_key(
                "mod",
                dependency.mod_forge_id,
                &dependency.mod_name,
                &dependency.mod_version,
            );
            anyhow::ensure!(
                target_mod_keys.contains(&owner_key),
                "dependency owner is missing from full-backup manifest"
            );
            if dependency.depends_on_installed {
                let target_key = full_owner_key(
                    "mod",
                    dependency.depends_on_mod_forge_id,
                    dependency
                        .depends_on_mod_name
                        .as_deref()
                        .unwrap_or_default(),
                    dependency
                        .depends_on_mod_version
                        .as_deref()
                        .unwrap_or_default(),
                );
                anyhow::ensure!(
                    target_mod_keys.contains(&target_key),
                    "installed dependency target is missing from full-backup manifest"
                );
            } else {
                anyhow::ensure!(
                    dependency.depends_on_mod_forge_id.is_some()
                        || dependency.depends_on_mod_name.is_some(),
                    "dependency has no resolvable target identity"
                );
            }
        }
    }

    let old_claim_by_path: std::collections::HashMap<_, _> = old_claims
        .iter()
        .map(|claim| (claim.path.clone(), claim.clone()))
        .collect();

    // Validate every old and target claim against real layers. Unknown files are never adopted.
    for claim in &old_claims {
        let _ = full_existing_fact(dirs, &claim.root, claim.layer.clone(), &claim.path)?;
    }
    for claim in &target_claims {
        let relative = crate::spt::scoped::relative_path(&claim.path)?;
        let old_owner = old_by_path.get(&claim.path);
        if let Some(kind) =
            crate::spt::scoped::ScopedDir::open(&claim.root)?.entry_type(&relative)?
        {
            anyhow::ensure!(
                kind.is_file() && old_owner.is_some_and(|owner| owner == &claim.owner_key),
                "full restore target is occupied by an untracked or wrong owner: {}",
                claim.path
            );
        }
        let runtime = dirs.runtime_upper().join(&relative);
        anyhow::ensure!(
            !runtime.exists(),
            "full restore target is obscured by runtime upper: {}",
            claim.path
        );
        let conflicting_root = if claim.layer == crate::headless::publication::SourceLayer::Disabled
        {
            dirs.mod_overlay()
        } else {
            dirs.disabled_dir()
        };
        anyhow::ensure!(
            !conflicting_root.join(&relative).exists()
                || old_owner.is_some_and(|owner| owner == &claim.owner_key),
            "full restore target has conflicting fallback: {}",
            claim.path
        );
    }

    let mut union_paths: std::collections::BTreeSet<String> = old_by_path.keys().cloned().collect();
    union_paths.extend(target_by_path.keys().cloned());
    let mut before_facts = Vec::with_capacity(union_paths.len());
    let mut affected_facts = Vec::with_capacity(union_paths.len());
    for path in &union_paths {
        let old_fact = if let Some(claim) = old_claim_by_path.get(path) {
            full_existing_fact(dirs, &claim.root, claim.layer.clone(), path)?
        } else {
            source_fact_for_effective_layers(dirs, path)?
        };
        let target_fact = if let Some(claim) = target_claim_by_path.get(path) {
            crate::headless::publication::source_fact_from_staged_file(
                &mods_dir,
                path,
                claim.layer.clone(),
            )?
        } else {
            source_fact_after_claim_removal(dirs, path, old_claim_by_path.get(path))?
        };
        before_facts.push(old_fact);
        affected_facts.push(target_fact);
    }
    current_owners.sort_by_key(|owner| (owner.kind.clone(), owner.forge_id, owner.name.clone()));
    target_owners.sort_by_key(|owner| (owner.kind.clone(), owner.forge_id, owner.name.clone()));

    let profiles_dir = backup_dir.join("profiles");
    let profile_paths = match backup_scope.entry_type(Path::new("profiles"))? {
        Some(kind) if kind.is_dir() => {
            if std::fs::read_dir(&profiles_dir)?
                .next()
                .transpose()?
                .is_some()
            {
                validate_backup_tree(&profiles_dir)?
            } else {
                Vec::new()
            }
        }
        Some(_) => anyhow::bail!("full backup profiles entry is not a directory"),
        None => Vec::new(),
    };
    let config_present = match backup_scope.entry_type(Path::new("quartermaster.toml"))? {
        Some(kind) if kind.is_file() => {
            backup_scope.read_file_no_alias(Path::new("quartermaster.toml"))?;
            true
        }
        Some(_) => anyhow::bail!("full backup config is not a regular file"),
        None => false,
    };

    let publication = if union_paths.is_empty() {
        None
    } else {
        Some(
            crate::headless::publication::PublicationWrite::begin(
                dirs,
                db,
                &transition,
                crate::headless::publication::WriteIntent::new(
                    crate::headless::publication::next_write_id("full-restore"),
                    None,
                    affected_facts.clone(),
                    Some(crate::headless::publication::BootFence::Stopped),
                )
                .with_before(before_facts.clone())
                .with_metadata(crate::headless::publication::MetadataEvidence::new(
                    crate::headless::publication::MetadataState::Owners(current_owners.clone()),
                    crate::headless::publication::MetadataState::Owners(target_owners.clone()),
                ))
                .with_retirements(
                    before_facts
                        .iter()
                        .filter_map(|old| {
                            if !old.present
                                || affected_facts.iter().any(|new| {
                                    new.path == old.path && new.present && new.sha256 == old.sha256
                                })
                            {
                                return None;
                            }
                            Some(crate::headless::publication::RetirementWitness {
                                source_path: old.path.clone(),
                                prior_sha256: old.sha256.clone()?,
                                role: crate::headless::provisioning::inventory::locator_role(
                                    Path::new(&old.path),
                                )
                                .into(),
                                reason: "full backup restore".into(),
                            })
                        })
                        .collect(),
                ),
            )
            .context("begin full restore publication")?,
        )
    };

    // All source effects happen outside SQLite transactions. The durable intent is already active.
    for claim in &old_claims {
        prepared.validate(dirs)?;
        full_remove_claim(claim)?;
    }
    let mut restored_files = std::collections::HashMap::new();
    let mut groups: std::collections::BTreeMap<PathBuf, Vec<String>> =
        std::collections::BTreeMap::new();
    for claim in &target_claims {
        groups
            .entry(claim.root.clone())
            .or_default()
            .push(claim.path.clone());
    }
    for (root, paths) in groups {
        std::fs::create_dir_all(&root)?;
        for (path, hash, size) in copy_backup_tree_collect(&mods_dir, &root, &paths)? {
            restored_files.insert(path, (hash, size));
        }
    }
    prepared.validate(dirs)?;

    let tx = db.begin_transaction()?;
    if mods_present {
        for addon in db.list_addons()? {
            db.delete_files_for_addon(addon.id)?;
            db.delete_addon(addon.id)?;
        }
        for owner in db.list_mods()? {
            db.delete_files_for_mod(owner.id)?;
            db.delete_mod(owner.id)?;
        }
        let mut mod_ids = std::collections::HashMap::new();
        for owner in &manifest.mods {
            let id = db.insert_mod(
                owner.forge_mod_id,
                owner.forge_version_id,
                &owner.name,
                owner.slug.as_deref(),
                &owner.version,
                owner.source.as_deref().unwrap_or("forge"),
                owner.source_url.as_deref(),
                owner.guid.as_deref(),
            )?;
            db.set_mod_disabled(id, owner.disabled)?;
            db.set_mod_group(id, owner.group_id)?;
            mod_ids.insert(
                full_owner_key("mod", owner.forge_mod_id, &owner.name, &owner.version),
                id,
            );
            for path in &owner.file_paths {
                let (hash, size) = restored_files
                    .get(path)
                    .context("restored mod file missing from copy result")?;
                db.insert_file(id, path, Some(hash), Some(*size))?;
            }
        }
        for owner in &manifest.addons {
            let parent = mod_ids
                .get(&full_owner_key("mod", owner.parent_forge_mod_id, "", ""))
                .copied()
                .context("full-backup addon parent was not restored")?;
            let id = db.insert_addon(
                owner.forge_addon_id,
                parent,
                owner.forge_version_id,
                &owner.name,
                owner.slug.as_deref(),
                &owner.version,
                owner.mod_version_constraint.as_deref(),
            )?;
            db.set_addon_disabled(id, owner.disabled)?;
            for path in &owner.file_paths {
                let (hash, size) = restored_files
                    .get(path)
                    .context("restored addon file missing from copy result")?;
                db.insert_addon_file(id, path, Some(hash), Some(*size))?;
            }
        }
        if let Some(dependencies) = &manifest.dependencies {
            for dependency in dependencies {
                let owner_id = *mod_ids
                    .get(&full_owner_key(
                        "mod",
                        dependency.mod_forge_id,
                        &dependency.mod_name,
                        &dependency.mod_version,
                    ))
                    .context("dependency owner was not restored")?;
                let depends_on_mod_id = if dependency.depends_on_installed {
                    Some(
                        *mod_ids
                            .get(&full_owner_key(
                                "mod",
                                dependency.depends_on_mod_forge_id,
                                dependency
                                    .depends_on_mod_name
                                    .as_deref()
                                    .unwrap_or_default(),
                                dependency
                                    .depends_on_mod_version
                                    .as_deref()
                                    .unwrap_or_default(),
                            ))
                            .context("installed dependency target was not restored")?,
                    )
                } else {
                    None
                };
                db.insert_dependency(
                    owner_id,
                    depends_on_mod_id,
                    dependency.depends_on_mod_forge_id,
                    dependency.depends_on_mod_name.as_deref(),
                    dependency.version_constraint.as_deref(),
                )?;
            }
        }
    }
    tx.commit()?;

    // Profiles and config are private/server data, not publication owners.
    if !profile_paths.is_empty() {
        let writer = crate::spt::profile_store::ProfileWriter::open(dirs)?;
        let source = crate::spt::scoped::ScopedDir::open(&profiles_dir)?;
        for name in &profile_paths {
            let mut file = source.read_file_no_alias(Path::new(name))?;
            writer.copy_from(Path::new(name), &mut file)?;
        }
    }
    if config_present {
        let root = crate::spt::scoped::ScopedDir::open(&dirs.root)?;
        let temporary = PathBuf::from(format!(".quartermaster.toml.restore-{}", backup_db_id));
        let mut source = backup_scope.read_file_no_alias(Path::new("quartermaster.toml"))?;
        let mut staged = root.create_new_file(&temporary)?;
        std::io::copy(&mut source, &mut staged)?;
        staged.sync_all()?;
        root.replace_or_publish_file(&temporary, Path::new("quartermaster.toml"))?;
        root.sync_all()?;
        tracing::warn!("quartermaster.toml restored — restart the web server to reload config");
    }
    prepared.validate(dirs)?;
    if let Some(publication) = publication {
        publication.seal(db, &transition)?;
    }
    db.set_backup_restored(backup_db_id)?;
    tracing::info!(backup_db_id, "full backup restored");
    Ok(())
}

fn validate_full_manifest(mods_dir: &Path, manifest: &BackupManifest) -> Result<()> {
    let scope = crate::spt::scoped::ScopedDir::open(mods_dir)?;
    let tree_paths: std::collections::HashSet<_> =
        if std::fs::read_dir(mods_dir)?.next().transpose()?.is_some() {
            validate_backup_tree(mods_dir)?
                .into_iter()
                .map(|path| crate::spt::scoped::relative_path(&path))
                .collect::<Result<_>>()?
        } else {
            std::collections::HashSet::new()
        };
    let mut listed = std::collections::HashSet::new();
    for path in manifest
        .mods
        .iter()
        .flat_map(|owner| &owner.file_paths)
        .chain(manifest.addons.iter().flat_map(|owner| &owner.file_paths))
    {
        let relative = crate::spt::scoped::relative_path(path)?;
        anyhow::ensure!(
            listed.insert(relative.clone()),
            "duplicate full-backup manifest path: {path}"
        );
        scope
            .read_file_no_alias(&relative)
            .with_context(|| format!("full-backup manifest file is missing or unsafe: {path}"))?;
    }
    anyhow::ensure!(
        listed == tree_paths,
        "full-backup mods tree contains unmanifested or missing files"
    );
    Ok(())
}

fn sync_existing_parent_dirs(root: &Path, paths: &[String]) -> Result<()> {
    let scope = crate::spt::scoped::ScopedDir::open(root)?;
    let mut parents = std::collections::BTreeSet::new();
    for name in paths {
        let path = crate::spt::scoped::relative_path(name)?;
        let mut parent = path.parent();
        while let Some(directory) = parent.filter(|directory| !directory.as_os_str().is_empty()) {
            parents.insert(directory.to_path_buf());
            parent = directory.parent();
        }
    }
    for parent in parents {
        match scope.child(&parent) {
            Ok(directory) => directory.sync_all()?,
            Err(error)
                if error
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound) => {}
            Err(error) => return Err(error),
        }
    }
    scope.sync_all()?;
    Ok(())
}

/// Confined, no-replace copy of a preflighted backup tree; return exact DB claims.
fn copy_backup_tree_collect(
    backup_root: &Path,
    dst_root: &Path,
    paths: &[String],
) -> Result<Vec<(String, String, i64)>> {
    use std::io::Read;
    let source = crate::spt::scoped::ScopedDir::open(backup_root)?;
    let target = crate::spt::scoped::ScopedDir::open(dst_root)?;
    let mut files = Vec::with_capacity(paths.len());
    let mut parents = std::collections::BTreeSet::new();
    for name in paths {
        let path = crate::spt::scoped::relative_path(name)?;
        let mut input = source.read_file_no_alias(&path)?;
        let mut output = target.create_new_file(&path)?;
        let size = std::io::copy(&mut input, &mut output)?;
        output.sync_all()?;
        let mut verified = target.read_file_no_alias(&path)?;
        let mut bytes = Vec::new();
        verified.read_to_end(&mut bytes)?;
        anyhow::ensure!(
            bytes.len() as u64 == size,
            "restored file size changed during copy"
        );
        files.push((
            name.clone(),
            crate::spt::mods::compute_hash_public(&bytes),
            i64::try_from(size).context("restored file exceeds supported size")?,
        ));
        let mut parent = path.parent();
        while let Some(directory) = parent.filter(|directory| !directory.as_os_str().is_empty()) {
            parents.insert(directory.to_path_buf());
            parent = directory.parent();
        }
    }
    for parent in parents {
        target.child(&parent)?.sync_all()?;
    }
    target.sync_all()?;
    Ok(files)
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
    fn backup_mod_refuses_reserved_evidence_name_before_writing_addon_payload() {
        let (spt_dir, db, mod_id, config) = test_backup_env();
        let dirs = QumaDirs::from_legacy(spt_dir.path().to_path_buf());
        let addon_id = db
            .insert_addon(500, mod_id, 600, "Addon", None, "1.0.0", None)
            .unwrap();
        let reserved_path = MOD_BACKUP_OWNERSHIP;
        let source = dirs.mod_overlay().join(reserved_path);
        std::fs::write(&source, b"payload sentinel").unwrap();
        db.insert_addon_file(addon_id, reserved_path, Some("payload"), Some(16))
            .unwrap();

        let result = backup_mod(&db, &dirs, &config, mod_id, "manual");

        assert!(result.unwrap_err().to_string().contains("collide"));
        assert_eq!(std::fs::read(source).unwrap(), b"payload sentinel");
        assert!(db.list_backups_for_mod(100).unwrap().is_empty());
        assert!(!dirs
            .backup_dir(&config.backup.backup_dir)
            .join("mods/100")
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
        restore_full_backup(&db, &dirs, &crate::config::Config::default(), id).unwrap();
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
            let result = restore_full_backup(&db, &dirs, &config, id);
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
    fn restore_full_backup_rejects_missing_manifest_payload_before_effects() {
        let (spt_dir, db, mod_id, config) = test_backup_env();
        let dirs = QumaDirs::from_legacy(spt_dir.path().to_path_buf());
        let backup_id = backup_full(&db, &dirs, &config).unwrap();
        let backup = db.get_backup(backup_id).unwrap().unwrap();
        let backup_dir = dirs.root.join(backup.backup_path);
        std::fs::remove_file(backup_dir.join("mods/SPT/user/mods/TestMod/package.json")).unwrap();
        let current = dirs.spt_server.join("SPT/user/mods/TestMod/package.json");
        std::fs::write(&current, b"live-state").unwrap();

        let result = restore_full_backup(&db, &dirs, &config, backup_id);

        assert!(result.is_err());
        assert_eq!(std::fs::read(&current).unwrap(), b"live-state");
        assert_eq!(db.get_mod(mod_id).unwrap().unwrap().version, "1.0.0");
        assert!(db
            .get_backup(backup_id)
            .unwrap()
            .unwrap()
            .restored_at
            .is_none());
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
        restore_mod_backup(&db, &dirs, &config, backup_db_id).unwrap();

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
        assert!(!dirs.mod_overlay().join(MOD_BACKUP_OWNERSHIP).exists());
        assert!(db.headless_publication().unwrap().active.is_none());
        assert!(db.list_publication_intent_ids().unwrap().is_empty());
        assert_eq!(
            db.get_files_for_mod(mod_id).unwrap()[0].file_path,
            "SPT/user/mods/TestMod/package.json"
        );

        let m = db.get_mod(mod_id).unwrap().unwrap();
        assert_eq!(m.version, "1.0.0");

        let backup = db.get_backup(backup_db_id).unwrap().unwrap();
        assert!(backup.restored_at.is_some());
    }

    #[test]
    fn restore_mod_backup_nested_layout_restores_to_runtime_destination() {
        let tmp = tempfile::tempdir().unwrap();
        let dirs = QumaDirs::from_root(tmp.path().to_path_buf());
        let runtime = dirs.spt_server.join("SPT_Runtime");
        let mod_path = Path::new("SPT_Runtime/user/mods/TestMod/package.json");
        std::fs::create_dir_all(dirs.mod_overlay().join(mod_path).parent().unwrap()).unwrap();
        std::fs::write(dirs.mod_overlay().join(mod_path), b"original").unwrap();
        std::fs::create_dir_all(runtime.join("SPT_Data/configs")).unwrap();
        std::fs::write(runtime.join("SPT.Server.deps.json"), "{}").unwrap();
        std::fs::write(runtime.join("SPT_Data/configs/core.json"), "{}").unwrap();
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
        db.insert_file(mod_id, mod_path.to_str().unwrap(), Some("hash"), Some(8))
            .unwrap();
        let config = crate::config::Config::default();
        let backup_id = backup_mod(&db, &dirs, &config, mod_id, "manual").unwrap();
        std::fs::write(dirs.mod_overlay().join(mod_path), b"updated").unwrap();

        restore_mod_backup(&db, &dirs, &config, backup_id).unwrap();

        assert_eq!(
            std::fs::read(dirs.mod_overlay().join(mod_path)).unwrap(),
            b"original"
        );
        assert!(!dirs.runtime_upper().join(mod_path).exists());
        assert_eq!(
            db.get_files_for_mod(mod_id).unwrap()[0].file_path,
            mod_path.to_str().unwrap()
        );
    }

    #[test]
    fn restore_mod_backup_refuses_untracked_target_collision() {
        let (spt_dir, db, mod_id, config) = test_backup_env();
        let dirs = QumaDirs::from_legacy(spt_dir.path().to_path_buf());
        let backup_id = backup_mod(&db, &dirs, &config, mod_id, "manual").unwrap();
        let target = dirs.spt_server.join("SPT/user/mods/TestMod/package.json");
        std::fs::write(&target, b"untracked replacement").unwrap();
        db.delete_files_for_mod(mod_id).unwrap();

        let result = restore_mod_backup(&db, &dirs, &config, backup_id);

        assert!(result.is_err());
        assert_eq!(std::fs::read(&target).unwrap(), b"untracked replacement");
        assert!(db.get_files_for_mod(mod_id).unwrap().is_empty());
        assert!(db
            .get_backup(backup_id)
            .unwrap()
            .unwrap()
            .restored_at
            .is_none());
    }

    #[test]
    fn restore_mod_backup_rejects_backup_root_escape_before_effects() {
        let (spt_dir, db, mod_id, config) = test_backup_env();
        let dirs = QumaDirs::from_legacy(spt_dir.path().to_path_buf());
        let backup_id = backup_mod(&db, &dirs, &config, mod_id, "manual").unwrap();
        let current = spt_dir.path().join("SPT/user/mods/TestMod/package.json");
        std::fs::write(&current, b"current").unwrap();
        let outside = spt_dir.path().parent().unwrap().join("outside-backup");
        std::fs::create_dir_all(outside.join("package")).unwrap();
        std::fs::write(outside.join("package/escape.json"), b"outside").unwrap();
        db.conn()
            .execute(
                "UPDATE backups SET backup_path = ?1 WHERE id = ?2",
                rusqlite::params!["../outside-backup/package", backup_id],
            )
            .unwrap();

        let result = restore_mod_backup(&db, &dirs, &config, backup_id);

        assert!(result.is_err());
        assert_eq!(std::fs::read(&current).unwrap(), b"current");
        assert!(db.get_mod(mod_id).unwrap().is_some());
        assert!(db
            .get_backup(backup_id)
            .unwrap()
            .unwrap()
            .restored_at
            .is_none());
    }

    #[test]
    fn restore_mod_backup_refuses_untracked_fallback_before_effects() {
        let tmp = tempfile::tempdir().unwrap();
        let dirs = QumaDirs::from_root(tmp.path().to_path_buf());
        let path = "SPT_Runtime/user/mods/Fallback/package.json";
        let overlay = dirs.mod_overlay().join(path);
        std::fs::create_dir_all(overlay.parent().unwrap()).unwrap();
        std::fs::write(&overlay, b"owned-backup").unwrap();
        let db = crate::db::Database::open_in_memory().unwrap();
        let mod_id = db
            .insert_mod(
                Some(700),
                Some(701),
                "Fallback",
                None,
                "1",
                "forge",
                None,
                None,
            )
            .unwrap();
        db.insert_file(mod_id, path, Some("owned"), Some(12))
            .unwrap();
        let config = crate::config::Config::default();
        let backup_id = backup_mod(&db, &dirs, &config, mod_id, "manual").unwrap();
        std::fs::remove_file(&overlay).unwrap();
        let fallback = dirs.spt_server.join(path);
        std::fs::create_dir_all(fallback.parent().unwrap()).unwrap();
        std::fs::write(&fallback, b"untracked-fallback").unwrap();
        db.delete_mod(mod_id).unwrap();

        let result = restore_mod_backup(&db, &dirs, &config, backup_id);

        assert!(result
            .unwrap_err()
            .to_string()
            .contains("untracked fallback"));
        assert_eq!(std::fs::read(&fallback).unwrap(), b"untracked-fallback");
        assert!(!overlay.exists());
        assert!(db.get_mod_by_forge_id(700).unwrap().is_none());
        assert!(db.list_publication_intent_ids().unwrap().is_empty());
        assert!(db
            .get_backup(backup_id)
            .unwrap()
            .unwrap()
            .restored_at
            .is_none());
    }

    #[test]
    fn restore_mod_backup_refuses_transition_contention_without_effects() {
        let (spt_dir, db, mod_id, config) = test_backup_env();
        let dirs = QumaDirs::from_legacy(spt_dir.path().to_path_buf());
        let backup_id = backup_mod(&db, &dirs, &config, mod_id, "manual").unwrap();
        let current = dirs.spt_server.join("SPT/user/mods/TestMod/package.json");
        std::fs::write(&current, b"changed").unwrap();
        let guard = crate::server_transition::TransitionGuard::try_acquire(&dirs).unwrap();

        let result = crate::server_transition::TransitionGuard::try_acquire(&dirs);

        assert!(result.is_err());
        assert_eq!(std::fs::read(&current).unwrap(), b"changed");
        assert_eq!(db.get_mod(mod_id).unwrap().unwrap().version, "1.0.0");
        assert!(db
            .get_backup(backup_id)
            .unwrap()
            .unwrap()
            .restored_at
            .is_none());
        drop(guard);
    }

    #[test]
    fn restore_full_backup_rejects_malformed_manifest_before_any_effect() {
        let (spt_dir, db, mod_id, config) = test_backup_env();
        let dirs = QumaDirs::from_legacy(spt_dir.path().to_path_buf());
        let backup_id = backup_full(&db, &dirs, &config).unwrap();
        let backup = db.get_backup(backup_id).unwrap().unwrap();
        let backup_dir = dirs.root.join(backup.backup_path);
        std::fs::write(backup_dir.join("manifest.json"), b"{ malformed").unwrap();
        let current = dirs.spt_server.join("SPT/user/mods/TestMod/package.json");
        std::fs::write(&current, b"live-state").unwrap();

        let result = restore_full_backup(&db, &dirs, &config, backup_id);

        assert!(result.is_err());
        assert_eq!(std::fs::read(&current).unwrap(), b"live-state");
        assert_eq!(db.get_mod(mod_id).unwrap().unwrap().version, "1.0.0");
        assert_eq!(
            db.get_files_for_mod(mod_id).unwrap()[0].file_path,
            "SPT/user/mods/TestMod/package.json"
        );
        assert!(db
            .get_backup(backup_id)
            .unwrap()
            .unwrap()
            .restored_at
            .is_none());
    }

    #[test]
    fn restore_mod_backup_reinstall_after_parent_and_addon_removal_preserves_ownership() {
        let (spt_dir, db, mod_id, config) = test_backup_env();
        let dirs = QumaDirs::from_legacy(spt_dir.path().to_path_buf());
        let addon_id = db
            .insert_addon(500, mod_id, 600, "Addon", None, "1.0.0", None)
            .unwrap();
        let addon_path = "SPT/user/mods/TestMod/addon.json";
        std::fs::create_dir_all(dirs.mod_overlay().join(addon_path).parent().unwrap()).unwrap();
        std::fs::write(dirs.mod_overlay().join(addon_path), b"addon-bytes").unwrap();
        db.insert_addon_file(addon_id, addon_path, Some("addon-hash"), Some(11))
            .unwrap();
        let backup_id = backup_mod(&db, &dirs, &config, mod_id, "manual").unwrap();
        crate::spt::mods::delete_mod_files(
            &dirs.spt_server,
            &[
                "SPT/user/mods/TestMod/package.json".into(),
                addon_path.into(),
            ],
        )
        .unwrap();
        db.delete_addon(addon_id).unwrap();
        db.delete_mod(mod_id).unwrap();

        let result = restore_mod_backup(&db, &dirs, &config, backup_id);

        assert!(result
            .unwrap_err()
            .to_string()
            .contains("also contains add-on files"));
        assert!(db.get_mod_by_forge_id(100).unwrap().is_none());
        assert!(db.get_addon_by_forge_id(500).unwrap().is_none());
        assert!(!dirs
            .mod_overlay()
            .join("SPT/user/mods/TestMod/package.json")
            .exists());
        assert!(!dirs.mod_overlay().join(addon_path).exists());
        assert!(db.list_publication_intent_ids().unwrap().is_empty());
        assert!(db.headless_publication().unwrap().active.is_none());
        assert!(db
            .get_backup(backup_id)
            .unwrap()
            .unwrap()
            .restored_at
            .is_none());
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
        restore_mod_backup(&db, &dirs, &config, backup_db_id).unwrap();

        assert!(spt_dir
            .path()
            .join("SPT/user/mods/TestMod/package.json")
            .exists());
        // Mod should be re-inserted
        let m = db.get_mod_by_forge_id(100).unwrap().unwrap();
        assert_eq!(m.name, "TestMod");
        assert_eq!(m.version, "1.0.0");
        assert!(!dirs.mod_overlay().join(MOD_BACKUP_OWNERSHIP).exists());
        assert!(db.headless_publication().unwrap().active.is_none());
        assert!(db.list_publication_intent_ids().unwrap().is_empty());
        assert_eq!(
            db.get_files_for_mod(m.id).unwrap()[0].file_path,
            "SPT/user/mods/TestMod/package.json"
        );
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
    fn restore_full_backup_actual_backup_restores_multiple_mod_and_addon_owners() {
        let tmp = tempfile::tempdir().unwrap();
        let dirs = QumaDirs::from_root(tmp.path().to_path_buf());
        let runtime = dirs.spt_server.join("SPT_Runtime");
        std::fs::create_dir_all(runtime.join("SPT_Data/configs")).unwrap();
        std::fs::write(runtime.join("SPT.Server.deps.json"), "{}").unwrap();
        std::fs::write(runtime.join("SPT_Data/configs/core.json"), "{}").unwrap();

        let mod_a_path = "SPT_Runtime/user/mods/ModA/package.json";
        let addon_path = "SPT_Runtime/BepInEx/plugins/AddOn.dll";
        let mod_b_path = "SPT_Runtime/user/mods/ModB/package.json";
        for (path, bytes) in [
            (mod_a_path, b"mod-a".as_slice()),
            (addon_path, b"addon".as_slice()),
            (mod_b_path, b"mod-b".as_slice()),
        ] {
            let target = dirs.mod_overlay().join(path);
            std::fs::create_dir_all(target.parent().unwrap()).unwrap();
            std::fs::write(target, bytes).unwrap();
        }
        let db = crate::db::Database::open_in_memory().unwrap();
        let mod_a = db
            .insert_mod(
                Some(100),
                Some(200),
                "ModA",
                None,
                "1.0",
                "forge",
                None,
                None,
            )
            .unwrap();
        db.insert_file(mod_a, mod_a_path, Some("mod-a"), Some(5))
            .unwrap();
        let addon = db
            .insert_addon(500, mod_a, 600, "AddOn", None, "1.0", Some("~1"))
            .unwrap();
        db.insert_addon_file(addon, addon_path, Some("addon"), Some(5))
            .unwrap();
        let mod_b = db
            .insert_mod(
                Some(101),
                Some(201),
                "ModB",
                None,
                "1.0",
                "forge",
                None,
                None,
            )
            .unwrap();
        db.insert_file(mod_b, mod_b_path, Some("mod-b"), Some(5))
            .unwrap();
        db.insert_dependency(mod_b, Some(mod_a), Some(100), Some("ModA"), Some(">=1"))
            .unwrap();
        let config = crate::config::Config::default();
        let backup_id = backup_full(&db, &dirs, &config).unwrap();

        // Add current stale ownership and disabled bytes not present in the backup.
        let stale_path = "SPT_Runtime/user/mods/Stale/package.json";
        let stale = dirs.mod_overlay().join(stale_path);
        std::fs::create_dir_all(stale.parent().unwrap()).unwrap();
        std::fs::write(&stale, b"stale").unwrap();
        let stale_mod = db
            .insert_mod(
                Some(999),
                Some(999),
                "Stale",
                None,
                "9",
                "forge",
                None,
                None,
            )
            .unwrap();
        db.insert_file(stale_mod, stale_path, Some("stale"), Some(5))
            .unwrap();
        db.set_mod_disabled(stale_mod, true).unwrap();
        std::fs::remove_file(&stale).unwrap();
        let disabled_path = dirs.disabled_dir().join(stale_path);
        std::fs::create_dir_all(disabled_path.parent().unwrap()).unwrap();
        std::fs::write(&disabled_path, b"disabled-stale").unwrap();

        restore_full_backup(&db, &dirs, &config, backup_id).unwrap();

        assert_eq!(
            std::fs::read(dirs.mod_overlay().join(mod_a_path)).unwrap(),
            b"mod-a"
        );
        assert_eq!(
            std::fs::read(dirs.mod_overlay().join(addon_path)).unwrap(),
            b"addon"
        );
        assert_eq!(
            std::fs::read(dirs.mod_overlay().join(mod_b_path)).unwrap(),
            b"mod-b"
        );
        assert!(!dirs.mod_overlay().join(stale_path).exists());
        assert!(!disabled_path.exists());
        assert!(db.get_mod_by_forge_id(100).unwrap().is_some());
        assert!(db.get_addon_by_forge_id(500).unwrap().is_some());
        assert!(db.get_mod_by_forge_id(999).unwrap().is_none());
        let restored_mod_b = db.get_mod_by_forge_id(101).unwrap().unwrap();
        let restored_mod_a = db.get_mod_by_forge_id(100).unwrap().unwrap();
        let restored_dependencies = db.get_dependencies(restored_mod_b.id).unwrap();
        assert_eq!(restored_dependencies.len(), 1);
        assert_eq!(
            restored_dependencies[0].depends_on_mod_id,
            Some(restored_mod_a.id)
        );
        assert!(db
            .get_backup(backup_id)
            .unwrap()
            .unwrap()
            .restored_at
            .is_some());
    }

    #[test]
    fn restore_full_backup_rejects_missing_dependency_evidence_before_effects() {
        let tmp = tempfile::tempdir().unwrap();
        let dirs = QumaDirs::from_root(tmp.path().to_path_buf());
        let runtime = dirs.spt_server.join("SPT_Runtime");
        std::fs::create_dir_all(runtime.join("SPT_Data/configs")).unwrap();
        std::fs::write(runtime.join("SPT.Server.deps.json"), "{}").unwrap();
        std::fs::write(runtime.join("SPT_Data/configs/core.json"), "{}").unwrap();
        let first_path = "SPT_Runtime/user/mods/First/package.json";
        let second_path = "SPT_Runtime/user/mods/Second/package.json";
        for path in [first_path, second_path] {
            let target = dirs.mod_overlay().join(path);
            std::fs::create_dir_all(target.parent().unwrap()).unwrap();
            std::fs::write(target, b"before").unwrap();
        }
        let db = crate::db::Database::open_in_memory().unwrap();
        let first = db
            .insert_mod(
                Some(901),
                Some(902),
                "First",
                None,
                "1",
                "forge",
                None,
                None,
            )
            .unwrap();
        let second = db
            .insert_mod(
                Some(903),
                Some(904),
                "Second",
                None,
                "1",
                "forge",
                None,
                None,
            )
            .unwrap();
        db.insert_file(first, first_path, Some("before"), Some(6))
            .unwrap();
        db.insert_file(second, second_path, Some("before"), Some(6))
            .unwrap();
        db.insert_dependency(second, Some(first), Some(901), Some("First"), Some(">=1"))
            .unwrap();
        let config = crate::config::Config::default();
        let backup_id = backup_full(&db, &dirs, &config).unwrap();
        let backup = db.get_backup(backup_id).unwrap().unwrap();
        let manifest_path = dirs.root.join(backup.backup_path).join("manifest.json");
        let mut manifest: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&manifest_path).unwrap()).unwrap();
        manifest.as_object_mut().unwrap().remove("dependencies");
        std::fs::write(&manifest_path, serde_json::to_vec(&manifest).unwrap()).unwrap();
        std::fs::write(dirs.mod_overlay().join(first_path), b"current").unwrap();

        let result = restore_full_backup(&db, &dirs, &config, backup_id);

        assert!(result.is_err());
        assert_eq!(
            std::fs::read(dirs.mod_overlay().join(first_path)).unwrap(),
            b"current"
        );
        assert_eq!(db.get_dependencies(second).unwrap().len(), 1);
        assert!(db
            .get_backup(backup_id)
            .unwrap()
            .unwrap()
            .restored_at
            .is_none());
    }

    #[test]
    fn restore_full_backup_refuses_missing_mods_evidence_before_any_effect() {
        let tmp = tempfile::tempdir().unwrap();
        let dirs = QumaDirs::from_root(tmp.path().to_path_buf());
        let runtime = dirs.spt_server.join("SPT_Runtime");
        std::fs::create_dir_all(runtime.join("SPT_Data/configs")).unwrap();
        std::fs::write(runtime.join("SPT.Server.deps.json"), "{}").unwrap();
        std::fs::write(runtime.join("SPT_Data/configs/core.json"), "{}").unwrap();
        let path = "SPT_Runtime/user/mods/Protected/package.json";
        let target = dirs.mod_overlay().join(path);
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        std::fs::write(&target, b"before").unwrap();
        let profile = dirs
            .spt_server
            .join("SPT_Runtime/user/profiles/player.json");
        std::fs::create_dir_all(profile.parent().unwrap()).unwrap();
        std::fs::write(&profile, b"profile-before").unwrap();

        let db = crate::db::Database::open_in_memory().unwrap();
        let mod_id = db
            .insert_mod(
                Some(700),
                Some(701),
                "Protected",
                None,
                "1.0",
                "forge",
                None,
                None,
            )
            .unwrap();
        db.insert_file(mod_id, path, Some("before"), Some(6))
            .unwrap();
        let config = crate::config::Config::default();
        let backup_id = backup_full(&db, &dirs, &config).unwrap();
        let backup = db.get_backup(backup_id).unwrap().unwrap();
        let backup_dir = dirs.root.join(&backup.backup_path);
        std::fs::write(&target, b"current").unwrap();
        std::fs::write(&profile, b"profile-current").unwrap();
        std::fs::remove_dir_all(backup_dir.join("mods")).unwrap();

        let before_mods = db
            .list_mods()
            .unwrap()
            .into_iter()
            .map(|m| (m.id, m.forge_mod_id, m.name, m.version, m.disabled))
            .collect::<Vec<_>>();
        let before_files = db
            .get_files_for_mod(mod_id)
            .unwrap()
            .into_iter()
            .map(|f| (f.file_path, f.file_hash, f.file_size))
            .collect::<Vec<_>>();
        let before_state = db.headless_publication().unwrap();
        let before_intents = db.list_publication_intent_ids().unwrap();

        let result = restore_full_backup(&db, &dirs, &config, backup_id);

        assert!(result.is_err(), "missing mods evidence must refuse restore");
        assert_eq!(std::fs::read(&target).unwrap(), b"current");
        assert_eq!(std::fs::read(&profile).unwrap(), b"profile-current");
        assert_eq!(db.list_publication_intent_ids().unwrap(), before_intents);
        assert_eq!(db.headless_publication().unwrap(), before_state);
        assert_eq!(
            db.list_mods()
                .unwrap()
                .into_iter()
                .map(|m| (m.id, m.forge_mod_id, m.name, m.version, m.disabled))
                .collect::<Vec<_>>(),
            before_mods
        );
        assert_eq!(
            db.get_files_for_mod(mod_id)
                .unwrap()
                .into_iter()
                .map(|f| (f.file_path, f.file_hash, f.file_size))
                .collect::<Vec<_>>(),
            before_files
        );
        assert!(db
            .get_backup(backup_id)
            .unwrap()
            .unwrap()
            .restored_at
            .is_none());
    }

    #[test]
    fn restore_full_backup_restores_unforge_url_mod_without_guessing_identity() {
        let tmp = tempfile::tempdir().unwrap();
        let dirs = QumaDirs::from_root(tmp.path().to_path_buf());
        let runtime = dirs.spt_server.join("SPT_Runtime");
        std::fs::create_dir_all(runtime.join("SPT_Data/configs")).unwrap();
        std::fs::write(runtime.join("SPT.Server.deps.json"), "{}").unwrap();
        std::fs::write(runtime.join("SPT_Data/configs/core.json"), "{}").unwrap();
        let path = "SPT_Runtime/user/mods/Local/package.json";
        let target = dirs.mod_overlay().join(path);
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        std::fs::write(&target, b"local-before").unwrap();
        let db = crate::db::Database::open_in_memory().unwrap();
        let mod_id = db
            .insert_mod(
                None,
                None,
                "Local",
                Some("local"),
                "1.0",
                "url",
                Some("https://example.invalid/mod.zip"),
                None,
            )
            .unwrap();
        db.insert_file(mod_id, path, Some("local-before"), Some(12))
            .unwrap();
        let config = crate::config::Config::default();
        let backup_id = backup_full(&db, &dirs, &config).unwrap();
        std::fs::remove_file(&target).unwrap();
        db.delete_files_for_mod(mod_id).unwrap();
        db.delete_mod(mod_id).unwrap();

        restore_full_backup(&db, &dirs, &config, backup_id).unwrap();

        let restored = db.get_mod_by_name_or_slug("local").unwrap().unwrap();
        assert_eq!(restored.forge_mod_id, None);
        assert_eq!(restored.source, "url");
        assert_eq!(
            restored.source_url.as_deref(),
            Some("https://example.invalid/mod.zip")
        );
        assert_eq!(std::fs::read(&target).unwrap(), b"local-before");
    }

    #[test]
    fn restore_mod_backup_old_only_path_is_removed_and_witnessed() {
        use sha2::Digest;
        let (spt_dir, db, mod_id, config) = test_backup_env();
        let dirs = QumaDirs::from_legacy(spt_dir.path().to_path_buf());
        let backup_id = backup_mod(&db, &dirs, &config, mod_id, "manual").unwrap();
        let stale_path = "SPT/user/mods/TestMod/removed.json";
        let stale = dirs.mod_overlay().join(stale_path);
        std::fs::create_dir_all(stale.parent().unwrap()).unwrap();
        std::fs::write(&stale, b"stale-owned-bytes").unwrap();
        db.insert_file(mod_id, stale_path, Some("stale"), Some(17))
            .unwrap();
        let prior = db.headless_publication().unwrap();

        restore_mod_backup(&db, &dirs, &config, backup_id).unwrap();

        assert!(!stale.exists());
        assert!(db
            .get_files_for_mod(mod_id)
            .unwrap()
            .iter()
            .all(|file| file.file_path != stale_path));
        assert!(db.headless_publication().unwrap().active.is_none());
        let witnesses = db
            .headless_retirements_since(&prior.stamp.lineage, prior.stamp.revision, i64::MAX)
            .unwrap();
        assert!(
            witnesses.iter().any(|witness| witness.path == stale_path
                && witness.sha256 == format!("{:x}", sha2::Sha256::digest(b"stale-owned-bytes"))),
            "retirements: {witnesses:?}"
        );
    }

    #[test]
    fn restore_mod_backup_database_failure_reopens_dirty_after_file_publish() {
        let tmp = tempfile::tempdir().unwrap();
        let dirs = QumaDirs::from_root(tmp.path().to_path_buf());
        let path = "SPT_Runtime/user/mods/CrashMod/package.json";
        let target = dirs.mod_overlay().join(path);
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        std::fs::write(&target, b"before").unwrap();
        let db = crate::db::Database::open(&dirs.db_path()).unwrap();
        let mod_id = db
            .insert_mod(
                Some(800),
                Some(801),
                "CrashMod",
                None,
                "1.0",
                "forge",
                None,
                None,
            )
            .unwrap();
        db.insert_file(mod_id, path, Some("before"), Some(6))
            .unwrap();
        let config = crate::config::Config::default();
        let backup_id = backup_mod(&db, &dirs, &config, mod_id, "manual").unwrap();
        std::fs::write(&target, b"current").unwrap();
        db.conn()
            .execute_batch(
                "CREATE TRIGGER mod_restore_failure BEFORE UPDATE OF disabled ON installed_mods
             BEGIN SELECT RAISE(ABORT, 'mod restore injected DB failure'); END;",
            )
            .unwrap();

        assert!(restore_mod_backup(&db, &dirs, &config, backup_id).is_err());
        assert_eq!(std::fs::read(&target).unwrap(), b"before");
        assert!(db
            .get_backup(backup_id)
            .unwrap()
            .unwrap()
            .restored_at
            .is_none());
        drop(db);
        let reopened = crate::db::Database::open(&dirs.db_path()).unwrap();
        assert!(reopened.get_mod(mod_id).unwrap().is_some());
        assert_eq!(reopened.list_publication_intent_ids().unwrap().len(), 1);
        let id = reopened.list_publication_intent_ids().unwrap().remove(0);
        assert_eq!(
            reopened.headless_publication().unwrap().active.as_deref(),
            Some(id.as_str())
        );
        assert!(reopened
            .publication_intent(&id)
            .unwrap()
            .unwrap()
            .final_facts
            .is_none());
        assert!(reopened
            .get_backup(backup_id)
            .unwrap()
            .unwrap()
            .restored_at
            .is_none());
    }

    #[test]
    fn restore_full_backup_staging_collision_does_not_mark_success_after_reopen() {
        let tmp = tempfile::tempdir().unwrap();
        let dirs = QumaDirs::from_root(tmp.path().to_path_buf());
        let profiles = dirs.spt_server.join("SPT_Runtime/user/profiles");
        std::fs::create_dir_all(&profiles).unwrap();
        std::fs::write(profiles.join("profile.json"), b"profile").unwrap();
        std::fs::write(dirs.config_path(), b"original-config").unwrap();
        let db = crate::db::Database::open(&dirs.db_path()).unwrap();
        let config = crate::config::Config::default();
        let backup_id = backup_full(&db, &dirs, &config).unwrap();
        let staging = dirs
            .root
            .join(format!(".quartermaster.toml.restore-{backup_id}"));
        std::fs::write(&staging, b"collision sentinel").unwrap();

        assert!(restore_full_backup(&db, &dirs, &config, backup_id).is_err());
        assert!(db
            .get_backup(backup_id)
            .unwrap()
            .unwrap()
            .restored_at
            .is_none());
        drop(db);
        let reopened = crate::db::Database::open(&dirs.db_path()).unwrap();
        assert!(reopened
            .get_backup(backup_id)
            .unwrap()
            .unwrap()
            .restored_at
            .is_none());
        assert_eq!(std::fs::read(staging).unwrap(), b"collision sentinel");
    }

    #[test]
    fn restore_full_backup_db_failure_reopens_dirty_with_receipt_and_mixed_bytes() {
        let tmp = tempfile::tempdir().unwrap();
        let dirs = QumaDirs::from_root(tmp.path().to_path_buf());
        let runtime = dirs.spt_server.join("SPT_Runtime");
        std::fs::create_dir_all(runtime.join("SPT_Data/configs")).unwrap();
        std::fs::write(runtime.join("SPT.Server.deps.json"), "{}").unwrap();
        std::fs::write(runtime.join("SPT_Data/configs/core.json"), "{}").unwrap();
        let path = "SPT_Runtime/user/mods/CrashMod/package.json";
        let target = dirs.mod_overlay().join(path);
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        std::fs::write(&target, b"before").unwrap();
        let db = crate::db::Database::open(&dirs.db_path()).unwrap();
        let mod_id = db
            .insert_mod(
                Some(800),
                Some(801),
                "CrashMod",
                None,
                "1.0",
                "forge",
                None,
                None,
            )
            .unwrap();
        db.insert_file(mod_id, path, Some("before"), Some(6))
            .unwrap();
        let config = crate::config::Config::default();
        let backup_id = backup_full(&db, &dirs, &config).unwrap();
        std::fs::write(&target, b"current").unwrap();
        db.conn()
            .execute_batch(
                "CREATE TRIGGER full_restore_failure BEFORE INSERT ON installed_mods
                 BEGIN SELECT RAISE(ABORT, 'full restore injected DB failure'); END;",
            )
            .unwrap();

        assert!(restore_full_backup(&db, &dirs, &config, backup_id).is_err());
        assert_eq!(std::fs::read(&target).unwrap(), b"before");
        drop(db);

        let reopened = crate::db::Database::open(&dirs.db_path()).unwrap();
        assert!(reopened.get_mod(mod_id).unwrap().is_some());
        assert_eq!(reopened.list_publication_intent_ids().unwrap().len(), 1);
        let write_id = reopened.list_publication_intent_ids().unwrap().remove(0);
        let intent = reopened.publication_intent(&write_id).unwrap().unwrap();
        assert_eq!(intent.phase, "active");
        assert!(intent.final_facts.is_none());
        assert_eq!(
            reopened.headless_publication().unwrap().active.as_deref(),
            Some(write_id.as_str())
        );
        let retirement_count: i64 = reopened
            .conn()
            .query_row("SELECT count(*) FROM headless_retirements", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(retirement_count, 0);
        assert!(reopened
            .get_backup(backup_id)
            .unwrap()
            .unwrap()
            .restored_at
            .is_none());
    }

    #[test]
    fn restore_full_backup_rejects_conflicting_untracked_fallback_before_effects() {
        let tmp = tempfile::tempdir().unwrap();
        let dirs = QumaDirs::from_root(tmp.path().to_path_buf());
        let runtime = dirs.spt_server.join("SPT_Runtime");
        std::fs::create_dir_all(runtime.join("SPT_Data/configs")).unwrap();
        std::fs::write(runtime.join("SPT.Server.deps.json"), "{}").unwrap();
        std::fs::write(runtime.join("SPT_Data/configs/core.json"), "{}").unwrap();
        let path = "SPT_Runtime/user/mods/Owned/package.json";
        let target = dirs.mod_overlay().join(path);
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        std::fs::write(&target, b"owned").unwrap();
        let db = crate::db::Database::open_in_memory().unwrap();
        let owner = db
            .insert_mod(
                Some(100),
                Some(200),
                "Owned",
                None,
                "1",
                "forge",
                None,
                None,
            )
            .unwrap();
        db.insert_file(owner, path, Some("owned"), Some(5)).unwrap();
        let config = crate::config::Config::default();
        let backup_id = backup_full(&db, &dirs, &config).unwrap();
        std::fs::remove_file(&target).unwrap();
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        std::fs::write(&target, b"untracked").unwrap();
        db.delete_files_for_mod(owner).unwrap();

        let result = restore_full_backup(&db, &dirs, &config, backup_id);

        assert!(result.is_err());
        assert_eq!(std::fs::read(&target).unwrap(), b"untracked");
        assert!(db.get_mod(owner).unwrap().is_some());
        assert!(db
            .get_backup(backup_id)
            .unwrap()
            .unwrap()
            .restored_at
            .is_none());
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
        restore_full_backup(&db, &dirs, &config, backup_db_id).unwrap();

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
