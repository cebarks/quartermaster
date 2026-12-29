#[cfg(test)]
use std::path::Path;

use anyhow::Context;

use crate::config::Config;
use crate::db::Database;

/// DB-only compatibility entry point. File moves require the explicit stopped,
/// unmounted PreparedUpdate capability below.
pub fn migrate_modsync_to_convoy_with_dirs(
    config: &Config,
    db: &Database,
    dirs: &crate::dirs::QumaDirs,
) -> anyhow::Result<bool> {
    let transition = crate::server_transition::TransitionGuard::try_acquire(dirs)?;
    if !db.list_groups()?.is_empty() {
        return Ok(false);
    }
    let policy_guards = crate::headless::exclusions::lifecycle::acquire_all(dirs)?;
    let file_repair = has_legacy_group_directories(dirs)?;
    if file_repair {
        anyhow::bail!("legacy Convoy directory moves require PreparedUpdate authority");
    }
    migrate_modsync_to_convoy_under_transition_with_dirs(
        config,
        db,
        dirs,
        &transition,
        None,
        false,
        policy_guards,
    )
}

pub(crate) fn migrate_modsync_to_convoy_under_transition_with_dirs(
    config: &Config,
    db: &Database,
    dirs: &crate::dirs::QumaDirs,
    transition: &crate::server_transition::TransitionGuard,
    prepared: Option<&crate::server_transition::PreparedUpdate>,
    file_repair: bool,
    policy_guards: Vec<std::sync::Arc<crate::headless::exclusions::PolicyOperationGuard>>,
) -> anyhow::Result<bool> {
    transition.validate(dirs)?;
    if let Some(prepared) = prepared {
        prepared.validate(dirs)?;
        anyhow::ensure!(
            prepared.retained_transition().validate(dirs).is_ok(),
            "prepared import authority belongs to another installation"
        );
    }
    anyhow::ensure!(
        policy_guards.len() == crate::config::MAX_HEADLESS_CLIENTS as usize,
        "Convoy import requires the complete managed-client policy guard set"
    );
    for (offset, guard) in policy_guards.iter().enumerate() {
        guard.validate(dirs, offset as u32 + 1)?;
    }
    let existing = db.list_groups()?;
    if !existing.is_empty() {
        return Ok(false);
    }

    if file_repair {
        let prepared = prepared.context(
            "legacy Convoy directory moves require stopped, unmounted PreparedUpdate authority",
        )?;
        apply_legacy_file_repair(db, dirs, transition, prepared)?;
    }

    let modsync = match &config.modsync {
        Some(ms) => ms,
        None => return Ok(false),
    };

    if modsync.groups.is_empty() {
        return Ok(false);
    }

    let tx = db.begin_transaction()?;
    let result = (|| -> anyhow::Result<bool> {
        let mut migrated = false;

        for (slug, group) in &modsync.groups {
            // Drop disabled groups — their mods become ungrouped (default required)
            if !group.enabled.unwrap_or(true) {
                tracing::info!(
                    "dropping disabled modsync group '{}' during convoy migration — \
                     member mods will be ungrouped (required)",
                    slug
                );
                continue;
            }

            let group_id = db.insert_group(
                &group.display_name,
                slug,
                "required",
                group.exclude_headless,
            )?;

            for &forge_id in &group.members {
                if let Some(m) = db.get_mod_by_forge_id(forge_id)? {
                    db.set_mod_group(m.id, Some(group_id))?;
                }
            }

            migrated = true;
        }

        Ok(migrated)
    })();
    let migrated = match result {
        Ok(migrated) => migrated,
        Err(error) => {
            drop(tx);
            return Err(error);
        }
    };
    tx.commit()?;

    if migrated {
        tracing::info!("migrated modsync groups to convoy DB tables");
    }

    Ok(migrated)
}

#[cfg(test)]
fn migrate_modsync_to_convoy(
    config: &Config,
    db: &Database,
    spt_dir: &Path,
) -> anyhow::Result<bool> {
    let dirs = crate::dirs::QumaDirs::from_legacy(spt_dir.to_path_buf());
    let prepared = crate::server_transition::test_prepared(&dirs);
    migrate_modsync_to_convoy_under_transition_with_dirs(
        config,
        db,
        &dirs,
        prepared.transition_guard(),
        Some(&prepared),
        has_legacy_group_directories(&dirs)?,
        crate::headless::exclusions::lifecycle::acquire_all(&dirs)?,
    )
}

/// Whether the actual mod-overlay contains pending legacy file repair.
pub(crate) fn has_legacy_group_directories(dirs: &crate::dirs::QumaDirs) -> anyhow::Result<bool> {
    let plugins = dirs.mod_overlay().join("BepInEx/plugins");
    let metadata = match std::fs::symlink_metadata(&plugins) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.into()),
    };
    anyhow::ensure!(
        metadata.is_dir(),
        "Convoy plugin root is not a real directory"
    );
    for entry in std::fs::read_dir(&plugins)? {
        let entry = entry?;
        let name = entry.file_name();
        let kind = entry.file_type()?;
        anyhow::ensure!(!kind.is_symlink(), "symlink in Convoy plugin root");
        if name.to_string_lossy().starts_with("quma-") && kind.is_dir() {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Apply the single legacy quma-<slug> publication. File bytes move only with
/// prepared stopped/unmounted authority and a durable publication intent.
#[derive(Debug)]
struct MoveFile {
    row: crate::db::mods::InstalledFile,
    old_path: String,
    new_path: String,
    old_fact: crate::headless::publication::SourceFact,
    new_fact: crate::headless::publication::SourceFact,
}

struct MovePlan {
    files: Vec<MoveFile>,
    directories: Vec<String>,
    before: Vec<crate::headless::publication::SourceFact>,
    affected: Vec<crate::headless::publication::SourceFact>,
    metadata_before: Vec<crate::headless::publication::MetadataOwner>,
    metadata_after: Vec<crate::headless::publication::MetadataOwner>,
    layout: crate::spt::layout::RuntimeLayout,
    layer_identity: crate::spt::scoped::PublicationIdentity,
}

fn apply_legacy_file_repair(
    db: &Database,
    dirs: &crate::dirs::QumaDirs,
    transition: &crate::server_transition::TransitionGuard,
    prepared: &crate::server_transition::PreparedUpdate,
) -> anyhow::Result<()> {
    prepared.validate(dirs)?;
    let plan = build_move_plan(db, dirs)?;
    if plan.files.is_empty() {
        remove_empty_legacy_directories(dirs, &plan.directories)?;
        return Ok(());
    }

    let mut before = plan.before.clone();
    let mut affected = plan.affected.clone();
    before.sort_by(|left, right| left.path.cmp(&right.path));
    affected.sort_by(|left, right| left.path.cmp(&right.path));
    let retirements = plan
        .files
        .iter()
        .map(|file| crate::headless::publication::RetirementWitness {
            source_path: file.old_path.clone(),
            prior_sha256: file.old_fact.sha256.clone().expect("present fact has hash"),
            role: crate::headless::provisioning::inventory::locator_role(std::path::Path::new(
                &file.old_path,
            ))
            .to_owned(),
            reason: "Convoy legacy path move".into(),
        })
        .collect();
    let metadata = crate::headless::publication::MetadataEvidence::new(
        crate::headless::publication::MetadataState::Owners(plan.metadata_before.clone()),
        crate::headless::publication::MetadataState::Owners(plan.metadata_after.clone()),
    );
    let intent = crate::headless::publication::WriteIntent::new(
        crate::headless::publication::next_write_id("convoy-import"),
        None,
        affected,
        Some(crate::headless::publication::BootFence::Stopped),
    )
    .with_before(before)
    .with_metadata(metadata)
    .with_retirements(retirements);
    let publication =
        crate::headless::publication::PublicationWrite::begin(dirs, db, transition, intent)?;

    prepared.validate(dirs)?;
    validate_move_roots(dirs, &plan)?;
    let overlay = crate::spt::scoped::ScopedDir::open(&dirs.mod_overlay())?;
    for file in &plan.files {
        let current = crate::headless::publication::source_fact_from_file_at_layer(
            dirs,
            crate::headless::publication::SourceLayer::ModOverlay,
            &file.old_path,
        )?;
        anyhow::ensure!(
            current == file.old_fact,
            "Convoy source changed: {}",
            file.old_path
        );
        let target = std::path::Path::new(&file.new_path);
        if let Some(parent) = target.parent() {
            overlay.create_dir_all(parent)?;
        }
        overlay.rename_noreplace(std::path::Path::new(&file.old_path), target)?;
        let moved = overlay.read_file_no_alias(target)?;
        moved.sync_all()?;
        sync_directory_chain(
            &dirs.mod_overlay(),
            target.parent().unwrap_or(std::path::Path::new(".")),
            std::path::Path::new("BepInEx/plugins"),
        )?;
        sync_directory_chain(
            &dirs.mod_overlay(),
            std::path::Path::new(&file.old_path)
                .parent()
                .unwrap_or(std::path::Path::new(".")),
            std::path::Path::new("BepInEx/plugins"),
        )?;
    }
    prepared.validate(dirs)?;
    validate_move_roots(dirs, &plan)?;

    let tx = db.begin_transaction()?;
    let current_files = db.get_all_tracked_files()?;
    let by_id: std::collections::BTreeMap<_, _> = current_files
        .into_iter()
        .map(|file| (file.id, file))
        .collect();
    for file in &plan.files {
        let current = by_id
            .get(&file.row.id)
            .context("tracked Convoy file disappeared before metadata update")?;
        anyhow::ensure!(
            current.file_path == file.old_path
                && current.mod_id == file.row.mod_id
                && current.addon_id == file.row.addon_id
                && current.file_hash == file.row.file_hash
                && current.file_size == file.row.file_size,
            "tracked Convoy metadata changed before path update: {}",
            file.old_path
        );
        anyhow::ensure!(
            db.rename_file_path(file.row.id, &file.new_path)? == 1,
            "tracked Convoy path update did not match one row: {}",
            file.old_path
        );
    }
    tx.commit()?;
    remove_empty_legacy_directories(dirs, &plan.directories)?;
    sync_directory(&dirs.mod_overlay(), std::path::Path::new("BepInEx/plugins"))?;
    prepared.validate(dirs)?;
    validate_move_roots(dirs, &plan)?;
    publication.seal(db, transition)?;
    Ok(())
}

fn build_move_plan(db: &Database, dirs: &crate::dirs::QumaDirs) -> anyhow::Result<MovePlan> {
    let layer = dirs.mod_overlay();
    let scope = crate::spt::scoped::ScopedDir::open(&layer)?;
    let plugins = std::path::Path::new("BepInEx/plugins");
    let groups = scope.file_names(plugins)?;
    let mut group_paths = Vec::new();
    for name in groups {
        let name = name.to_str().context("non-UTF-8 Convoy directory name")?;
        let path = plugins.join(name);
        let Some(kind) = scope.entry_type(&path)? else {
            anyhow::bail!(
                "Convoy plugin entry disappeared during preflight: {}",
                path.display()
            );
        };
        anyhow::ensure!(
            !kind.is_symlink(),
            "symlink in Convoy plugin tree: {}",
            path.display()
        );
        if name.starts_with("quma-") && kind.is_dir() {
            group_paths.push(path);
        }
    }
    group_paths.sort();

    let mut tracked = std::collections::BTreeMap::new();
    for file in db.get_all_tracked_files()? {
        if file.file_path.starts_with("BepInEx/plugins/quma-") {
            anyhow::ensure!(
                tracked.insert(file.file_path.clone(), file).is_none(),
                "duplicate tracked Convoy source path"
            );
        }
    }
    let mut files = Vec::new();
    let mut directories = Vec::new();
    let mut target_names = std::collections::BTreeSet::new();
    for group in &group_paths {
        collect_legacy_tree(
            dirs,
            &scope,
            group,
            &mut directories,
            &mut files,
            &mut tracked,
        )?;
    }
    files.sort_by(|left, right| left.old_path.cmp(&right.old_path));
    anyhow::ensure!(
        tracked.is_empty(),
        "tracked Convoy source path is absent from the backing tree"
    );
    for file in &files {
        let folded = file.new_path.to_ascii_lowercase();
        anyhow::ensure!(
            target_names.insert(folded),
            "Convoy targets alias by portable case: {}",
            file.new_path
        );
    }
    ensure_no_ancestor_aliases(&files)?;

    let mut before = Vec::new();
    let mut affected = Vec::new();
    let mut absences = Vec::new();
    for file in &files {
        before.push(file.old_fact.clone());
        before.push(crate::headless::publication::source_fact_absent(
            &file.new_path,
        ));
        affected.push(file.new_fact.clone());
        affected.push(crate::headless::publication::source_fact_absent(
            &file.old_path,
        ));
        absences.push(crate::headless::publication::source_fact_absent(
            &file.new_path,
        ));
    }
    crate::headless::publication::verify_source_facts(dirs, &absences)?;

    let mapping: std::collections::BTreeMap<_, _> = files
        .iter()
        .map(|file| (file.old_path.as_str(), file.new_path.as_str()))
        .collect();
    let (metadata_before, metadata_after) = metadata_owners(db, &mapping)?;
    let layout = crate::spt::layout::detect_layout(&dirs.spt_server)?;
    let layer_identity = crate::spt::scoped::ScopedDir::open(&layer)?.identity()?;
    directories.sort_by_key(|path| std::cmp::Reverse(path.matches('/').count()));
    Ok(MovePlan {
        files,
        directories,
        before,
        affected,
        metadata_before,
        metadata_after,
        layout,
        layer_identity,
    })
}

fn collect_legacy_tree(
    dirs: &crate::dirs::QumaDirs,
    scope: &crate::spt::scoped::ScopedDir,
    directory: &std::path::Path,
    directories: &mut Vec<String>,
    files: &mut Vec<MoveFile>,
    tracked: &mut std::collections::BTreeMap<String, crate::db::mods::InstalledFile>,
) -> anyhow::Result<()> {
    directories.push(directory.to_string_lossy().into_owned());
    for name in scope.file_names(directory)? {
        let name = name
            .to_str()
            .context("non-UTF-8 entry in legacy Convoy directory")?;
        let path = directory.join(name);
        let kind = scope
            .entry_type(&path)?
            .context("Convoy path disappeared during enumeration")?;
        anyhow::ensure!(
            !kind.is_symlink(),
            "symlink in legacy Convoy tree: {}",
            path.display()
        );
        if kind.is_dir() {
            collect_legacy_tree(dirs, scope, &path, directories, files, tracked)?;
            continue;
        }
        anyhow::ensure!(
            kind.is_file(),
            "unsupported object in legacy Convoy tree: {}",
            path.display()
        );
        let old_path = path.to_str().context("non-UTF-8 Convoy path")?.to_owned();
        let row = tracked
            .remove(&old_path)
            .context(format!("untracked bytes in legacy Convoy tree: {old_path}"))?;
        let old_fact = crate::headless::publication::source_fact_from_file_at_layer(
            dirs,
            crate::headless::publication::SourceLayer::ModOverlay,
            &old_path,
        )?;
        anyhow::ensure!(
            row.file_size
                .map(|size| size as u64)
                .is_none_or(|size| size == old_fact.size.unwrap_or_default()),
            "tracked Convoy file size differs from backing bytes: {old_path}"
        );
        let new_path = old_path
            .strip_prefix("BepInEx/plugins/quma-")
            .and_then(|path| path.split_once('/').map(|(_, rest)| rest))
            .map(|rest| format!("BepInEx/plugins/{rest}"))
            .context("legacy Convoy path lacks quma group component")?;
        let mut new_fact = old_fact.clone();
        new_fact.path = new_path.clone();
        new_fact.provenance = crate::headless::publication::SourceProvenance::Present {
            layer: crate::headless::publication::SourceLayer::ModOverlay,
            identity: None,
        };
        files.push(MoveFile {
            row,
            old_path,
            new_path,
            old_fact,
            new_fact,
        });
    }
    Ok(())
}

fn metadata_owners(
    db: &Database,
    mapping: &std::collections::BTreeMap<&str, &str>,
) -> anyhow::Result<(
    Vec<crate::headless::publication::MetadataOwner>,
    Vec<crate::headless::publication::MetadataOwner>,
)> {
    let mut before = Vec::new();
    let mut after = Vec::new();
    for owner in db.list_mods()? {
        let files = db.get_files_for_mod(owner.id)?;
        let old = crate::ops::metadata_mod(&owner, &files);
        let mut next_files = files;
        for file in &mut next_files {
            if let Some(path) = mapping.get(file.file_path.as_str()) {
                file.file_path = (*path).to_owned();
            }
        }
        before.push(old);
        after.push(crate::ops::metadata_mod(&owner, &next_files));
    }
    for owner in db.list_addons()? {
        let files = db.get_files_for_addon(owner.id)?;
        let old = crate::ops::metadata_addon(&owner, &files);
        let mut next_files = files;
        for file in &mut next_files {
            if let Some(path) = mapping.get(file.file_path.as_str()) {
                file.file_path = (*path).to_owned();
            }
        }
        before.push(old);
        after.push(crate::ops::metadata_addon(&owner, &next_files));
    }
    before
        .sort_by(|left, right| (left.kind.as_str(), left.id).cmp(&(right.kind.as_str(), right.id)));
    after
        .sort_by(|left, right| (left.kind.as_str(), left.id).cmp(&(right.kind.as_str(), right.id)));
    Ok((before, after))
}

fn ensure_no_ancestor_aliases(files: &[MoveFile]) -> anyhow::Result<()> {
    let paths: std::collections::BTreeSet<_> =
        files.iter().map(|file| file.new_path.as_str()).collect();
    for path in &paths {
        let mut parent = std::path::Path::new(path).parent();
        while let Some(candidate) = parent {
            if paths.contains(candidate.to_string_lossy().as_ref()) {
                anyhow::bail!(
                    "Convoy target file/directory conflict at {}",
                    candidate.display()
                );
            }
            parent = candidate.parent();
        }
    }
    Ok(())
}

fn validate_move_roots(dirs: &crate::dirs::QumaDirs, plan: &MovePlan) -> anyhow::Result<()> {
    anyhow::ensure!(
        crate::spt::layout::detect_layout(&dirs.spt_server)? == plan.layout,
        "SPT layout changed during Convoy import"
    );
    let current = crate::spt::scoped::ScopedDir::open(&dirs.mod_overlay())?.identity()?;
    anyhow::ensure!(
        current.same_object(&plan.layer_identity),
        "Convoy mod-overlay root changed during import"
    );
    Ok(())
}

fn remove_empty_legacy_directories(
    dirs: &crate::dirs::QumaDirs,
    directories: &[String],
) -> anyhow::Result<()> {
    let root = dirs.mod_overlay();
    for relative in directories {
        let path = root.join(relative);
        std::fs::remove_dir(&path)
            .with_context(|| format!("remove empty legacy Convoy directory {}", path.display()))?;
        if let Some(parent) = std::path::Path::new(relative).parent() {
            sync_directory(&root, parent)?;
        }
    }
    Ok(())
}

fn sync_directory_chain(
    root: &std::path::Path,
    mut relative: &std::path::Path,
    stop: &std::path::Path,
) -> anyhow::Result<()> {
    loop {
        sync_directory(root, relative)?;
        if relative == stop {
            break;
        }
        relative = relative
            .parent()
            .context("directory sync path escaped its plugin root")?;
        anyhow::ensure!(
            relative.starts_with(stop),
            "directory sync path escaped its plugin root"
        );
    }
    Ok(())
}

fn sync_directory(root: &std::path::Path, relative: &std::path::Path) -> anyhow::Result<()> {
    let path = root.join(relative);
    std::fs::File::open(&path)
        .with_context(|| format!("open directory for sync: {}", path.display()))?
        .sync_all()
        .with_context(|| format!("sync directory: {}", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn owned_import_config() -> Config {
        let groups = [("alpha", "Alpha", 101, true), ("beta", "Beta", 102, false)]
            .into_iter()
            .map(|(slug, name, member, exclude_headless)| {
                (
                    slug.to_owned(),
                    crate::config::ModSyncGroup {
                        display_name: name.to_owned(),
                        members: vec![member],
                        enabled: Some(true),
                        enforced: None,
                        silent: None,
                        restart_required: None,
                        exclude_headless,
                    },
                )
            })
            .collect();
        Config {
            modsync: Some(crate::config::ModSyncConfig {
                enabled: true,
                enforced: false,
                silent: false,
                restart_required: false,
                extra_sync_paths: vec![],
                exclusions: vec![],
                overrides: BTreeMap::new(),
                groups,
            }),
            ..Config::default()
        }
    }

    fn seed_owned_import(db: &Database, root: &Path) {
        for (id, name, slug) in [(101, "Alpha", "alpha"), (102, "Beta", "beta")] {
            db.insert_mod(Some(id), None, name, Some(slug), "1", "local", None, None)
                .unwrap();
            let mod_id = db.get_mod_by_forge_id(id).unwrap().unwrap().id;
            let relative = format!("BepInEx/plugins/quma-{slug}/{name}/plugin.dll");
            let path = root.join(&relative);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, name.as_bytes()).unwrap();
            db.insert_file(mod_id, &relative, None, Some(name.len() as i64))
                .unwrap();
        }
    }

    #[test]
    fn owned_materializations_convoy_import_failure_retry_remains_pending() {
        // Break caught: autocommitted first group poisons the populated-table
        // no-op check, so a failed import can never finish on startup retry.
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("migration.db");
        let db = Database::open(&path).unwrap();
        seed_owned_import(&db, tmp.path());
        let config = owned_import_config();
        db.conn()
            .execute_batch(
                "CREATE TRIGGER owned_import_assignment_failure
             BEFORE UPDATE OF group_id ON installed_mods
             WHEN NEW.group_id IS NOT NULL
             BEGIN SELECT RAISE(ABORT, 'owned-import injected assignment failure'); END;",
            )
            .unwrap();
        let error = migrate_modsync_to_convoy(&config, &db, tmp.path()).unwrap_err();
        assert!(
            format!("{error:#}").contains("owned-import injected assignment failure"),
            "wrong fault: {error:#}"
        );
        // Reopen through SQLite, never open/close the live DB inode ourselves.
        drop(db);
        let db = Database::open(&path).unwrap();
        let surviving = db.list_groups().unwrap();
        let assignments: Vec<_> = [101, 102]
            .into_iter()
            .map(|id| db.get_mod_by_forge_id(id).unwrap().unwrap().group_id)
            .collect();
        // The old API has no pure probe. A second actual attempt with the fault
        // still armed must encounter pending work, not report a false no-op.
        let still_pending = migrate_modsync_to_convoy(&config, &db, tmp.path());
        db.conn()
            .execute_batch("DROP TRIGGER owned_import_assignment_failure;")
            .unwrap();
        let retry = migrate_modsync_to_convoy(&config, &db, tmp.path()).unwrap();
        let final_groups = db.list_groups().unwrap();
        let final_assignments: Vec<_> = [101, 102]
            .into_iter()
            .map(|id| db.get_mod_by_forge_id(id).unwrap().unwrap().group_id)
            .collect();
        println!("CONVOY_IMPORT failure={error:#} survived={} assignments={assignments:?} pending_retry={still_pending:?} successful_retry={retry} final_groups={} final_assignments={final_assignments:?}", surviving.len(), final_groups.len());
        assert!(surviving.is_empty(), "failed Convoy import persisted a partial group; retry={retry} pending={still_pending:?}");
        assert_eq!(
            assignments,
            vec![None, None],
            "failed import persisted membership"
        );
        let pending_error = still_pending.expect_err("partial import incorrectly reported NoOp");
        assert!(format!("{pending_error:#}").contains("owned-import injected assignment failure"));
        assert!(retry, "retry skipped necessary legacy import");
        assert_eq!(final_groups.len(), 2);
        for (slug, name, forge_id, excluded) in
            [("alpha", "Alpha", 101, true), ("beta", "Beta", 102, false)]
        {
            let group = final_groups.iter().find(|g| g.slug == slug).unwrap();
            assert_eq!(group.name, name);
            assert_eq!(group.tier, "required");
            assert_eq!(group.exclude_headless, excluded);
            assert_eq!(
                db.get_mod_by_forge_id(forge_id).unwrap().unwrap().group_id,
                Some(group.id)
            );
            assert_eq!(
                std::fs::read(
                    tmp.path()
                        .join(format!("BepInEx/plugins/{name}/plugin.dll"))
                )
                .unwrap(),
                name.as_bytes()
            );
            assert!(!tmp
                .path()
                .join(format!("BepInEx/plugins/quma-{slug}"))
                .exists());
        }
        let paths: Vec<_> = db
            .get_all_tracked_files()
            .unwrap()
            .into_iter()
            .map(|f| f.file_path)
            .collect();
        assert_eq!(paths.len(), 2);
        assert!(paths.contains(&"BepInEx/plugins/Alpha/plugin.dll".to_owned()));
        assert!(paths.contains(&"BepInEx/plugins/Beta/plugin.dll".to_owned()));
        assert!(!migrate_modsync_to_convoy(&config, &db, tmp.path()).unwrap());
    }

    #[test]
    fn owned_materializations_convoy_prepopulated_groups_are_untouched() {
        // Break caught: the new retry protocol imports over an operator-populated table.
        let tmp = tempfile::tempdir().unwrap();
        let dirs = crate::dirs::QumaDirs::from_root(tmp.path().to_path_buf());
        std::fs::create_dir_all(&dirs.spt_server).unwrap();
        let db = Database::open(&tmp.path().join("migration.db")).unwrap();
        seed_owned_import(&db, &dirs.mod_overlay());
        let original = db
            .insert_group("Operator", "operator", "optional", true)
            .unwrap();
        let alpha = db.get_mod_by_forge_id(101).unwrap().unwrap().id;
        db.set_mod_group(alpha, Some(original)).unwrap();
        assert!(!migrate_modsync_to_convoy_with_dirs(&owned_import_config(), &db, &dirs).unwrap());
        let groups = db.list_groups().unwrap();
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].id, original);
        assert_eq!(groups[0].name, "Operator");
        assert_eq!(groups[0].slug, "operator");
        assert_eq!(groups[0].tier, "optional");
        assert!(groups[0].exclude_headless);
        assert_eq!(
            db.get_mod_by_forge_id(101).unwrap().unwrap().group_id,
            Some(original)
        );
        assert_eq!(db.get_mod_by_forge_id(102).unwrap().unwrap().group_id, None);
        for (slug, name) in [("alpha", "Alpha"), ("beta", "Beta")] {
            assert_eq!(
                std::fs::read(
                    dirs.mod_overlay()
                        .join(format!("BepInEx/plugins/quma-{slug}/{name}/plugin.dll"))
                )
                .unwrap(),
                name.as_bytes()
            );
            assert!(!dirs
                .mod_overlay()
                .join(format!("BepInEx/plugins/{name}"))
                .exists());
        }
        assert!(db
            .get_all_tracked_files()
            .unwrap()
            .iter()
            .all(|f| f.file_path.starts_with("BepInEx/plugins/quma-")));
    }

    #[test]
    fn t_only_entry_point_refuses_legacy_file_moves() {
        let temp = tempfile::tempdir().unwrap();
        let dirs = crate::dirs::QumaDirs::from_root(temp.path().to_path_buf());
        std::fs::create_dir_all(&dirs.spt_server).unwrap();
        let db = Database::open_in_memory().unwrap();
        seed_owned_import(&db, &dirs.mod_overlay());

        let result = migrate_modsync_to_convoy_with_dirs(&owned_import_config(), &db, &dirs);
        assert!(result.is_err(), "T-only migration moved prepared backing");
        assert!(dirs
            .mod_overlay()
            .join("BepInEx/plugins/quma-alpha/Alpha/plugin.dll")
            .exists());
        assert!(db.list_groups().unwrap().is_empty());
    }

    #[test]
    fn second_destination_collision_is_preflighted_before_any_move() {
        let temp = tempfile::tempdir().unwrap();
        let dirs = crate::dirs::QumaDirs::from_root(temp.path().to_path_buf());
        std::fs::create_dir_all(&dirs.spt_server).unwrap();
        let db = Database::open_in_memory().unwrap();
        seed_owned_import(&db, &dirs.mod_overlay());
        let collision = dirs.mod_overlay().join("BepInEx/plugins/Beta/plugin.dll");
        std::fs::create_dir_all(collision.parent().unwrap()).unwrap();
        std::fs::write(&collision, b"preserve").unwrap();
        let prepared = crate::server_transition::test_prepared(&dirs);

        let result = migrate_modsync_to_convoy_under_transition_with_dirs(
            &owned_import_config(),
            &db,
            &dirs,
            prepared.transition_guard(),
            Some(&prepared),
            true,
            crate::headless::exclusions::lifecycle::acquire_all(&dirs).unwrap(),
        );
        assert!(result.is_err());
        assert!(
            dirs.mod_overlay()
                .join("BepInEx/plugins/quma-alpha/Alpha/plugin.dll")
                .exists(),
            "first destination moved before later collision was found"
        );
        assert_eq!(std::fs::read(&collision).unwrap(), b"preserve");
        assert!(db.list_groups().unwrap().is_empty());
    }

    #[test]
    fn nested_install_import_accepts_the_real_installation_guard() {
        let temp = tempfile::tempdir().unwrap();
        let dirs = crate::dirs::QumaDirs::from_root(temp.path().to_path_buf());
        std::fs::create_dir_all(&dirs.spt_server).unwrap();
        let db = Database::open_in_memory().unwrap();
        seed_owned_import(&db, &dirs.mod_overlay());
        let prepared = crate::server_transition::test_prepared(&dirs);
        let guard = prepared.retained_transition();

        let imported = migrate_modsync_to_convoy_under_transition_with_dirs(
            &owned_import_config(),
            &db,
            &dirs,
            &guard,
            Some(&prepared),
            true,
            crate::headless::exclusions::lifecycle::acquire_all(&dirs).unwrap(),
        )
        .unwrap();
        assert!(imported, "nested install skipped the legacy import");
        assert_eq!(db.list_groups().unwrap().len(), 2);
        assert!(db.list_publication_intent_ids().unwrap().is_empty());
        assert!(dirs
            .mod_overlay()
            .join("BepInEx/plugins/Alpha/plugin.dll")
            .exists());
    }

    #[test]
    fn nested_import_failure_keeps_membership_retryable() {
        let temp = tempfile::tempdir().unwrap();
        let dirs = crate::dirs::QumaDirs::from_root(temp.path().to_path_buf());
        std::fs::create_dir_all(&dirs.spt_server).unwrap();
        let db = Database::open_in_memory().unwrap();
        seed_owned_import(&db, &dirs.mod_overlay());
        db.conn()
            .execute_batch(
                "CREATE TRIGGER nested_import_failure BEFORE UPDATE OF group_id ON installed_mods
                 WHEN NEW.group_id IS NOT NULL
                 BEGIN SELECT RAISE(ABORT, 'nested-import injected failure'); END;",
            )
            .unwrap();
        let prepared = crate::server_transition::test_prepared(&dirs);
        let guard = prepared.retained_transition();

        let error = migrate_modsync_to_convoy_under_transition_with_dirs(
            &owned_import_config(),
            &db,
            &dirs,
            &guard,
            Some(&prepared),
            true,
            crate::headless::exclusions::lifecycle::acquire_all(&dirs).unwrap(),
        )
        .unwrap_err();
        assert!(format!("{error:#}").contains("nested-import injected failure"));
        assert!(db.list_groups().unwrap().is_empty());
        assert!(db
            .get_mod_by_forge_id(101)
            .unwrap()
            .unwrap()
            .group_id
            .is_none());
        db.conn()
            .execute_batch("DROP TRIGGER nested_import_failure;")
            .unwrap();
        assert!(migrate_modsync_to_convoy_under_transition_with_dirs(
            &owned_import_config(),
            &db,
            &dirs,
            &guard,
            Some(&prepared),
            false,
            crate::headless::exclusions::lifecycle::acquire_all(&dirs).unwrap(),
        )
        .unwrap());
        assert_eq!(db.list_groups().unwrap().len(), 2);
    }

    #[test]
    fn nested_import_refuses_competing_client_policy_guard_without_effects() {
        let temp = tempfile::tempdir().unwrap();
        let dirs = crate::dirs::QumaDirs::from_root(temp.path().to_path_buf());
        std::fs::create_dir_all(&dirs.spt_server).unwrap();
        let db = Database::open_in_memory().unwrap();
        seed_owned_import(&db, &dirs.mod_overlay());
        let prepared = crate::server_transition::test_prepared(&dirs);
        let transition = prepared.retained_transition();
        let _policy = crate::headless::exclusions::PolicyOperationGuard::acquire(&dirs, 1).unwrap();

        let error = crate::headless::exclusions::lifecycle::acquire_all(&dirs).unwrap_err();
        assert!(format!("{error:#}").contains("policy"));
        assert!(db.list_groups().unwrap().is_empty());
        assert!(dirs
            .mod_overlay()
            .join("BepInEx/plugins/quma-alpha/Alpha/plugin.dll")
            .exists());
    }

    #[test]
    fn test_migrate_modsync_to_convoy() {
        use tempfile::TempDir;

        let tmp = TempDir::new().unwrap();
        let spt_dir = tmp.path();

        // Set up directory structure
        let plugins = spt_dir.join("BepInEx/plugins");
        std::fs::create_dir_all(&plugins).unwrap();

        // Create quma-test-group/ModOne/plugin.dll
        let quma_dir = plugins.join("quma-test-group");
        let mod_dir = quma_dir.join("ModOne");
        std::fs::create_dir_all(&mod_dir).unwrap();
        std::fs::write(mod_dir.join("plugin.dll"), b"fake dll").unwrap();

        // Create quma-disabled/ModTwo/plugin.dll
        let quma_disabled = plugins.join("quma-disabled");
        let mod_two_dir = quma_disabled.join("ModTwo");
        std::fs::create_dir_all(&mod_two_dir).unwrap();
        std::fs::write(mod_two_dir.join("plugin.dll"), b"fake dll 2").unwrap();

        // Set up database
        let db_path = spt_dir.join("test.db");
        let db = Database::open(&db_path).unwrap();

        // Insert test mods
        db.insert_mod(
            Some(101),
            None,
            "ModOne",
            Some("mod-one"),
            "1.0.0",
            "forge",
            None,
            None,
        )
        .unwrap();
        let mod_one_id = db.get_mod_by_forge_id(101).unwrap().unwrap().id;

        db.insert_mod(
            Some(102),
            None,
            "ModTwo",
            Some("mod-two"),
            "1.0.0",
            "forge",
            None,
            None,
        )
        .unwrap();
        let mod_two_id = db.get_mod_by_forge_id(102).unwrap().unwrap().id;

        // Track files with quma-* paths
        db.insert_file(
            mod_one_id,
            "BepInEx/plugins/quma-test-group/ModOne/plugin.dll",
            Some("abc123"),
            None,
        )
        .unwrap();
        db.insert_file(
            mod_two_id,
            "BepInEx/plugins/quma-disabled/ModTwo/plugin.dll",
            Some("def456"),
            None,
        )
        .unwrap();

        // Set up config with modsync groups
        let mut config = Config::default();
        let mut groups = BTreeMap::new();
        groups.insert(
            "test-group".to_string(),
            crate::config::ModSyncGroup {
                display_name: "Test Group".to_string(),
                members: vec![101],
                enabled: Some(true),
                enforced: None,
                silent: None,
                restart_required: None,
                exclude_headless: false,
            },
        );
        groups.insert(
            "disabled".to_string(),
            crate::config::ModSyncGroup {
                display_name: "Disabled Group".to_string(),
                members: vec![102],
                enabled: Some(false),
                enforced: None,
                silent: None,
                restart_required: None,
                exclude_headless: false,
            },
        );
        config.modsync = Some(crate::config::ModSyncConfig {
            enabled: true,
            enforced: false,
            silent: false,
            restart_required: false,
            extra_sync_paths: vec![],
            exclusions: vec![],
            overrides: BTreeMap::new(),
            groups,
        });

        // Run migration
        let result = migrate_modsync_to_convoy(&config, &db, spt_dir).unwrap();
        assert!(result, "migration should return true");

        // Check groups table
        let groups = db.list_groups().unwrap();
        assert_eq!(groups.len(), 1, "only enabled group should be migrated");
        assert_eq!(groups[0].name, "Test Group");
        assert_eq!(groups[0].slug, "test-group");
        assert_eq!(groups[0].tier, "required");

        // Check mod group assignments
        let mod_one = db.get_mod_by_forge_id(101).unwrap().unwrap();
        assert_eq!(mod_one.group_id, Some(groups[0].id));

        let mod_two = db.get_mod_by_forge_id(102).unwrap().unwrap();
        assert_eq!(
            mod_two.group_id, None,
            "disabled group's mod should be ungrouped"
        );

        // Check filesystem un-layout
        assert!(
            !quma_dir.exists() || quma_dir.read_dir().unwrap().next().is_none(),
            "quma-test-group should be removed or empty"
        );
        assert!(
            plugins.join("ModOne/plugin.dll").exists(),
            "ModOne should be moved to BepInEx/plugins"
        );

        // Check DB paths updated
        let files = db.get_all_tracked_files().unwrap();
        let mod_one_file = files.iter().find(|f| f.mod_id == Some(mod_one_id)).unwrap();
        assert_eq!(mod_one_file.file_path, "BepInEx/plugins/ModOne/plugin.dll");

        // Second run should be idempotent
        let result2 = migrate_modsync_to_convoy(&config, &db, spt_dir).unwrap();
        assert!(!result2, "second migration should return false");
    }
}
