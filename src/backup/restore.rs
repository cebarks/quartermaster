use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use anyhow::{ensure, Context, Result};

use super::{restore_files, BackupManifest};
use crate::{
    config::Config,
    db::Database,
    dirs::QumaDirs,
    server_transition::TransitionGuard,
    spt::scoped::{relative_path, ScopedDir},
};
use restore_files::{FileChange, RestoreFiles};

fn begin_restore<'a>(
    db: &'a Database,
    dirs: &QumaDirs,
    guard: &TransitionGuard,
) -> Result<rusqlite::Transaction<'a>> {
    guard.validate(dirs)?;
    if !dirs.is_legacy() && dirs.spt_overlay().is_mounted()? {
        anyhow::bail!(
            "runtime is mounted; stop the server and explicitly unmount before restoring"
        );
    }
    let tx =
        rusqlite::Transaction::new_unchecked(db.conn(), rusqlite::TransactionBehavior::Immediate)?;
    let unsettled: bool = db.conn().query_row(
        "SELECT EXISTS(SELECT 1 FROM queue_claims WHERE status IN ('claimed','started','uncertain'))
         OR EXISTS(SELECT 1 FROM queue_removals WHERE status IN ('reserved','uncertain'))
         OR EXISTS(SELECT 1 FROM pending_updates)", [], |row| row.get(0),
    )?;
    ensure!(
        !unsettled,
        "unsettled installation work; reconcile claims, removals and updates before restoring"
    );
    Ok(tx)
}

/// Restore a single mod while retaining verified stopped-state ownership.
/// A handled failure reverses publication, or holds the installation for recovery.
pub fn restore_mod_backup(
    db: &Database,
    dirs: &QumaDirs,
    _config: &Config,
    backup_db_id: i64,
    guard: &TransitionGuard,
) -> Result<()> {
    let tx = begin_restore(db, dirs, guard)?;
    let backup = db
        .get_backup(backup_db_id)?
        .context("mod backup not found")?;
    ensure!(backup.backup_type == "mod", "backup is not a mod backup");
    let forge_mod_id = backup
        .forge_mod_id
        .context("mod backup missing forge_mod_id")?;
    let source = open_restore_source(dirs, &backup.backup_path)?;
    let paths = backup_files(&source, Path::new(""))?;
    let installed = db.get_mod_by_forge_id(forge_mod_id)?;
    let (mut changes, shared) = restore_retirements(db, dirs, |owner| {
        installed.as_ref().is_some_and(|m| owner == Some(m.id))
    })?;
    for relative in &paths {
        changes.push(mod_payload(dirs, relative, relative.clone(), &shared));
    }
    let files = RestoreFiles::prepare(dirs, backup_db_id, &source, changes)?;
    let mod_db_id = if let Some(existing) = installed {
        db.delete_files_for_mod(existing.id)?;
        existing.id
    } else {
        db.insert_mod(
            Some(forge_mod_id),
            Some(
                backup
                    .forge_version_id
                    .context("backup missing forge_version_id")?,
            ),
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
        )?
    };
    for relative in &paths {
        let (hash, size) = files.file(&dirs.spt_server, relative)?;
        db.insert_file(
            mod_db_id,
            relative.to_str().context("invalid backup filename")?,
            Some(hash),
            Some(size),
        )?;
    }
    if let (Some(version_id), Some(version)) =
        (backup.forge_version_id, backup.mod_version.as_deref())
    {
        db.update_mod(mod_db_id, version_id, version)?;
    }
    db.set_mod_disabled(mod_db_id, false)?;
    db.set_backup_restored(backup_db_id)?;
    files.publish_and_commit(dirs, tx)?;
    tracing::info!(
        backup_db_id,
        mod_db_id,
        restored_count = paths.len(),
        "mod restored from backup"
    );
    Ok(())
}

/// Restore captured mods, profiles and config under the same stopped-state and
/// recovery contract as a per-mod Restore.
pub fn restore_full_backup(
    db: &Database,
    dirs: &QumaDirs,
    _config: &Config,
    backup_db_id: i64,
    guard: &TransitionGuard,
) -> Result<()> {
    let tx = begin_restore(db, dirs, guard)?;
    dirs.server_runtime_dir()?;
    let backup = db
        .get_backup(backup_db_id)?
        .context("full backup not found")?;
    ensure!(backup.backup_type == "full", "backup is not a full backup");
    let source = open_restore_source(dirs, &backup.backup_path)?;
    let mut changes = Vec::new();
    let manifest = full_mod_payloads(db, dirs, &source, &mut changes)?;
    let restores_config = full_settings_payloads(dirs, &source, &mut changes)?;
    let files = RestoreFiles::prepare(dirs, backup_db_id, &source, changes)?;
    if let Some(manifest) = manifest {
        record_full_manifest(db, dirs, &files, manifest)?;
    }
    db.set_backup_restored(backup_db_id)?;
    files.publish_and_commit(dirs, tx)?;
    if restores_config {
        tracing::warn!("quartermaster.toml restored — restart the web server to reload config");
    }
    tracing::info!(backup_db_id, "full backup restored");
    Ok(())
}

fn open_restore_source(dirs: &QumaDirs, path: &str) -> Result<ScopedDir> {
    let root = ScopedDir::open(&dirs.root)?;
    let path = relative_path(path)?;
    root.require_unaliased_directories(&path)?;
    root.child(&path).context("open backup directory")
}

fn backup_files(scope: &ScopedDir, root: &Path) -> Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    let mut directories = vec![root.to_owned()];
    while let Some(directory) = directories.pop() {
        for name in scope.file_names(&directory)? {
            let name = name.to_str().context("invalid backup filename")?;
            ensure!(!name.contains('\\'), "invalid backup filename");
            let path = directory.join(relative_path(name)?);
            let kind = scope
                .entry_type(&path)?
                .context("backup entry disappeared")?;
            if kind.is_dir() {
                directories.push(path);
            } else if kind.is_file() {
                files.push(path);
            } else {
                ensure!(kind.is_symlink(), "backup contains a non-regular file");
                tracing::debug!(path = %path.display(), "skipping symlink during backup restore");
            }
        }
    }
    Ok(files)
}

fn mod_payload(
    dirs: &QumaDirs,
    relative: &Path,
    source: PathBuf,
    shared: &BTreeSet<PathBuf>,
) -> FileChange {
    let root = dirs.spt_server.clone();
    let keep_shared = shared.contains(&root.join(relative));
    FileChange {
        root,
        relative: relative.into(),
        backup_relative: Some(source),
        keep_shared,
    }
}

fn restore_retirements(
    db: &Database,
    dirs: &QumaDirs,
    retires: impl Fn(Option<i64>) -> bool,
) -> Result<(Vec<FileChange>, BTreeSet<PathBuf>)> {
    let mods: BTreeMap<_, _> = db
        .list_mods()?
        .into_iter()
        .map(|m| (m.id, m.disabled))
        .collect();
    let addons: BTreeMap<_, _> = db
        .list_addons()?
        .into_iter()
        .map(|a| (a.id, a.disabled))
        .collect();
    let mut shared = BTreeSet::new();
    let mut retiring = BTreeMap::new();
    for file in db.get_all_tracked_files()? {
        let disabled = file
            .mod_id
            .and_then(|id| mods.get(&id))
            .or_else(|| file.addon_id.and_then(|id| addons.get(&id)))
            .context("tracked file has no installed owner")?;
        let root = crate::ops::resolve_mod_root(dirs, *disabled);
        let relative = relative_path(&file.file_path)?;
        let target = root.join(&relative);
        if retires(file.mod_id) {
            retiring.insert(
                target,
                FileChange {
                    root,
                    relative,
                    backup_relative: None,
                    keep_shared: false,
                },
            );
        } else {
            shared.insert(target);
        }
    }
    retiring.retain(|target, _| !shared.contains(target));
    Ok((retiring.into_values().collect(), shared))
}

fn full_mod_payloads(
    db: &Database,
    dirs: &QumaDirs,
    source: &ScopedDir,
    changes: &mut Vec<FileChange>,
) -> Result<Option<BackupManifest>> {
    let manifest_path = Path::new("manifest.json");
    let manifest: Option<BackupManifest> = if source.entry_type(manifest_path)?.is_some() {
        Some(
            serde_json::from_reader(restore_files::source_file(source, manifest_path)?)
                .context("failed to parse backup manifest")?,
        )
    } else {
        None
    };
    let Some(kind) = source.entry_type(Path::new("mods"))? else {
        ensure!(
            manifest.as_ref().is_none_or(|m| {
                m.mods.iter().all(|entry| entry.file_paths.is_empty())
                    && m.addons.iter().all(|entry| entry.file_paths.is_empty())
            }),
            "full backup is missing the mods tree named by its manifest"
        );
        return Ok(None);
    };
    ensure!(kind.is_dir(), "full backup mods entry is not a directory");
    let (retirements, shared) = restore_retirements(db, dirs, |_| true)?;
    changes.extend(retirements);
    let Some(mut manifest) = manifest else {
        tracing::warn!("full backup has no manifest.json — file-to-mod mapping will be lost");
        for path in backup_files(source, Path::new("mods"))? {
            let relative = path.strip_prefix("mods")?;
            changes.push(mod_payload(dirs, relative, path.clone(), &shared));
        }
        return Ok(Some(BackupManifest {
            mods: vec![],
            addons: vec![],
        }));
    };
    let parents: BTreeSet<_> = manifest
        .mods
        .iter()
        .filter_map(|m| m.forge_mod_id)
        .collect();
    manifest.addons.retain(|addon| {
        let found = addon
            .parent_forge_mod_id
            .is_some_and(|id| parents.contains(&id));
        if !found {
            tracing::warn!(addon = %addon.name, "parent mod not found for addon, skipping");
        }
        found
    });
    for path in manifest
        .mods
        .iter()
        .flat_map(|m| &m.file_paths)
        .chain(manifest.addons.iter().flat_map(|a| &a.file_paths))
    {
        let relative = relative_path(path)?;
        changes.push(mod_payload(
            dirs,
            &relative,
            Path::new("mods").join(&relative),
            &shared,
        ));
    }
    Ok(Some(manifest))
}

fn full_settings_payloads(
    dirs: &QumaDirs,
    source: &ScopedDir,
    changes: &mut Vec<FileChange>,
) -> Result<bool> {
    let profiles = Path::new("profiles");
    if let Some(kind) = source.entry_type(profiles)? {
        ensure!(
            kind.is_dir(),
            "full backup profiles entry is not a directory"
        );
        let root = dirs.profile_write_root()?;
        for name in source.file_names(profiles)? {
            let name = Path::new(&name);
            let target = crate::spt::profile_store::restore_target(dirs, name)?;
            changes.push(FileChange {
                root: root.clone(),
                relative: target.strip_prefix(&root)?.to_owned(),
                backup_relative: Some(profiles.join(name)),
                keep_shared: false,
            });
        }
    }
    let config = Path::new("quartermaster.toml");
    let has_config = source.entry_type(config)?.is_some();
    if has_config {
        changes.push(FileChange {
            root: dirs.root.clone(),
            relative: dirs.config_path().strip_prefix(&dirs.root)?.into(),
            backup_relative: Some(config.into()),
            keep_shared: false,
        });
    }
    Ok(has_config)
}

fn record_full_manifest(
    db: &Database,
    dirs: &QumaDirs,
    files: &RestoreFiles,
    manifest: BackupManifest,
) -> Result<()> {
    for m in db.list_mods()? {
        db.delete_files_for_mod(m.id)?;
        db.delete_mod(m.id)?;
    }
    let mut parents = BTreeMap::new();
    for m in manifest.mods {
        let id = db.insert_mod(
            m.forge_mod_id,
            m.forge_version_id,
            &m.name,
            m.slug.as_deref(),
            &m.version,
            "forge",
            None,
            None,
        )?;
        if let Some(forge_id) = m.forge_mod_id {
            parents.insert(forge_id, id);
        }
        for path in m.file_paths {
            let (hash, size) = files.file(&dirs.spt_server, &relative_path(&path)?)?;
            db.insert_file(id, &path, Some(hash), Some(size))?;
        }
    }
    for a in manifest.addons {
        let parent = a
            .parent_forge_mod_id
            .and_then(|id| parents.get(&id))
            .context("missing prepared Restore addon parent")?;
        let id = db.insert_addon(
            a.forge_addon_id,
            *parent,
            a.forge_version_id,
            &a.name,
            a.slug.as_deref(),
            &a.version,
            a.mod_version_constraint.as_deref(),
        )?;
        for path in a.file_paths {
            let (hash, size) = files.file(&dirs.spt_server, &relative_path(&path)?)?;
            db.insert_addon_file(id, &path, Some(hash), Some(size))?;
        }
    }
    Ok(())
}
