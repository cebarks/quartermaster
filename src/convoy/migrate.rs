use std::path::Path;

use crate::config::Config;
use crate::db::Database;

/// One-time migration: moves NarcoNet modsync groups from config TOML into
/// the mod_groups DB table, assigns group_id on installed_mods, and
/// un-layouts quma-<slug> directories.
///
/// Safe to call multiple times — skips if mod_groups table already has rows.
#[allow(dead_code)]
pub fn migrate_modsync_to_convoy(
    config: &Config,
    db: &Database,
    spt_dir: &Path,
) -> anyhow::Result<bool> {
    let dirs = crate::dirs::QumaDirs::from_legacy(spt_dir.to_path_buf());
    let transition = crate::server_transition::TransitionGuard::try_acquire(&dirs)?;
    migrate_modsync_to_convoy_under_transition(config, db, spt_dir, &transition)
}

pub fn migrate_modsync_to_convoy_under_transition(
    config: &Config,
    db: &Database,
    spt_dir: &Path,
    transition: &crate::server_transition::TransitionGuard,
) -> anyhow::Result<bool> {
    transition.validate(&crate::dirs::QumaDirs::from_legacy(spt_dir.to_path_buf()))?;
    // Check if migration already ran (groups exist in DB)
    let existing = db.list_groups()?;
    if !existing.is_empty() {
        return Ok(false);
    }

    // Un-layout first: move files out of quma-<slug> directories
    // regardless of whether there are groups to migrate
    un_layout_group_directories(db, spt_dir)?;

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

/// Reverses the quma-<slug> directory layout. Moves files from
/// BepInEx/plugins/quma-<slug>/ModName/file.dll back to
/// BepInEx/plugins/ModName/file.dll and updates DB paths.
fn un_layout_group_directories(db: &Database, spt_dir: &Path) -> anyhow::Result<()> {
    let plugins_dir = spt_dir.join("BepInEx/plugins");
    if !plugins_dir.exists() {
        return Ok(());
    }

    // Collect quma-* dirs first
    let quma_dirs: Vec<_> = std::fs::read_dir(&plugins_dir)?
        .filter_map(|e| e.ok())
        .filter(|e| {
            let name = e.file_name().to_string_lossy().to_string();
            name.starts_with("quma-") && e.file_type().is_ok_and(|t| t.is_dir())
        })
        .collect();

    for entry in quma_dirs {
        let name = entry.file_name().to_string_lossy().to_string();
        let old_prefix = format!("BepInEx/plugins/{}/", name);
        let new_prefix = "BepInEx/plugins/";

        // Query tracked files once per quma-* dir (not per child)
        let files = db.get_all_tracked_files()?;
        let affected: Vec<_> = files
            .iter()
            .filter(|f| f.file_path.starts_with(&old_prefix))
            .collect();

        // Move all contents up one level
        for child in std::fs::read_dir(entry.path())? {
            let child = child?;
            let child_name = child.file_name();
            let dest = plugins_dir.join(&child_name);

            if dest.exists() {
                tracing::warn!(
                    "convoy migration: cannot move {:?} — destination already exists",
                    dest
                );
                continue;
            }

            std::fs::rename(child.path(), &dest)?;
        }

        // Update DB paths
        for file in &affected {
            let new_path = format!("{}{}", new_prefix, &file.file_path[old_prefix.len()..]);
            db.rename_file_path(file.id, &new_path)?;
        }

        // Remove empty quma-* dir
        // ponytail: inline is_dir_empty
        let is_empty = entry
            .path()
            .read_dir()
            .map_or(true, |mut d| d.next().is_none());
        if is_empty {
            std::fs::remove_dir(entry.path()).ok();
        }

        tracing::info!("un-layouted convoy group directory: {}", name);
    }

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
        let db = Database::open(&tmp.path().join("migration.db")).unwrap();
        seed_owned_import(&db, tmp.path());
        let original = db
            .insert_group("Operator", "operator", "optional", true)
            .unwrap();
        let alpha = db.get_mod_by_forge_id(101).unwrap().unwrap().id;
        db.set_mod_group(alpha, Some(original)).unwrap();
        assert!(!migrate_modsync_to_convoy(&owned_import_config(), &db, tmp.path()).unwrap());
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
                    tmp.path()
                        .join(format!("BepInEx/plugins/quma-{slug}/{name}/plugin.dll"))
                )
                .unwrap(),
                name.as_bytes()
            );
            assert!(!tmp.path().join(format!("BepInEx/plugins/{name}")).exists());
        }
        assert!(db
            .get_all_tracked_files()
            .unwrap()
            .iter()
            .all(|f| f.file_path.starts_with("BepInEx/plugins/quma-")));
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
