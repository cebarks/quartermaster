use rusqlite::Connection;

/// Ordered list of migration SQL scripts. Each entry corresponds to a
/// `user_version` bump: index 0 → version 1, index 1 → version 2, etc.
/// To add a new migration, append a new `include_str!` entry here.
const MIGRATIONS: &[&str] = &[
    include_str!("../../migrations/001_initial.sql"),
    include_str!("../../migrations/002_pending_updates.sql"),
    include_str!("../../migrations/003_log_entries.sql"),
    include_str!("../../migrations/004_invite_codes_cascade.sql"),
    include_str!("../../migrations/005_addon_support.sql"),
    include_str!("../../migrations/006_constraints.sql"),
    include_str!("../../migrations/007_log_indexes.sql"),
    include_str!("../../migrations/008_headless_users.sql"),
    include_str!("../../migrations/009_headless_session_stats.sql"),
    include_str!("../../migrations/010_url_install_support.sql"),
    include_str!("../../migrations/011_items_give_permission.sql"),
    include_str!("../../migrations/012_notes.sql"),
    include_str!("../../migrations/013_request_lifecycle.sql"),
    include_str!("../../migrations/014_config_edit_permission.sql"),
    include_str!("../../migrations/015_convoy_groups.sql"),
    include_str!("../../migrations/016_convoy_permission.sql"),
    include_str!("../../migrations/017_convoy_sync_tracking.sql"),
    include_str!("../../migrations/018_dependency_tree.sql"),
    include_str!("../../migrations/019_queue_unique_constraints.sql"),
    include_str!("../../migrations/020_multi_use_invites.sql"),
    include_str!("../../migrations/021_mod_guid.sql"),
    include_str!("../../migrations/022_update_notifications.sql"),
    include_str!("../../migrations/023_rebaseline_legacy_hashes.sql"),
    include_str!("../../migrations/024_convoy_publication.sql"),
    include_str!("../../migrations/025_xxh3_128_baselines.sql"),
    include_str!("../../migrations/026_headless_publication.sql"),
    include_str!("../../migrations/027_reviewed_queue.sql"),
    include_str!("../../migrations/028_nonowning_queue_outcomes.sql"),
    include_str!("../../migrations/029_request_queue_links.sql"),
    include_str!("../../migrations/030_request_stage_feedback.sql"),
    include_str!("../../migrations/031_staged_source_identity.sql"),
    include_str!("../../migrations/032_addon_prerequisites.sql"),
    include_str!("../../migrations/033_queue_requirement_ownership.sql"),
    include_str!("../../migrations/034_staged_lifecycle.sql"),
];

pub fn run_migrations(conn: &Connection) -> rusqlite::Result<()> {
    let current_version: i32 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
    if current_version >= 26 {
        let has_released_publication: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'headless_publication')",
            [], |row| row.get(0),
        )?;
        if !has_released_publication {
            return Err(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CONSTRAINT),
                Some("Unsupported pre-release Workbench database history: released migration 026 is absent. Preserve the installation and use a matched backup; recreate disposable branch databases.".into()),
            ));
        }
    }

    for (i, sql) in MIGRATIONS.iter().enumerate() {
        let target_version = (i + 1) as i32;
        if current_version < target_version {
            if target_version == 26 {
                let has_legacy_pending_addon: bool = conn.query_row(
                    "SELECT EXISTS(SELECT 1 FROM pending_updates WHERE item_type = 'addon')",
                    [],
                    |row| row.get(0),
                )?;
                if has_legacy_pending_addon {
                    return Err(rusqlite::Error::SqliteFailure(
                        rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CONSTRAINT),
                        Some("Cannot upgrade with a pending addon update lacking target constraint evidence; drain it using the previous binary, then retry the upgrade.".into()),
                    ));
                }
            }
            let tx = conn.unchecked_transaction()?;
            if target_version == 23 {
                // Migration 023 clears old hashes. Preserve them before it runs;
                // already-upgraded databases can only retain its pending marker.
                tx.execute_batch(
                    "CREATE TABLE IF NOT EXISTS legacy_file_hashes (
                        file_id INTEGER PRIMARY KEY REFERENCES installed_files(id) ON DELETE CASCADE,
                        algorithm TEXT NOT NULL, hash TEXT
                    );
                    INSERT OR IGNORE INTO legacy_file_hashes (file_id, algorithm, hash)
                    SELECT id, 'sha256', file_hash FROM installed_files WHERE length(file_hash) = 64;",
                )?;
            }
            tx.execute_batch(sql)?;
            tx.pragma_update(None, "user_version", target_version)?;
            tx.commit()?;
        }
    }

    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::db::Database;

    pub(crate) fn database_at_version(version: usize) -> Database {
        let conn = Connection::open_in_memory().unwrap();
        conn.pragma_update(None, "foreign_keys", "ON").unwrap();
        for (index, sql) in MIGRATIONS[..version].iter().enumerate() {
            let tx = conn.unchecked_transaction().unwrap();
            tx.execute_batch(sql).unwrap();
            tx.pragma_update(None, "user_version", (index + 1) as i32)
                .unwrap();
            tx.commit().unwrap();
        }
        Database {
            conn,
            identity: None,
            in_memory: true,
        }
    }

    #[test]
    fn v26_refuses_legacy_pending_addon_update_without_constraint_evidence() -> rusqlite::Result<()>
    {
        let db = database_at_version(25);
        db.conn().execute(
            "INSERT INTO pending_updates (mod_db_id, version_id, version_str, new_file_paths, old_file_paths, item_type, forge_addon_id)
             VALUES (404, 2, '2', '[]', '[]', 'addon', 900)",
            [],
        )?;

        let error = run_migrations(db.conn()).unwrap_err();
        assert!(error.to_string().contains("pending addon update"));
        assert!(error.to_string().contains("previous binary"));
        let version: i32 = db
            .conn()
            .pragma_query_value(None, "user_version", |row| row.get(0))?;
        assert_eq!(version, 25, "refusal must happen before migration 026");
        assert_eq!(
            db.conn().query_row(
                "SELECT count(*) FROM sqlite_master WHERE type='table' AND name='headless_publication'",
                [],
                |row| row.get::<_, i64>(0),
            )?,
            0,
            "migration 026 must not have started"
        );
        Ok(())
    }

    #[test]
    fn headless_publication_is_one_migration_after_025_with_required_metadata_columns(
    ) -> rusqlite::Result<()> {
        let fresh = Database::open_in_memory()?;
        let fresh_version: i32 = fresh
            .conn()
            .pragma_query_value(None, "user_version", |row| row.get(0))?;
        assert_eq!(fresh_version as usize, MIGRATIONS.len());

        let pre_26 = database_at_version(25);
        pre_26.conn().execute(
            "INSERT INTO pending_updates (mod_db_id, version_id, version_str, new_file_paths, old_file_paths, item_type, forge_addon_id)
             VALUES (404, 2, '2', '[]', '[]', 'mod', NULL)",
            [],
        )?;
        assert!(pre_26.conn().query_row(
            "SELECT count(*) FROM sqlite_master WHERE type='table' AND name='headless_publication'",
            [],
            |row| row.get::<_, i64>(0),
        ).unwrap() == 0);
        run_migrations(pre_26.conn()).unwrap();
        let version: i32 = pre_26
            .conn()
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(version as usize, MIGRATIONS.len());
        for column in ["metadata_before", "metadata_after"] {
            let column_info: (i64, Option<String>) = pre_26.conn().query_row(
                "SELECT \"notnull\", dflt_value FROM pragma_table_info('headless_publication_intents') WHERE name = ?1",
                [column],
                |row| Ok((row.get(0)?, row.get(1)?)),
            ).unwrap();
            assert_eq!(
                column_info,
                (1, None),
                "migration 026 must create {column} as required evidence without a default"
            );
        }
        let pending_link: (i64, Option<String>) = pre_26.conn().query_row(
            "SELECT \"notnull\", dflt_value FROM pragma_table_info('pending_updates') WHERE name = 'publication_id'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        assert_eq!(
            pending_link,
            (0, None),
            "legacy markers remain explicitly unlinked"
        );
        for column in ["target_constraint_known", "target_mod_version_constraint"] {
            let column_info: (i64, Option<String>) = pre_26.conn().query_row(
                "SELECT \"notnull\", dflt_value FROM pragma_table_info('pending_updates') WHERE name = ?1",
                [column],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            assert_eq!(
                column_info,
                (0, None),
                "{column} must not bless legacy absence"
            );
        }
        let legacy: (Option<i64>, Option<String>) = pre_26.conn().query_row(
            "SELECT target_constraint_known, target_mod_version_constraint FROM pending_updates WHERE mod_db_id = 404",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        assert_eq!(
            legacy,
            (None, None),
            "legacy update constraint remains unknown"
        );
        let unique_link_index: i64 = pre_26.conn().query_row(
            "SELECT count(*) FROM sqlite_master WHERE type='index' AND name='pending_updates_publication_id'",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(unique_link_index, 1);
        assert_eq!(
            MIGRATIONS[25],
            include_str!("../../migrations/026_headless_publication.sql")
        );
        assert_eq!(MIGRATIONS.len(), 34);
        Ok(())
    }

    fn legacy_graph_retirement(cross_policy: bool, independent: bool) {
        use crate::db::{
            queue_review::ReviewPolicy,
            users::{InsertPendingOp, QueueAction},
        };
        let db = database_at_version(32);
        let pin = |id| serde_json::json!({"forge_mod_id":id,"version_id":id*10});
        let child=serde_json::json!({"version":"1.0","auto_dependency":!independent,"queued_for":[],"queued_for_addons":[7],"dependencies":[pin(30)]}).to_string();
        let owner=serde_json::json!({"version":"1.0","parent_forge_mod_id":9,"dependencies":[pin(20),pin(30)]}).to_string();
        let automatic_child=serde_json::json!({"version":"1.0","auto_dependency":true,"queued_for":[42],"dependencies":[pin(30)]}).to_string();
        let automatic_root =
            serde_json::json!({"version":"1.0","dependencies":[pin(40)]}).to_string();
        let temp = tempfile::tempdir().unwrap();
        let insert = |id, addon: bool, version, policy, meta: &str| {
            let archive = temp.path().join(format!("{id}.zip"));
            std::fs::write(&archive, b"legacy archive").unwrap();
            db.insert_pending_op(&InsertPendingOp {
                action: QueueAction::Install,
                forge_mod_id: (!addon).then_some(id),
                forge_addon_id: addon.then_some(id),
                forge_version_id: Some(version),
                mod_name: "Legacy",
                metadata: Some(meta),
                queued_by: None,
                item_type: if addon { "addon" } else { "mod" },
                archive_path: archive.to_str(),
                source: "forge",
                source_url: None,
                origin: "web",
                review_policy: policy,
            })
            .unwrap()
        };
        insert(
            20,
            false,
            if cross_policy { 200 } else { 201 },
            ReviewPolicy::ReviewRequired,
            &child,
        );
        let root = insert(7, true, 70, ReviewPolicy::ReviewRequired, &owner);
        if cross_policy {
            insert(40, false, 400, ReviewPolicy::CliAutomatic, &automatic_child);
            insert(42, false, 420, ReviewPolicy::CliAutomatic, &automatic_root);
        }
        let before = format!("{:?}", db.list_pending_ops().unwrap());
        run_migrations(db.conn()).unwrap();
        assert_eq!(
            format!("{:?}", db.list_pending_ops().unwrap()),
            before,
            "migration must not rewrite legacy decisions"
        );
        db.cancel_pending_tree(root)
            .expect("legacy conflicts must not prevent retiring an owner and its exclusive child");
        let remaining = db.list_pending_ops().unwrap();
        assert_eq!(
            remaining.len(),
            usize::from(independent) + if cross_policy { 2 } else { 0 }
        );
        assert!(remaining
            .iter()
            .all(|p| p.forge_mod_id == Some(20) || p.review_policy == ReviewPolicy::CliAutomatic));
        if independent {
            let child = remaining
                .iter()
                .find(|p| p.forge_mod_id == Some(20))
                .unwrap();
            let mut meta: serde_json::Value =
                serde_json::from_str(child.metadata.as_ref().unwrap()).unwrap();
            assert_eq!(meta["queued_for_addons"], serde_json::json!([]));
            assert_eq!(meta["dependencies"], serde_json::json!([pin(30)]));
            assert_eq!(
                std::fs::read(child.archive_path.as_ref().unwrap()).unwrap(),
                b"legacy archive"
            );
            if cross_policy {
                meta["queued_for_addons"] = serde_json::json!([8]);
                assert!(db.update_pending_op_metadata(child.id,&meta.to_string()).is_err(),"retirement exception must not admit new ownership into a conflicting legacy graph");
                assert_eq!(
                    format!("{:?}", db.list_pending_ops().unwrap()),
                    format!("{remaining:?}")
                );
            }
        }
    }
    #[test]
    fn workbench_mixed_fix1_legacy_policy_retirement() {
        for independent in [false, true] {
            legacy_graph_retirement(true, independent);
        }
    }
    #[test]
    fn workbench_mixed_fix1_legacy_pin_retirement() {
        for independent in [false, true] {
            legacy_graph_retirement(false, independent);
        }
    }

    #[test]
    fn fix1_request_feedback_migration_preserves_legacy_failure() {
        let db = database_at_version(29);
        let user = db
            .insert_user("legacy-feedback", None, None, "player", false)
            .unwrap();
        let request = db
            .create_mod_request(user, 42, "Legacy", None, None, "unknown", None)
            .unwrap();
        db.conn
            .execute(
                "UPDATE mod_requests SET stage_failed=1 WHERE id=?1",
                [request],
            )
            .unwrap();
        run_migrations(&db.conn).unwrap();
        run_migrations(&db.conn).unwrap();
        let row = db.get_mod_request(request).unwrap().unwrap();
        assert!(row.stage_failed && row.stage_failure_kind.is_none());
        assert_eq!(row.status, "pending");
        assert!(row.target_version_id.is_none());
        assert!(db.get_request_status_log(request).unwrap().is_empty());
        assert!(db
            .conn
            .execute(
                "UPDATE mod_requests SET stage_failure_kind='unbounded private error' WHERE id=?1",
                [request]
            )
            .is_err());
    }

    #[test]
    fn workbench_request_migration_only_links_proven_targets() {
        let db = database_at_version(28);
        let user = db
            .insert_user("legacy", None, None, "player", false)
            .unwrap();
        let mut requests = Vec::new();
        for forge in [42, 43, 44, 45] {
            let id = db
                .create_mod_request(user, forge, "Legacy", None, None, "unknown", None)
                .unwrap();
            db.conn
                .execute(
                    "UPDATE mod_requests SET status='approved' WHERE id=?1",
                    [id],
                )
                .unwrap();
            requests.push(id);
        }
        for (index, metadata) in [
            serde_json::json!({"request_id":requests[0],"version":"1.0"}).to_string(),
            serde_json::json!({"request_id":requests[1]}).to_string(),
            serde_json::json!({"request_id":requests[0],"version":"wrong subject"}).to_string(),
        ]
        .iter()
        .enumerate()
        {
            db.conn.execute("INSERT INTO pending_operations(action,forge_mod_id,forge_version_id,mod_name,metadata) VALUES ('install',?1,420,'Legacy',?2)", rusqlite::params![42+index as i64,metadata]).unwrap();
        }
        run_migrations(&db.conn).unwrap();
        let known = db.get_mod_request(requests[0]).unwrap().unwrap();
        assert_eq!(
            (
                known.status.as_str(),
                known.target_version_id,
                known.target_version.as_deref()
            ),
            ("queued", Some(420), Some("1.0"))
        );
        let count: i64 = db
            .conn
            .query_row("SELECT count(*) FROM request_queue_links", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 1);
        for id in &requests[1..] {
            let request = db.get_mod_request(*id).unwrap().unwrap();
            assert_eq!(request.status, "approved");
            assert!(request.target_version_id.is_none() && request.target_version.is_none());
        }
        assert_eq!(db.list_pending_ops().unwrap().len(), 3);
        run_migrations(&db.conn).unwrap();
        assert_eq!(db.get_request_status_log(requests[0]).unwrap().len(), 1);
    }

    #[test]
    fn reviewed_queue_migration_preserves_legacy_subjects_and_archives() {
        let db = database_at_version(25);
        let root = tempfile::tempdir().unwrap();
        let fixtures = [
            (Some(7), None, "mod", "forge", None),
            (
                None,
                None,
                "mod",
                "url",
                Some("https://example.invalid/a.zip"),
            ),
            (None, None, "mod", "file", None),
            (None, None, "mod", "forge", None),
            (None, None, "mod", "forge", None),
            (None, Some(7), "addon", "forge", None),
        ];
        let mut ids = Vec::new();
        for (i, (forge_id, addon_id, kind, source, url)) in fixtures.iter().enumerate() {
            let archive = root.path().join(format!("{i}.zip"));
            std::fs::write(&archive, format!("private archive {i}")).unwrap();
            db.conn.execute(
                "INSERT INTO pending_operations (action, forge_mod_id, forge_version_id,
                 mod_name, metadata, queued_by, item_type, forge_addon_id, archive_path, source, source_url)
                 VALUES ('install', ?1, 42, ?2, ?3, 'operator', ?4, ?5, ?6, ?7, ?8)",
                rusqlite::params![forge_id, format!("Legacy {i}"),
                    r#"{"version":"1.2","queued_for":[7],"request_id":91}"#,
                    kind, addon_id, archive.to_str().unwrap(), source, url],
            ).unwrap();
            ids.push(db.conn.last_insert_rowid());
        }
        run_migrations(&db.conn).unwrap();
        let columns: Vec<String> = db
            .conn
            .prepare("PRAGMA table_info(pending_operations)")
            .unwrap()
            .query_map([], |row| row.get(1))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        for required in ["review_policy", "origin", "subject_key"] {
            assert!(
                columns.iter().any(|column| column == required),
                "migrated queue must persist {required}"
            );
        }
        let mut subjects = std::collections::HashSet::new();
        for (i, op) in db.list_pending_ops().unwrap().iter().enumerate() {
            assert_eq!(op.id, ids[i]);
            assert_eq!(
                op.metadata.as_deref(),
                Some(r#"{"version":"1.2","queued_for":[7],"request_id":91}"#)
            );
            assert_eq!(op.source, fixtures[i].3);
            assert_eq!(op.source_url.as_deref(), fixtures[i].4);
            assert_eq!(
                std::fs::read(op.archive_path.as_ref().unwrap()).unwrap(),
                format!("private archive {i}").as_bytes()
            );
            let (policy, origin, subject): (String, String, String) = db.conn.query_row(
                "SELECT review_policy, origin, subject_key FROM pending_operations WHERE id = ?1",
                [op.id], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            ).unwrap();
            assert_eq!(policy, "review_required");
            assert_eq!(origin, "legacy");
            assert!(
                subjects.insert(subject),
                "NULL Forge identities must not collapse legacy subjects"
            );
        }
        assert_eq!(subjects.len(), fixtures.len());
        assert!(db.conn.execute(
            "INSERT INTO pending_operations (action, forge_mod_id, mod_name) VALUES ('install', 7, 'duplicate')", [],
        ).is_err(), "migration 019 uniqueness must remain enforced");
    }

    #[test]
    fn convoy_revision_tracks_committed_inventory_only() -> rusqlite::Result<()> {
        let db = Database::open_in_memory()?;
        let revision = || {
            db.conn().query_row(
                "SELECT revision FROM convoy_publication WHERE id = 1",
                [],
                |r| r.get::<_, i64>(0),
            )
        };
        let initial = revision()?;
        seed_legacy_hashes(&db);
        assert!(revision()? > initial);
        let seeded = revision()?;
        db.insert_sync_report("aid", "updated", None, None, None, None)?;
        db.mark_update_notified(1, "2.0")?;
        db.conn().execute_batch("UPDATE installed_mods SET name = name; UPDATE installed_files SET file_hash = file_hash;")?;
        assert_eq!(revision()?, seeded);
        {
            let tx = db.begin_transaction()?;
            tx.execute("UPDATE installed_addons SET disabled = 1", [])?;
            assert!(revision()? > seeded);
        }
        assert_eq!(revision()?, seeded);
        db.conn().execute(
            "UPDATE installed_files SET file_hash = '0123456789abcdef' WHERE id = 3",
            [],
        )?;
        assert!(revision()? > seeded);
        Ok(())
    }

    fn seed_legacy_hashes(db: &Database) {
        db.conn()
            .execute_batch(
                "INSERT INTO installed_mods (id, forge_mod_id, forge_version_id, name, version)
                 VALUES (1, 7001, 1, 'Hash upgrade', '1.0');
                 INSERT INTO installed_addons (id, forge_addon_id, parent_mod_id, forge_version_id, name, version)
                 VALUES (1, 8001, 1, 1, 'Addon', '1.0');",
            )
            .unwrap();
        db.conn()
            .execute(
                "INSERT INTO installed_files (id, mod_id, addon_id, file_path, file_hash) VALUES
                 (1, 1, NULL, 'server-old', ?1),
                 (2, NULL, 1, 'addon-old', ?2),
                 (3, 1, NULL, 'mod-current', '9555e8555c62dcfd'),
                 (4, NULL, 1, 'addon-current', 'b3f41db614dd77fa'),
                 (5, 1, NULL, 'mod-unknown', NULL),
                 (6, NULL, 1, 'addon-unknown', NULL)",
                rusqlite::params!["a".repeat(64), "b".repeat(64)],
            )
            .unwrap();
    }

    fn pending_ids(db: &Database) -> Vec<i64> {
        db.conn()
            .prepare("SELECT file_id FROM pending_file_rehashes ORDER BY file_id")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    #[test]
    fn v24_xxh128_upgrade_preserves_each_owner_and_legacy_provenance() {
        let db = database_at_version(24);
        seed_legacy_hashes(&db);
        db.conn()
            .execute_batch(
                "UPDATE installed_mods SET disabled = 1 WHERE id = 1;
             UPDATE installed_files SET file_path = 'missing.dll' WHERE id = 3;",
            )
            .unwrap();
        let before: Vec<(i64, Option<String>)> = db
            .conn()
            .prepare("SELECT id, file_hash FROM installed_files ORDER BY id")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        let revision = db.convoy_revision().unwrap();
        run_migrations(db.conn()).unwrap();
        assert!(
            db.conn()
                .execute(
                    "UPDATE installed_files SET file_path = 'server-old' WHERE id = 2",
                    []
                )
                .is_err(),
            "the existing unique-path constraint must survive migration"
        );
        assert_eq!(pending_ids(&db), vec![1, 2, 3, 4]);
        let evidence: Vec<(i64, String, Option<String>)> = db
            .conn()
            .prepare("SELECT file_id, algorithm, hash FROM legacy_file_hashes ORDER BY file_id")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(
            evidence,
            vec![
                (1, "sha256".into(), Some("a".repeat(64))),
                (2, "sha256".into(), Some("b".repeat(64))),
                (3, "xxh3_64".into(), Some("9555e8555c62dcfd".into())),
                (4, "xxh3_64".into(), Some("b3f41db614dd77fa".into())),
            ]
        );
        let after: Vec<(i64, Option<String>)> = db
            .conn()
            .prepare("SELECT id, file_hash FROM installed_files ORDER BY id")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(
            after, before,
            "migration must not read or trust filesystem bytes"
        );
        run_migrations(db.conn()).unwrap();
        assert_eq!(pending_ids(&db), vec![1, 2, 3, 4]);
        assert_eq!(db.convoy_revision().unwrap(), revision);
        db.conn()
            .execute("DELETE FROM installed_files WHERE id = 2", [])
            .unwrap();
        assert_eq!(pending_ids(&db), vec![1, 3, 4]);
        let retained: i64 = db
            .conn()
            .query_row("SELECT count(*) FROM legacy_file_hashes", [], |r| r.get(0))
            .unwrap();
        assert_eq!(retained, 3);
        assert!(db.convoy_revision().unwrap() > revision);
    }

    #[test]
    fn legacy_hash_upgrade_queues_only_legacy_files() {
        for version in [20, 21, 22] {
            let db = database_at_version(version);
            seed_legacy_hashes(&db);
            run_migrations(db.conn()).unwrap();
            assert_eq!(
                pending_ids(&db),
                vec![1, 2, 3, 4],
                "upgrading version {version}"
            );
            let hashes: Vec<Option<String>> = db
                .conn()
                .prepare("SELECT file_hash FROM installed_files ORDER BY id")
                .unwrap()
                .query_map([], |row| row.get(0))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
            assert_eq!(
                hashes,
                vec![
                    None,
                    None,
                    Some("9555e8555c62dcfd".into()),
                    Some("b3f41db614dd77fa".into()),
                    None,
                    None
                ]
            );
            db.mark_update_notified(1, "2.0").unwrap();
            db.conn()
                .execute_batch(
                    "UPDATE installed_files SET file_hash = '3cdd8eceaad870d00a730e86e7b01817' WHERE id = 2;
                     DELETE FROM pending_file_rehashes WHERE file_id = 2;",
                )
                .unwrap();
            run_migrations(db.conn()).unwrap();
            assert_eq!(pending_ids(&db), vec![1, 3, 4]);
            assert!(db.was_update_notified(1, "2.0").unwrap());
            db.conn()
                .execute("DELETE FROM installed_files WHERE id = 1", [])
                .unwrap();
            assert_eq!(pending_ids(&db), vec![3, 4]);
        }
    }

    #[test]
    fn legacy_hash_pending_work_survives_database_reopen() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("quartermaster.db");
        let old_db = database_at_version(21);
        seed_legacy_hashes(&old_db);
        old_db
            .conn()
            .execute("VACUUM INTO ?1", [path.to_str().unwrap()])
            .unwrap();
        {
            let db = Database::open(&path).unwrap();
            assert_eq!(pending_ids(&db), vec![1, 2, 3, 4]);
        }
        let db = Database::open(&path).unwrap();
        assert_eq!(pending_ids(&db), vec![1, 2, 3, 4]);
        db.delete_mod(1).unwrap();
        assert!(pending_ids(&db).is_empty());
    }

    #[test]
    fn prerelease_workbench_history_is_refused_before_migration() {
        let db = database_at_version(25);
        db.conn().execute_batch(MIGRATIONS[26]).unwrap();
        db.conn().pragma_update(None, "user_version", 26).unwrap();
        let error = run_migrations(db.conn()).unwrap_err();
        assert!(error
            .to_string()
            .contains("Unsupported pre-release Workbench database history"));
        assert_eq!(
            db.conn()
                .pragma_query_value(None, "user_version", |row| row.get::<_, i32>(0))
                .unwrap(),
            26
        );
        assert_eq!(
            db.conn()
                .query_row(
                    "SELECT count(*) FROM sqlite_master WHERE name = 'headless_publication'",
                    [],
                    |row| row.get::<_, i64>(0)
                )
                .unwrap(),
            0
        );
    }

    #[test]
    fn released_main_026_upgrade_retains_publication_and_installed_state() {
        let db = database_at_version(26);
        let id = db
            .insert_mod(
                Some(42),
                Some(420),
                "Released main",
                None,
                "2.0",
                "forge",
                None,
                None,
            )
            .unwrap();
        let publication = || {
            db.conn()
                .query_row(
                    "SELECT lineage, revision FROM headless_publication WHERE id = 1",
                    [],
                    |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
                )
                .unwrap()
        };
        let before = publication();
        run_migrations(db.conn()).unwrap();
        assert_eq!(
            publication(),
            before,
            "queue migration must not reinitialize publication lineage or revision"
        );
        assert_eq!(db.get_mod(id).unwrap().unwrap().forge_version_id, Some(420));
        assert_eq!(
            db.conn()
                .pragma_query_value(None, "user_version", |row| row.get::<_, i32>(0))
                .unwrap(),
            34
        );
        assert_eq!(
            db.conn()
                .query_row(
                    "SELECT count(*) FROM sqlite_master WHERE name = 'queue_claims'",
                    [],
                    |row| row.get::<_, i64>(0)
                )
                .unwrap(),
            1
        );
        run_migrations(db.conn()).unwrap();
        assert_eq!(publication(), before);
    }

    #[test]
    fn registered_migrations_cover_directory() {
        let directory = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("migrations");
        let mut scripts: Vec<_> = std::fs::read_dir(directory)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().is_some_and(|extension| extension == "sql"))
            .collect();
        scripts.sort();
        assert_eq!(
            scripts.len(),
            MIGRATIONS.len(),
            "every migration must be registered"
        );
        for (index, path) in scripts.iter().enumerate() {
            let name = path.file_name().unwrap().to_str().unwrap();
            assert_eq!(name[..3].parse::<usize>().unwrap(), index + 1, "{name}");
            assert_eq!(
                std::fs::read_to_string(path).unwrap(),
                MIGRATIONS[index],
                "{name}"
            );
        }
    }

    #[test]
    fn notification_upgrades_preserve_guid_and_state() {
        for version in [20, 21] {
            let db = database_at_version(version);
            db.conn()
                .execute(
                    "INSERT INTO installed_mods (id, forge_mod_id, forge_version_id, name, version)
                     VALUES (1, 7001, 1, 'Upgrade', '1.0')",
                    [],
                )
                .unwrap();
            if version == 21 {
                db.conn()
                    .execute(
                        "UPDATE installed_mods SET guid = 'preserved-guid' WHERE id = 1",
                        [],
                    )
                    .unwrap();
            }

            run_migrations(db.conn()).unwrap();
            let guid: Option<String> = db
                .conn()
                .query_row("SELECT guid FROM installed_mods WHERE id = 1", [], |row| {
                    row.get(0)
                })
                .unwrap();
            assert_eq!(
                guid.as_deref(),
                if version == 21 {
                    Some("preserved-guid")
                } else {
                    None
                },
                "GUID state after upgrading version {version}"
            );
            assert!(!db.was_update_notified(1, "2.0").unwrap());
            assert_eq!(db.mark_update_notified(1, "2.0").unwrap(), 1);

            run_migrations(db.conn()).unwrap();
            assert!(db.was_update_notified(1, "2.0").unwrap());
            let guid_columns: i64 = db
                .conn()
                .query_row(
                    "SELECT count(*) FROM pragma_table_info('installed_mods') WHERE name = 'guid'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(guid_columns, 1);
        }
    }
}
