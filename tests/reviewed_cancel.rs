mod common;
use actix_web::http::StatusCode;
use common::TestAppBuilder;
use spt_quartermaster::db::{
    queue_review::ReviewPolicy,
    users::{InsertPendingOp, QueueAction},
};

#[test]
fn fresh_admission_rejects_uncapturable_supplied_archive() {
    let root = tempfile::tempdir().unwrap();
    let db = spt_quartermaster::db::Database::open(&root.path().join("fixture.db")).unwrap();
    let missing = root.path().join("missing.zip");
    for archive in [&missing, root.path()] {
        let result = db.insert_pending_op(&InsertPendingOp {
            action: QueueAction::Install,
            forge_mod_id: Some(1),
            forge_version_id: Some(1),
            mod_name: "fresh",
            metadata: Some(r#"{"version":"1","dependencies":[]}"#),
            queued_by: None,
            item_type: "mod",
            forge_addon_id: None,
            archive_path: archive.to_str(),
            source: "forge",
            source_url: None,
            origin: "web",
            review_policy: ReviewPolicy::ReviewRequired,
        });
        assert!(
            result.is_err(),
            "fresh supplied bytes must be captured, not silently treated as legacy"
        );
        assert!(db.list_pending_ops().unwrap().is_empty());
    }
}

#[test]
fn reviewed_queue_automatic_alias_of_claimed_artifact_is_excluded() {
    let root = tempfile::tempdir().unwrap();
    let archive = root.path().join("shared.zip");
    std::fs::write(&archive, b"shared bytes").unwrap();
    let db = spt_quartermaster::db::Database::open(&root.path().join("fixture.db")).unwrap();
    for (id, policy) in [
        (1, ReviewPolicy::ReviewRequired),
        (2, ReviewPolicy::CliAutomatic),
    ] {
        db.insert_pending_op(&InsertPendingOp {
            action: QueueAction::Install,
            forge_mod_id: Some(id),
            forge_version_id: Some(1),
            mod_name: "Shared",
            metadata: Some(r#"{"version":"1","dependencies":[]}"#),
            queued_by: None,
            item_type: "mod",
            forge_addon_id: None,
            archive_path: archive.to_str(),
            source: "forge",
            source_url: None,
            origin: "cli",
            review_policy: policy,
        })
        .unwrap();
    }
    db.conn()
        .execute(
            "INSERT INTO queue_attempts(scope,digest) VALUES ('protected','fixture-shared')",
            [],
        )
        .unwrap();
    db.conn().execute("INSERT INTO queue_claims(attempt_id,row_id,ordinal,subject_key,archive_path,frozen,required_rows,status) VALUES (1,1,0,'mod:forge:1',?1,'{}','[]','uncertain')",[archive.to_str().unwrap()]).unwrap();
    assert!(
        db.list_automatic_nonremoval_pending_ops()
            .unwrap()
            .is_empty(),
        "automatic cleanup must not unlink an active claimed artifact through another row"
    );
}

#[test]
fn reviewed_queue_orphan_sweep_waits_for_admission_commit() {
    use spt_quartermaster::{db::Database, dirs::QumaDirs};
    let root = tempfile::tempdir().unwrap();
    let dirs = QumaDirs::from_legacy(root.path().into());
    std::fs::create_dir_all(dirs.queue_dir()).unwrap();
    let archive = dirs.queue_dir().join("admitting.zip");
    std::fs::write(&archive, b"staged bytes").unwrap();
    let db = Database::open(&dirs.db_path()).unwrap();
    let reader = Database::open(&dirs.db_path()).unwrap();
    let alias = dirs.queue_dir().join(".").join("admitting.zip");
    let tx =
        rusqlite::Transaction::new_unchecked(db.conn(), rusqlite::TransactionBehavior::Immediate)
            .unwrap();
    db.insert_pending_op(&InsertPendingOp {
        action: QueueAction::Install,
        forge_mod_id: Some(7),
        forge_version_id: Some(1),
        mod_name: "Admitting",
        metadata: Some(r#"{"version":"1","dependencies":[]}"#),
        queued_by: None,
        item_type: "mod",
        forge_addon_id: None,
        archive_path: alias.to_str(),
        source: "forge",
        source_url: None,
        origin: "web",
        review_policy: ReviewPolicy::ReviewRequired,
    })
    .unwrap();
    let (started, ready) = std::sync::mpsc::channel();
    let (finished, done) = std::sync::mpsc::channel();
    let worker = std::thread::spawn(move || {
        started.send(()).unwrap();
        spt_quartermaster::queue::sweep_orphaned_archives(&dirs, &reader);
        finished.send(()).unwrap();
    });
    ready.recv().unwrap();
    assert!(
        done.recv_timeout(std::time::Duration::from_millis(200))
            .is_err(),
        "sweeper must acquire writer exclusion, not delete from a stale snapshot"
    );
    tx.commit().unwrap();
    done.recv_timeout(std::time::Duration::from_secs(10))
        .unwrap();
    worker.join().unwrap();
    assert_eq!(std::fs::read(archive).unwrap(), b"staged bytes");
}

#[actix_web::test]
async fn reviewed_queue_cancel_preserves_active_claim_artifact() {
    let mut app = TestAppBuilder::new()
        .with_user("admin", "pass", "admin")
        .build()
        .await;
    let archive = app.dirs().root.join("claimed.zip");
    std::fs::write(&archive, b"owned staged bytes").unwrap();
    let (row, parent) = {
        let db = app.db.lock();
        let row = db
            .insert_pending_op(&InsertPendingOp {
                action: QueueAction::Install,
                forge_mod_id: Some(91),
                forge_version_id: Some(1),
                mod_name: "Claimed",
                metadata: Some(r#"{"version":"1","dependencies":[]}"#),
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
        db.conn().execute("INSERT INTO pending_operations(action,forge_mod_id,mod_name,origin,review_policy) VALUES ('install',92,'Parent','web','review_required')",[]).unwrap();
        let parent = db.conn().last_insert_rowid();
        db.update_pending_op_metadata(
            row,
            r#"{"version":"1","dependencies":[],"queued_for":[92]}"#,
        )
        .unwrap();
        db.conn()
            .execute(
                "INSERT INTO queue_attempts(scope,digest) VALUES ('protected','fixture-owned')",
                [],
            )
            .unwrap();
        let attempt = db.conn().last_insert_rowid();
        db.conn().execute("INSERT INTO queue_claims(attempt_id,row_id,ordinal,subject_key,archive_path,frozen,required_rows,status) VALUES (?1,?2,0,'mod:forge:91',?3,'{}','[]','uncertain')",rusqlite::params![attempt,row,archive.to_str().unwrap()]).unwrap();
        (row, parent)
    };
    app.login_as("admin", "pass").await;
    let csrf = app.csrf_token_from("/quma/").await;
    let parent_response = app
        .post_form(
            &format!("/quma/queue/{parent}/cancel"),
            &format!("csrf_token={csrf}"),
        )
        .await;
    assert!(matches!(
        parent_response.status(),
        StatusCode::INTERNAL_SERVER_ERROR | StatusCode::CONFLICT
    ));
    assert!(
        app.db
            .lock()
            .list_pending_ops()
            .unwrap()
            .iter()
            .any(|op| op.id == parent),
        "failed cascade cancel must roll back its first deletion"
    );
    let response = app
        .post_form(
            &format!("/quma/queue/{row}/cancel"),
            &format!("csrf_token={csrf}"),
        )
        .await;
    assert!(matches!(
        response.status(),
        StatusCode::INTERNAL_SERVER_ERROR | StatusCode::CONFLICT
    ));
    assert_eq!(
        std::fs::read(&archive).expect("rejected cancellation must not unlink claimed bytes"),
        b"owned staged bytes"
    );
    assert!(app
        .db
        .lock()
        .list_pending_ops()
        .unwrap()
        .iter()
        .any(|op| op.id == row));
}
