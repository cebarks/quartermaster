use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use rand::RngExt;
use serde::{Deserialize, Serialize};

use crate::db::mods::InstalledFile;
use crate::dirs::QumaDirs;

mod restore;
mod restore_files;
pub use restore::{restore_full_backup, restore_mod_backup};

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

/// Lock order: installation transition → optional SVM → DB mutex → SQLite writer.
/// Callers must check stopped state under the same guard before entering here.
/// The immediate transaction closes the check/write interval against other DB connections;
/// the transition guard covers cooperative writers across filesystem and async boundaries.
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
            &db,
            &dirs,
            &crate::config::Config::default(),
            id,
            &crate::server_transition::TransitionGuard::try_acquire(&dirs).unwrap(),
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
    fn full_profile_restore_keeps_confined_aliases_with_identical_backup_bytes() {
        use std::os::unix::fs::symlink;
        let root = tempfile::tempdir().unwrap();
        let dirs = QumaDirs::from_root(root.path().into());
        let config = crate::config::Config::default();
        let db = crate::db::Database::open_in_memory().unwrap();
        let relative = "SPT_Runtime/user/profiles";
        std::fs::create_dir_all(dirs.spt_server.join(relative)).unwrap();
        let upper = dirs.runtime_upper().join(relative);
        std::fs::create_dir_all(&upper).unwrap();
        std::fs::write(upper.join("target.json"), "saved").unwrap();
        symlink("target.json", upper.join("alias.json")).unwrap();
        let backup = backup_full(&db, &dirs, &config).unwrap();
        std::fs::write(upper.join("target.json"), "changed").unwrap();
        let guard = crate::server_transition::TransitionGuard::try_acquire(&dirs).unwrap();
        restore_full_backup(&db, &dirs, &config, backup, &guard).unwrap();
        assert_eq!(
            std::fs::read_link(upper.join("alias.json")).unwrap(),
            Path::new("target.json")
        );
        assert_eq!(std::fs::read(upper.join("target.json")).unwrap(), b"saved");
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
                &db,
                &dirs,
                &config,
                id,
                &crate::server_transition::TransitionGuard::try_acquire(&dirs).unwrap(),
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
    fn mod_restore_keeps_originals_after_commit_failure() {
        failed_restore_preserves_installation(false);
    }

    #[test]
    fn full_restore_keeps_originals_after_commit_failure() {
        failed_restore_preserves_installation(true);
    }

    fn failed_restore_preserves_installation(full: bool) {
        let (root, db, mod_id, config) = test_backup_env();
        let dirs = QumaDirs::from_legacy(root.path().into());
        let current = "SPT/user/mods/TestMod/package.json";
        let backup_only = "SPT/user/mods/TestMod/old/data";
        let current_only = "SPT/user/mods/TestMod/new/data";
        let profile = "SPT/user/profiles/player.json";
        for path in [backup_only, profile, "quartermaster.toml"] {
            let path = root.path().join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, b"backup bytes").unwrap();
        }
        db.insert_file(mod_id, backup_only, None, None).unwrap();
        let backup_id = if full {
            backup_full(&db, &dirs, &config).unwrap()
        } else {
            backup_mod(&db, &dirs, &config, mod_id, "manual").unwrap()
        };
        std::fs::remove_dir_all(root.path().join(backup_only).parent().unwrap()).unwrap();
        for path in [current, current_only, profile, "quartermaster.toml"] {
            let path = root.path().join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, b"pre-restore bytes").unwrap();
        }
        db.delete_files_for_mod(mod_id).unwrap();
        for file in [current, current_only] {
            db.insert_file(mod_id, file, Some("pre-restore-hash"), Some(17))
                .unwrap();
        }
        db.update_mod(mod_id, 201, "2").unwrap();
        // The timestamp write succeeds. Only COMMIT, after normal publication,
        // fails the deferred constraint. Use a real SQLite transaction error.
        db.conn()
            .execute_batch(
                "CREATE TEMP TABLE restore_parent(id INTEGER PRIMARY KEY);
                 CREATE TEMP TABLE restore_guard(id INTEGER REFERENCES restore_parent(id)
                     DEFERRABLE INITIALLY DEFERRED);
                 CREATE TEMP TRIGGER reject_restore_commit AFTER UPDATE OF restored_at ON backups
                 BEGIN INSERT INTO restore_guard VALUES(1); END;",
            )
            .unwrap();
        let guard = crate::server_transition::TransitionGuard::try_acquire(&dirs).unwrap();
        let error = if full {
            restore_full_backup(&db, &dirs, &config, backup_id, &guard)
        } else {
            restore_mod_backup(&db, &dirs, &config, backup_id, &guard)
        }
        .unwrap_err();
        assert!(format!("{error:#}").contains("FOREIGN KEY constraint failed"));
        assert!(db.conn().is_autocommit());
        assert!(db
            .get_backup(backup_id)
            .unwrap()
            .unwrap()
            .restored_at
            .is_none());
        assert_eq!(
            db.get_mod(mod_id).unwrap().unwrap().forge_version_id,
            Some(201)
        );
        let mut paths: Vec<_> = db
            .get_files_for_mod(mod_id)
            .unwrap()
            .into_iter()
            .map(|row| (row.file_path, row.file_hash))
            .collect();
        paths.sort();
        assert_eq!(
            paths,
            [current_only, current].map(|path| (path.into(), Some("pre-restore-hash".to_string())))
        );
        for path in [current, current_only, profile, "quartermaster.toml"] {
            assert_eq!(
                std::fs::read(root.path().join(path)).ok().as_deref(),
                Some(b"pre-restore bytes".as_slice()),
                "changed file: {path}"
            );
        }
        assert!(
            !root.path().join(backup_only).parent().unwrap().exists(),
            "Restore left an originally absent directory or payload"
        );
        assert!(
            !root.path().join(".quma-restore-recovery.json").exists(),
            "verified reversal should not hold the installation"
        );
    }

    #[test]
    fn mod_restore_destination_error_does_not_remove_live_files() {
        let (root, db, mod_id, config) = test_backup_env();
        let dirs = QumaDirs::from_legacy(root.path().into());
        let relative = "SPT/user/mods/TestMod/package.json";
        let blocked = "SPT/user/mods/TestMod/second-file";
        std::fs::write(root.path().join(blocked), b"backup second file").unwrap();
        db.insert_file(mod_id, blocked, None, None).unwrap();
        let backup_id = backup_mod(&db, &dirs, &config, mod_id, "manual").unwrap();
        db.delete_files_for_mod(mod_id).unwrap();
        db.insert_file(mod_id, relative, Some("live"), None)
            .unwrap();
        std::fs::remove_file(root.path().join(blocked)).unwrap();
        std::fs::create_dir(root.path().join(blocked)).unwrap();
        std::fs::write(root.path().join(blocked).join("unrelated"), b"keep").unwrap();
        std::fs::write(root.path().join(relative), b"pre-restore bytes").unwrap();
        let guard = crate::server_transition::TransitionGuard::try_acquire(&dirs).unwrap();
        let result = restore_mod_backup(&db, &dirs, &config, backup_id, &guard);
        assert!(result.is_err());
        assert_eq!(
            std::fs::read(root.path().join(relative)).ok().as_deref(),
            Some(b"pre-restore bytes".as_slice())
        );
        assert_eq!(
            std::fs::read(root.path().join(blocked).join("unrelated")).unwrap(),
            b"keep"
        );
        assert_eq!(db.get_files_for_mod(mod_id).unwrap().len(), 1);
        assert!(db
            .get_backup(backup_id)
            .unwrap()
            .unwrap()
            .restored_at
            .is_none());
    }

    #[test]
    fn full_restore_missing_manifest_member_is_inert() {
        let (root, db, mod_id, config) = test_backup_env();
        let dirs = QumaDirs::from_legacy(root.path().into());
        let backup_id = backup_full(&db, &dirs, &config).unwrap();
        let backup = db.get_backup(backup_id).unwrap().unwrap();
        let relative = "SPT/user/mods/TestMod/package.json";
        std::fs::remove_file(
            root.path()
                .join(backup.backup_path)
                .join("mods")
                .join(relative),
        )
        .unwrap();
        let live = root.path().join(relative);
        std::fs::write(&live, b"pre-restore bytes").unwrap();
        let guard = crate::server_transition::TransitionGuard::try_acquire(&dirs).unwrap();
        let result = restore_full_backup(&db, &dirs, &config, backup_id, &guard);
        assert_eq!(
            std::fs::read(&live).ok().as_deref(),
            Some(b"pre-restore bytes".as_slice())
        );
        assert!(result.is_err());
        assert_eq!(db.get_files_for_mod(mod_id).unwrap().len(), 1);
        assert!(db
            .get_backup(backup_id)
            .unwrap()
            .unwrap()
            .restored_at
            .is_none());
    }

    #[test]
    fn full_restore_missing_mod_tree_does_not_publish_config() {
        let (root, db, _mod_id, config) = test_backup_env();
        let dirs = QumaDirs::from_legacy(root.path().into());
        std::fs::write(dirs.config_path(), "old config").unwrap();
        let id = backup_full(&db, &dirs, &config).unwrap();
        let backup = db.get_backup(id).unwrap().unwrap();
        std::fs::remove_dir_all(dirs.root.join(backup.backup_path).join("mods")).unwrap();
        std::fs::write(dirs.config_path(), "live config").unwrap();
        let guard = crate::server_transition::TransitionGuard::try_acquire(&dirs).unwrap();
        let result = restore_full_backup(&db, &dirs, &config, id, &guard);
        assert_eq!(std::fs::read(dirs.config_path()).unwrap(), b"live config");
        assert!(result.is_err());
    }

    #[test]
    fn successful_mod_restore_prunes_only_empty_retired_directories() {
        let (root, db, mod_id, config) = test_backup_env();
        let dirs = QumaDirs::from_legacy(root.path().into());
        let id = backup_mod(&db, &dirs, &config, mod_id, "manual").unwrap();
        let extra = "SPT/user/mods/TestMod/obsolete/empty-after-restore/file";
        let path = dirs.root.join(extra);
        let retired = path.parent().unwrap();
        let unrelated = retired.parent().unwrap().join("untracked");
        std::fs::create_dir_all(retired).unwrap();
        std::fs::write(&path, "tracked").unwrap();
        std::fs::write(&unrelated, "keep").unwrap();
        db.insert_file(mod_id, extra, None, None).unwrap();
        let guard = crate::server_transition::TransitionGuard::try_acquire(&dirs).unwrap();
        restore_mod_backup(&db, &dirs, &config, id, &guard).unwrap();
        assert!(!retired.exists());
        assert_eq!(std::fs::read(unrelated).unwrap(), b"keep");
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
            &db,
            &dirs,
            &config,
            backup_db_id,
            &crate::server_transition::TransitionGuard::try_acquire(&dirs).unwrap(),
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
            &db,
            &dirs,
            &config,
            backup_db_id,
            &crate::server_transition::TransitionGuard::try_acquire(&dirs).unwrap(),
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
            &db,
            &dirs,
            &config,
            backup_db_id,
            &crate::server_transition::TransitionGuard::try_acquire(&dirs).unwrap(),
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
