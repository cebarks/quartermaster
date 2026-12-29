mod common;
#[path = "common/queue_inspection.rs"]
mod queue_inspection;

#[test]
fn workbench_cascade_from_reviewed_install() {
    queue_inspection::inspected("workbench_cascade_from_reviewed_install", || {
        actix_web::rt::System::new().block_on(async {
            use actix_web::http::StatusCode;
            use spt_quartermaster::{
                db::{
                    queue_review::ReviewPolicy,
                    users::{InsertPendingOp, QueueAction},
                },
                queue::review::{review, ReviewScope},
            };
            let mut app = common::TestAppBuilder::new()
                .with_user("admin", "password", "admin")
                .with_managed_container("stopped")
                .build()
                .await;
            for (id, name, metadata) in [
                (10, "D", r#"{"version":"1","dependencies":[]}"#),
                (
                    20,
                    "P",
                    r#"{"version":"1","dependencies":[{"forge_mod_id":10,"version_id":1}]}"#,
                ),
            ] {
                let archive = private_archive(&app.dirs().root, name);
                app.db
                    .lock()
                    .insert_pending_op(&InsertPendingOp {
                        action: QueueAction::Install,
                        forge_mod_id: Some(id),
                        forge_version_id: Some(1),
                        mod_name: name,
                        metadata: Some(metadata),
                        queued_by: None,
                        item_type: "mod",
                        forge_addon_id: None,
                        archive_path: archive.to_str(),
                        source: "forge",
                        source_url: None,
                        origin: "web",
                        review_policy: ReviewPolicy::ReviewRequired,
                    })
                    .unwrap();
            }
            app.login_as("admin", "password").await;
            let csrf = app.csrf_token_from("/quma/api/queue/content").await;
            let digest = review(&app.db.lock(), ReviewScope::Protected)
                .unwrap()
                .digest;
            let response = app
                .post_form(
                    "/quma/queue/apply",
                    &format!("csrf_token={csrf}&scope=protected&digest={digest}"),
                )
                .await;
            assert_eq!(response.status(), StatusCode::SEE_OTHER);
            let d = {
                let db = app.db.lock();
                assert!(db.list_pending_ops().unwrap().is_empty());
                assert_eq!(
                    db.get_all_dependencies().unwrap().len(),
                    1,
                    "edge must be published by reviewed Apply"
                );
                db.get_mod_by_forge_id(10).unwrap().unwrap().id
            };
            let response = app.get(&format!("/quma/mods/{d}/remove")).await;
            assert_eq!(
                response.status(),
                StatusCode::OK,
                "installed edge must feed actual removal preview"
            );
            let html =
                String::from_utf8(actix_web::test::read_body(response).await.to_vec()).unwrap();
            assert!(html.contains("data-removal-name=\"P\""));
            assert!(html.contains("data-removal-name=\"D\""));
            let digest = html
                .split("name=\"digest\" value=\"")
                .nth(1)
                .unwrap()
                .split('"')
                .next()
                .unwrap();
            let response = app
                .post_form(
                    &format!("/quma/mods/{d}/remove"),
                    &format!("csrf_token={csrf}&digest={digest}"),
                )
                .await;
            assert_eq!(response.status(), StatusCode::SEE_OTHER);
            let digest = review(&app.db.lock(), ReviewScope::Protected)
                .unwrap()
                .digest;
            let csrf = app.csrf_token_from("/quma/api/queue/content").await;
            {
                let db = app.db.lock();
                let extra = db
                    .insert_mod(
                        Some(30),
                        Some(1),
                        "New dependent",
                        None,
                        "1",
                        "forge",
                        None,
                        None,
                    )
                    .unwrap();
                db.insert_dependency(extra, Some(d), Some(10), Some("D"), None)
                    .unwrap();
            }
            assert_eq!(
                app.post_form(
                    "/quma/queue/apply",
                    &format!("csrf_token={csrf}&scope=protected&digest={digest}")
                )
                .await
                .status(),
                StatusCode::CONFLICT
            );
            let db = app.db.lock();
            assert_eq!(db.list_mods().unwrap().len(), 3);
            assert!(app
                .dirs()
                .spt_server
                .join("SPT/user/mods/P/package.json")
                .exists());
            assert!(app
                .dirs()
                .spt_server
                .join("SPT/user/mods/D/package.json")
                .exists());
        });
    });
}

#[test]
fn workbench_removal_cycles_pins_and_overlapping_ownership() {
    use spt_quartermaster::{
        db::users::QueueAction,
        queue::stage::{removal_preview, stage_lifecycle, RemovalRoot},
    };
    let db = Database::open_in_memory().unwrap();
    let a = db
        .insert_mod(Some(1), Some(10), "A", None, "1", "forge", None, None)
        .unwrap();
    let b = db
        .insert_mod(Some(2), Some(20), "B", None, "2", "forge", None, None)
        .unwrap();
    db.insert_dependency(b, Some(a), Some(1), Some("A"), None)
        .unwrap();
    let addon = db
        .insert_addon(100, b, 1000, "Both owned and dependent", None, "1", None)
        .unwrap();
    db.conn().execute("INSERT INTO addon_dependencies(addon_id,depends_on_mod_id,depends_on_forge_id,version_id,version) VALUES (?1,?2,1,10,'1')",rusqlite::params![addon,a]).unwrap();
    let root = RemovalRoot::Mod(a);
    let preview = removal_preview(&db, root).unwrap();
    assert_eq!(
        preview
            .targets
            .iter()
            .map(|t| t.name.as_str())
            .collect::<Vec<_>>(),
        ["Both owned and dependent", "B", "A"]
    );
    let row = stage_lifecycle(
        &db,
        root,
        QueueAction::Remove,
        Some(&preview.digest),
        "stager",
    )
    .unwrap();
    assert_eq!(
        row,
        stage_lifecycle(
            &db,
            root,
            QueueAction::Remove,
            Some(&preview.digest),
            "different stager"
        )
        .unwrap()
    );
    assert!(stage_lifecycle(
        &db,
        RemovalRoot::Mod(b),
        QueueAction::Disable,
        None,
        "stager"
    )
    .is_err());
    db.cancel_pending_tree(row).unwrap();
    db.conn()
        .execute(
            "UPDATE installed_mods SET forge_version_id=11 WHERE id=?1",
            [a],
        )
        .unwrap();
    assert_ne!(preview.digest, removal_preview(&db, root).unwrap().digest);
    assert!(stage_lifecycle(
        &db,
        root,
        QueueAction::Remove,
        Some(&preview.digest),
        "stager"
    )
    .is_err());
    db.insert_dependency(a, Some(b), Some(2), Some("B"), None)
        .unwrap();
    assert!(removal_preview(&db, root)
        .unwrap_err()
        .to_string()
        .contains("cycle"));
    assert!(db.list_pending_ops().unwrap().is_empty());
}

#[test]
fn workbench_removal_consent_does_not_authorize_direct_or_automatic() {
    use spt_quartermaster::{
        config::Config,
        db::{
            queue_review::ReviewPolicy,
            users::{InsertPendingOp, QueueAction},
        },
        dirs::QumaDirs,
        queue::stage::{removal_preview, stage_lifecycle, RemovalRoot},
    };
    let root = tempfile::tempdir().unwrap();
    let dirs = QumaDirs::from_legacy(root.path().into());
    let db = Database::open(&dirs.db_path()).unwrap();
    let a = db
        .insert_mod(Some(1), Some(10), "A", None, "1", "forge", None, None)
        .unwrap();
    let b = db
        .insert_mod(Some(2), Some(20), "B", None, "2", "forge", None, None)
        .unwrap();
    db.insert_dependency(b, Some(a), Some(1), Some("A"), None)
        .unwrap();
    let preview = removal_preview(&db, RemovalRoot::Mod(a)).unwrap();
    stage_lifecycle(
        &db,
        RemovalRoot::Mod(a),
        QueueAction::Remove,
        Some(&preview.digest),
        "stager",
    )
    .unwrap();
    let config = Config {
        server_port: Some(1),
        ..Config::default()
    };
    let guard = spt_quartermaster::server_transition::TransitionGuard::try_acquire(&dirs).unwrap();
    let prepared = tokio::runtime::Runtime::new()
        .unwrap()
        .block_on(spt_quartermaster::server_transition::prepare_update(
            guard, &config, &dirs, None, None,
        ))
        .unwrap();
    assert!(spt_quartermaster::ops::remove_mod_by_id(&prepared, &db, &dirs, &config, a).is_err());
    assert!(spt_quartermaster::ops::remove_mod_by_id(&prepared, &db, &dirs, &config, b).is_err());
    assert!(db
        .insert_pending_op(&InsertPendingOp {
            action: QueueAction::Remove,
            forge_mod_id: Some(2),
            forge_version_id: None,
            mod_name: "B",
            metadata: None,
            queued_by: None,
            item_type: "mod",
            forge_addon_id: None,
            archive_path: None,
            source: "forge",
            source_url: None,
            origin: "cli",
            review_policy: ReviewPolicy::CliAutomatic
        })
        .is_err());
    assert_eq!(db.list_pending_ops().unwrap().len(), 1);
    assert_eq!(db.list_mods().unwrap().len(), 2);
}

#[test]
fn workbench_toggle_concurrent_conflicting_desires() {
    use spt_quartermaster::{
        db::users::QueueAction,
        queue::stage::{stage_lifecycle, RemovalRoot},
    };
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("db");
    let db = Database::open(&path).unwrap();
    let id = db
        .insert_mod(Some(1), Some(1), "A", None, "1", "forge", None, None)
        .unwrap();
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
    let workers: Vec<_> = [QueueAction::Disable, QueueAction::Enable]
        .into_iter()
        .map(|action| {
            let db = Database::open(&path).unwrap();
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                barrier.wait();
                stage_lifecycle(&db, RemovalRoot::Mod(id), action, None, "stager").is_ok()
            })
        })
        .collect();
    assert_eq!(
        workers
            .into_iter()
            .map(|worker| usize::from(worker.join().unwrap()))
            .sum::<usize>(),
        1
    );
    assert_eq!(db.list_pending_ops().unwrap().len(), 1);
    assert!(!db.get_mod(id).unwrap().unwrap().disabled);
}

#[path = "common/legacy_queue.rs"]
mod legacy_queue;
use spt_quartermaster::db::Database;
use std::io::Write;

fn private_archive(root: &std::path::Path, name: &str) -> std::path::PathBuf {
    let path = root.join(format!("{name}.zip"));
    let mut zip = zip::ZipWriter::new(std::fs::File::create(&path).unwrap());
    zip.start_file(
        format!("SPT/user/mods/{name}/package.json"),
        zip::write::SimpleFileOptions::default(),
    )
    .unwrap();
    zip.write_all(format!("private payload for {name}").as_bytes())
        .unwrap();
    zip.finish().unwrap();
    path
}

fn pre_review_database(path: &std::path::Path) -> rusqlite::Connection {
    let conn = rusqlite::Connection::open(path).unwrap();
    let migrations = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("migrations");
    let mut scripts: Vec<_> = std::fs::read_dir(migrations)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "sql"))
        .filter(|path| {
            path.file_name().unwrap().to_str().unwrap()[..3]
                .parse::<u32>()
                .unwrap()
                <= 25
        })
        .collect();
    scripts.sort();
    assert_eq!(scripts.len(), 25);
    for script in scripts {
        conn.execute_batch(&std::fs::read_to_string(script).unwrap())
            .unwrap();
    }
    conn.pragma_update(None, "user_version", 25).unwrap();
    conn
}

#[tokio::test]
async fn reviewed_queue_legacy_survives_auto_drain() {
    use spt_quartermaster::{
        cli::{apply, common::CliContext},
        config::Config,
        dirs::QumaDirs,
        forge::client::ForgeClient,
        spt::detect::SptInfo,
    };
    let root = tempfile::tempdir().unwrap();
    let dirs = QumaDirs::from_legacy(root.path().into());
    std::fs::create_dir_all(root.path().join("SPT")).unwrap();
    std::fs::write(root.path().join("SPT/SPT.Server.exe"), b"").unwrap();
    let legacy_archive = private_archive(root.path(), "Legacy");
    let cli_archive = private_archive(root.path(), "Automatic");
    let old = pre_review_database(&dirs.db_path());
    old.execute("INSERT INTO pending_operations (action, forge_mod_id, forge_version_id, mod_name, metadata, archive_path)
        VALUES ('install', 100, 1, 'Legacy', '{\"version\":\"1\"}', ?1)", [legacy_archive.to_str().unwrap()]).unwrap();
    let legacy_id = old.last_insert_rowid();
    drop(old);
    let db = Database::open(&dirs.db_path()).unwrap();
    // New CLI work goes through real admission, which captures immutable bytes.
    // Only the protected row above deliberately predates the policy migration.
    let cli_id = db
        .insert_pending_op(&spt_quartermaster::db::users::InsertPendingOp {
            action: spt_quartermaster::db::users::QueueAction::Install,
            forge_mod_id: Some(200),
            forge_version_id: Some(1),
            mod_name: "Automatic",
            metadata: Some(r#"{"version":"1","dependencies":[]}"#),
            archive_path: cli_archive.to_str(),
            origin: "cli",
            review_policy: spt_quartermaster::db::queue_review::ReviewPolicy::CliAutomatic,
            queued_by: None,
            item_type: "mod",
            forge_addon_id: None,
            source: "forge",
            source_url: None,
        })
        .unwrap();
    let ctx = CliContext {
        spt_info: SptInfo {
            root: dirs.spt_server.clone(),
            spt_version: "4.0.13".into(),
            tarkov_version: "fixture".into(),
        },
        dirs,
        db,
        config: Config {
            server_port: Some(1),
            ..Default::default()
        },
        forge: ForgeClient::with_base_url("http://127.0.0.1:1".into()).unwrap(),
        container_mgr: None,
    };
    let applied = apply::drain_automatic(&ctx).await.unwrap();
    let remaining = ctx.db.list_pending_ops().unwrap();
    let automatic_ids: Vec<i64> = [legacy_id, cli_id]
        .into_iter()
        .filter(|id| !remaining.iter().any(|op| op.id == *id))
        .collect();
    assert_eq!(automatic_ids, vec![cli_id]);
    assert!(legacy_archive.exists());
    assert_eq!(applied, 1);
    assert!(ctx.db.get_mod_by_forge_id(100).unwrap().is_none());
    assert!(
        ctx.db.get_mod_by_forge_id(200).unwrap().is_some(),
        "positive control must install automatic work"
    );
}

fn staged_review_item(
    db: &Database,
    root: &std::path::Path,
    forge_id: i64,
    automatic: bool,
) -> i64 {
    use spt_quartermaster::db::{
        queue_review::ReviewPolicy,
        users::{InsertPendingOp, QueueAction},
    };
    let archive = private_archive(root, &format!("review-{forge_id}"));
    db.insert_pending_op(&InsertPendingOp {
        action: QueueAction::Install,
        forge_mod_id: Some(forge_id),
        forge_version_id: Some(2),
        mod_name: "Review fixture",
        metadata: Some(r#"{"version":"2","dependencies":[]}"#),
        queued_by: None,
        item_type: "mod",
        forge_addon_id: None,
        archive_path: archive.to_str(),
        source: "forge",
        source_url: Some("https://example.invalid/archive.zip"),
        origin: if automatic { "cli" } else { "web" },
        review_policy: if automatic {
            ReviewPolicy::CliAutomatic
        } else {
            ReviewPolicy::ReviewRequired
        },
    })
    .unwrap()
}

#[test]
fn reviewed_queue_digest_binds_target_installed_state_and_scope() {
    use spt_quartermaster::queue::review::{review, ReviewScope};
    let root = tempfile::tempdir().unwrap();
    let db = Database::open_in_memory().unwrap();
    let id = staged_review_item(&db, root.path(), 99, false);
    let batch = review(&db, ReviewScope::Protected).unwrap();
    assert_eq!(
        batch.digest,
        review(&db, ReviewScope::Protected).unwrap().digest
    );
    assert_eq!(batch.items.len(), 1);
    assert!(batch.items[0].blocked_reason.is_none());
    assert_ne!(
        batch.digest,
        review(&db, ReviewScope::Automatic).unwrap().digest
    );
    db.update_pending_op_metadata(id, r#"{"dependencies":[],"version":"2"}"#)
        .unwrap();
    assert_eq!(
        batch.digest,
        review(&db, ReviewScope::Protected).unwrap().digest,
        "JSON key order is not meaning"
    );
    db.conn()
        .execute(
            "UPDATE pending_operations SET forge_version_id = 3 WHERE id = ?1",
            [id],
        )
        .unwrap();
    let target_changed = review(&db, ReviewScope::Protected).unwrap();
    assert_ne!(batch.digest, target_changed.digest);
    let installed = db
        .insert_mod(
            Some(99),
            Some(1),
            "Review fixture",
            None,
            "1",
            "forge",
            None,
            None,
        )
        .unwrap();
    let installed_changed = review(&db, ReviewScope::Protected).unwrap();
    assert_ne!(target_changed.digest, installed_changed.digest);
    db.conn()
        .execute(
            "UPDATE installed_mods SET disabled = 1 WHERE id = ?1",
            [installed],
        )
        .unwrap();
    assert_ne!(
        installed_changed.digest,
        review(&db, ReviewScope::Protected).unwrap().digest
    );
}

#[test]
fn reviewed_queue_artifact_capture_is_write_once_and_review_does_not_read_bytes() {
    use spt_quartermaster::queue::review::{review, ReviewScope};
    let root = tempfile::tempdir().unwrap();
    let db = Database::open_in_memory().unwrap();
    let id = staged_review_item(&db, root.path(), 99, false);
    let original = review(&db, ReviewScope::Protected).unwrap();
    let op = db.list_pending_ops().unwrap().remove(0);
    let sha = op.artifact_sha256.unwrap();
    assert_eq!(sha.len(), 64);
    assert!(db
        .conn()
        .execute(
            "UPDATE pending_operations SET artifact_sha256 = 'changed' WHERE id = ?1",
            [id]
        )
        .is_err());
    assert!(db
        .conn()
        .execute(
            "UPDATE pending_operations SET archive_path = 'changed' WHERE id = ?1",
            [id]
        )
        .is_err());
    let path = op.archive_path.unwrap();
    let mut bytes = std::fs::read(&path).unwrap();
    bytes[0] ^= 1;
    std::fs::write(&path, bytes).unwrap();
    assert_eq!(
        original.digest,
        review(&db, ReviewScope::Protected).unwrap().digest,
        "GET uses captured identity, execution MUST recheck bytes"
    );
    std::fs::remove_file(path).unwrap();
    assert!(review(&db, ReviewScope::Protected).unwrap().items[0]
        .blocked_reason
        .is_some());
}

#[test]
fn reviewed_queue_blocked_legacy_does_not_hide_independent_work() {
    use spt_quartermaster::queue::review::{review, ReviewScope};
    let root = tempfile::tempdir().unwrap();
    let db = Database::open_in_memory().unwrap();
    let legacy = pending(&db, "install", 10, "review_required").unwrap();
    let good = staged_review_item(&db, root.path(), 20, false);
    let batch = review(&db, ReviewScope::Protected).unwrap();
    assert_eq!(batch.items.len(), 2);
    assert!(batch
        .items
        .iter()
        .find(|i| i.row_id == legacy)
        .unwrap()
        .blocked_reason
        .is_some());
    assert!(batch
        .items
        .iter()
        .find(|i| i.row_id == good)
        .unwrap()
        .blocked_reason
        .is_none());
    let auto = staged_review_item(&db, root.path(), 30, true);
    let control = staged_review_item(&db, root.path(), 40, true);
    legacy_queue::with_preexisting_links(&db, || {
        db.update_pending_op_metadata(legacy, r#"{"queued_for":[30]}"#)
            .unwrap();
    });
    let batch = review(&db, ReviewScope::Automatic).unwrap();
    assert!(batch
        .items
        .iter()
        .find(|i| i.row_id == auto)
        .unwrap()
        .blocked_reason
        .is_some());
    assert!(batch
        .items
        .iter()
        .find(|i| i.row_id == control)
        .unwrap()
        .blocked_reason
        .is_none());
}

#[test]
fn reviewed_queue_binds_dependency_pins_and_installed_prerequisites() {
    use spt_quartermaster::queue::review::{review, ReviewScope};
    let root = tempfile::tempdir().unwrap();
    let db = Database::open_in_memory().unwrap();
    let id = staged_review_item(&db, root.path(), 99, false);
    db.update_pending_op_metadata(
        id,
        r#"{"version":"2","dependencies":[{"forge_mod_id":10,"version_id":1}]}"#,
    )
    .unwrap();
    let missing = review(&db, ReviewScope::Protected).unwrap();
    assert!(missing.items[0].blocked_reason.is_some());
    assert_eq!(
        missing.items[0].prerequisites.as_ref().unwrap()[0].forge_mod_id,
        10
    );
    let installed = db
        .insert_mod(
            Some(10),
            Some(1),
            "Dependency",
            None,
            "1",
            "forge",
            None,
            None,
        )
        .unwrap();
    let ready = review(&db, ReviewScope::Protected).unwrap();
    assert!(ready.items[0].blocked_reason.is_none());
    assert_ne!(ready.digest, missing.digest);
    db.conn()
        .execute(
            "UPDATE installed_mods SET disabled = 1 WHERE id = ?1",
            [installed],
        )
        .unwrap();
    assert_ne!(
        ready.digest,
        review(&db, ReviewScope::Protected).unwrap().digest
    );
    db.update_pending_op_metadata(
        id,
        r#"{"version":"2","dependencies":[{"forge_mod_id":10,"version_id":2}]}"#,
    )
    .unwrap();
    let changed = review(&db, ReviewScope::Protected).unwrap();
    assert_ne!(ready.digest, changed.digest);
    assert!(changed.items[0].blocked_reason.is_some());
    db.conn()
        .execute(
            "UPDATE pending_operations SET mod_name = 'Different description' WHERE id = ?1",
            [id],
        )
        .unwrap();
    assert_ne!(
        changed.digest,
        review(&db, ReviewScope::Protected).unwrap().digest
    );
}

#[tokio::test]
async fn reviewed_queue_cli_automatic_removals_conflict_but_independent_removal_runs() {
    use spt_quartermaster::{
        cli::{apply, common::CliContext},
        config::Config,
        dirs::QumaDirs,
        forge::client::ForgeClient,
        spt::detect::SptInfo,
    };
    let root = tempfile::tempdir().unwrap();
    let dirs = QumaDirs::from_legacy(root.path().into());
    std::fs::create_dir_all(root.path().join("SPT")).unwrap();
    std::fs::write(root.path().join("SPT/SPT.Server.exe"), b"").unwrap();
    let db = Database::open(&dirs.db_path()).unwrap();
    let installed = db
        .insert_mod(Some(10), Some(1), "Retain", None, "1", "forge", None, None)
        .unwrap();
    let remove = pending(&db, "remove", 10, "cli_automatic").unwrap();
    let control = staged_review_item(&db, root.path(), 20, true);
    let protected = staged_review_item(&db, root.path(), 30, false);
    let dependent = db
        .insert_mod(
            Some(30),
            Some(1),
            "Protected dependent",
            None,
            "1",
            "forge",
            None,
            None,
        )
        .unwrap();
    db.insert_dependency(dependent, Some(installed), Some(10), None, None)
        .unwrap();
    let safe_mod = db
        .insert_mod(
            Some(40),
            Some(1),
            "Independent removal",
            None,
            "1",
            "forge",
            None,
            None,
        )
        .unwrap();
    let safe = pending(&db, "remove", 40, "cli_automatic").unwrap();
    let ctx = CliContext {
        spt_info: SptInfo {
            root: dirs.spt_server.clone(),
            spt_version: "4.0.13".into(),
            tarkov_version: "fixture".into(),
        },
        dirs,
        db,
        config: Config {
            server_port: Some(1),
            ..Default::default()
        },
        forge: ForgeClient::with_base_url("http://127.0.0.1:1".into()).unwrap(),
        container_mgr: None,
    };
    let error = apply::drain_automatic(&ctx).await.unwrap_err();
    assert!(error.to_string().contains("protected"));
    assert!(ctx.db.get_mod(safe_mod).unwrap().is_none());
    assert!(ctx.db.get_mod(installed).unwrap().is_some());
    assert!(ctx.db.get_mod_by_forge_id(20).unwrap().is_some());
    let remaining = ctx.db.list_pending_ops().unwrap();
    assert!(remaining.iter().any(|op| op.id == remove));
    assert!(remaining.iter().any(|op| op.id == protected));
    assert!(!remaining.iter().any(|op| op.id == safe));
    assert!(!remaining.iter().any(|op| op.id == control));
}

fn pending(db: &Database, action: &str, forge_id: i64, policy: &str) -> rusqlite::Result<i64> {
    db.conn().execute(
        "INSERT INTO pending_operations (action, forge_mod_id, mod_name, origin, review_policy)
         VALUES (?1, ?2, 'Queue fixture', ?3, ?4)",
        rusqlite::params![
            action,
            forge_id,
            if policy == "cli_automatic" {
                "cli"
            } else {
                "web"
            },
            policy
        ],
    )?;
    Ok(db.conn().last_insert_rowid())
}

#[test]
fn reviewed_queue_new_subject_identity_is_persisted() {
    let db = Database::open_in_memory().unwrap();
    let id = pending(&db, "install", 10, "review_required").unwrap();
    let subject: String = db
        .conn()
        .query_row(
            "SELECT subject_key FROM pending_operations WHERE id = ?1",
            [id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        subject, "mod:forge:10",
        "new rows must receive the same identity as migrated rows"
    );
}

#[test]
fn reviewed_queue_cross_policy_collision_both_admission_orders() {
    for (first, second) in [
        ("review_required", "cli_automatic"),
        ("cli_automatic", "review_required"),
    ] {
        let db = Database::open_in_memory().unwrap();
        let retained = pending(&db, "update", 10, first).unwrap();
        assert!(
            pending(&db, "remove", 10, second).is_err(),
            "the second cross-policy writer must be rejected, even across different actions"
        );
        assert_eq!(db.list_pending_ops().unwrap().len(), 1);
        assert_eq!(db.list_pending_ops().unwrap()[0].id, retained);
        assert!(
            pending(&db, "install", 11, second).is_ok(),
            "unrelated subject remains admissible"
        );
    }
}

#[test]
fn reviewed_queue_automatic_selection_excludes_protected_prerequisite_closure() {
    let db = Database::open_in_memory().unwrap();
    let protected = pending(&db, "install", 10, "review_required").unwrap();
    let middle = pending(&db, "install", 20, "cli_automatic").unwrap();
    let root = pending(&db, "install", 30, "cli_automatic").unwrap();
    let independent = pending(&db, "install", 40, "cli_automatic").unwrap();
    legacy_queue::with_preexisting_links(&db, || {
        db.update_pending_op_metadata(protected, r#"{"version":"1","queued_for":[20]}"#)
            .unwrap();
        db.update_pending_op_metadata(middle, r#"{"version":"1","queued_for":[30]}"#)
            .unwrap();
    });
    let automatic_ids: Vec<i64> = db
        .list_automatic_pending_ops()
        .unwrap()
        .iter()
        .map(|op| op.id)
        .collect();
    assert_eq!(
        automatic_ids,
        vec![independent],
        "a transitive protected prerequisite must exclude its automatic dependents"
    );
    assert_eq!(db.list_pending_ops().unwrap().len(), 4);
    assert_ne!(root, independent);
}

#[test]
fn workbench_mixed_fix1_opaque_requirement_shapes_stay_blocked() {
    let db = Database::open_in_memory().unwrap();
    for (id, metadata) in [
        (10, r#"{"version":"1","dependencies":"unknown"}"#),
        (20, r#"{"version":"1","dependencies":["unknown",7,null]}"#),
        (
            30,
            r#"{"version":"1","dependency_footprint":"unknown","dependencies":[{"forge_mod_id":999,"version_id":1}]}"#,
        ),
    ] {
        let row = pending(&db, "install", id, "cli_automatic").unwrap();
        db.update_pending_op_metadata(row, metadata).unwrap();
        assert_eq!(
            db.list_pending_ops()
                .unwrap()
                .into_iter()
                .find(|op| op.id == row)
                .unwrap()
                .metadata
                .as_deref(),
            Some(metadata)
        );
    }
    let independent = pending(&db, "install", 100, "cli_automatic").unwrap();
    assert_eq!(
        db.list_automatic_pending_ops()
            .unwrap()
            .iter()
            .map(|p| p.id)
            .collect::<Vec<_>>(),
        vec![independent]
    );
    assert!(
        pending(&db, "update", 999, "cli_automatic").is_err(),
        "known direct pins survive opaque footprint metadata"
    );
    assert_eq!(db.list_pending_ops().unwrap().len(), 4);
}

#[test]
fn reviewed_queue_automatic_selection_rejects_unknown_prerequisites() {
    let db = Database::open_in_memory().unwrap();
    let unknown = pending(&db, "install", 10, "cli_automatic").unwrap();
    let malformed = pending(&db, "install", 20, "cli_automatic").unwrap();
    let independent = pending(&db, "install", 30, "cli_automatic").unwrap();
    db.update_pending_op_metadata(
        unknown,
        r#"{"version":"1","dependencies":[{"forge_mod_id":999,"version_id":1}]}"#,
    )
    .unwrap();
    db.update_pending_op_metadata(malformed, r#"{"version":"1","dependencies":"unknown"}"#)
        .unwrap();
    let automatic_ids: Vec<i64> = db
        .list_automatic_pending_ops()
        .unwrap()
        .iter()
        .map(|op| op.id)
        .collect();
    assert_eq!(
        automatic_ids,
        vec![independent],
        "unknown prerequisites must not become an empty dependency graph"
    );
}

#[test]
fn reviewed_queue_policy_collision_is_atomic_across_connections() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("queue.db");
    let first = Database::open(&path).unwrap();
    let second = Database::open(&path).unwrap();
    let protected = pending(&first, "update", 10, "review_required").unwrap();
    assert!(pending(&second, "remove", 10, "cli_automatic").is_err());
    assert_eq!(second.list_pending_ops().unwrap()[0].id, protected);
    assert_eq!(first.list_pending_ops().unwrap().len(), 1);
    assert!(pending(&second, "remove", 11, "cli_automatic").is_ok());
}

#[test]
fn reviewed_queue_policy_cannot_be_reclassified() {
    let db = Database::open_in_memory().unwrap();
    let id = pending(&db, "install", 10, "review_required").unwrap();
    assert!(db.conn().execute(
        "UPDATE pending_operations SET review_policy = 'cli_automatic', origin = 'cli' WHERE id = ?1", [id],
    ).is_err(), "protected work must not become automatic through an in-place edit");
    let policy: String = db
        .conn()
        .query_row(
            "SELECT review_policy FROM pending_operations WHERE id = ?1",
            [id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(policy, "review_required");
}

#[test]
fn reviewed_queue_subject_identity_cannot_be_retargeted() {
    let db = Database::open_in_memory().unwrap();
    let id = pending(&db, "install", 10, "review_required").unwrap();
    assert!(
        db.conn()
            .execute(
                "UPDATE pending_operations SET forge_mod_id = 11 WHERE id = ?1",
                [id]
            )
            .is_err(),
        "a stable queue subject cannot be silently retargeted"
    );
    assert!(
        db.conn()
            .execute(
                "UPDATE pending_operations SET subject_key = 'forged' WHERE id = ?1",
                [id]
            )
            .is_err(),
        "subject identity cannot bypass collision checks"
    );
    assert_eq!(db.list_pending_ops().unwrap()[0].forge_mod_id, Some(10));
    assert!(
        db.conn()
            .execute(
                "UPDATE pending_operations SET forge_version_id = 2 WHERE id = ?1",
                [id]
            )
            .is_ok(),
        "target version changes remain possible before claim (and must invalidate review)"
    );
}

fn installed(db: &Database, forge_id: i64, name: &str) -> i64 {
    db.insert_mod(
        Some(forge_id),
        Some(1),
        name,
        None,
        "1.0",
        "forge",
        None,
        None,
    )
    .unwrap()
}

// A recovered Forge edge must replace its NULL/stale local endpoint instead of
// being discarded by INSERT OR IGNORE. These are DB primitives, not executor tests.
#[test]
fn reviewed_queue_repairs_unresolved_parent_edge() {
    let db = Database::open_in_memory().unwrap();
    let parent = installed(&db, 100, "Parent");
    let edge = db
        .insert_dependency(parent, None, Some(200), Some("Dependency"), Some("^1"))
        .unwrap();
    let child = installed(&db, 200, "Dependency");
    let repaired = db
        .insert_dependency(
            parent,
            Some(child),
            Some(200),
            Some("Dependency"),
            Some("^2"),
        )
        .unwrap();

    let reverse = db.get_reverse_dependencies(child).unwrap();
    assert_eq!(
        reverse.len(),
        1,
        "repaired edge must be visible to removal safety checks"
    );
    assert_eq!(reverse[0].mod_id, parent);
    assert_eq!(
        reverse[0].id, edge,
        "repair preserves the durable edge identity"
    );
    assert_eq!(
        repaired, edge,
        "upsert returns the repaired row, not last insert id"
    );
    assert_eq!(reverse[0].version_constraint.as_deref(), Some("^2"));
    assert_eq!(db.get_dependencies(parent).unwrap().len(), 1);
}

#[test]
fn reviewed_queue_repairs_stale_parent_edge_idempotently() {
    let db = Database::open_in_memory().unwrap();
    let parent = installed(&db, 100, "Parent");
    let stale = installed(&db, 201, "Unrelated local endpoint");
    let child = installed(&db, 200, "Dependency");
    let edge = db
        .insert_dependency(parent, Some(stale), Some(200), Some("Old name"), Some("^1"))
        .unwrap();
    for _ in 0..2 {
        assert_eq!(
            db.insert_dependency(
                parent,
                Some(child),
                Some(200),
                Some("Dependency"),
                Some("^2")
            )
            .unwrap(),
            edge,
        );
    }
    assert!(
        db.get_reverse_dependencies(stale).unwrap().is_empty(),
        "stale local endpoint must be replaced"
    );
    let reverse = db.get_reverse_dependencies(child).unwrap();
    assert_eq!(reverse.len(), 1);
    assert_eq!(reverse[0].mod_id, parent);
    assert_eq!(reverse[0].depends_on_name.as_deref(), Some("Dependency"));
}

#[test]
fn reviewed_queue_unresolved_refresh_preserves_known_local_endpoint() {
    let db = Database::open_in_memory().unwrap();
    let parent = installed(&db, 100, "Parent");
    let child = installed(&db, 200, "Dependency");
    db.insert_dependency(
        parent,
        Some(child),
        Some(200),
        Some("Dependency"),
        Some("^1"),
    )
    .unwrap();
    db.insert_dependency(parent, None, Some(200), None, Some("^2"))
        .unwrap();
    let reverse = db.get_reverse_dependencies(child).unwrap();
    assert_eq!(
        reverse.len(),
        1,
        "an unresolved refresh must not erase a resolved local ID"
    );
    assert_eq!(reverse[0].depends_on_name.as_deref(), Some("Dependency"));
    assert_eq!(reverse[0].version_constraint.as_deref(), Some("^2"));
}

#[test]
fn reviewed_queue_unrelated_parent_edge_is_unchanged() {
    let db = Database::open_in_memory().unwrap();
    let parent = installed(&db, 100, "Parent");
    let other = installed(&db, 101, "Other parent");
    let child = installed(&db, 200, "Dependency");
    let control = db
        .insert_dependency(other, Some(child), Some(200), Some("Control"), Some("^1"))
        .unwrap();
    db.insert_dependency(
        parent,
        Some(child),
        Some(200),
        Some("Dependency"),
        Some("^2"),
    )
    .unwrap();
    let edges = db.get_dependencies(other).unwrap();
    assert_eq!(edges.len(), 1);
    assert_eq!(edges[0].id, control);
    assert_eq!(edges[0].depends_on_name.as_deref(), Some("Control"));
    assert_eq!(edges[0].version_constraint.as_deref(), Some("^1"));
}
