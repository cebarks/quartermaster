use super::*;
use crate::{
    db::Database, dirs::QumaDirs, headless::provisioning::inventory::Boot,
    server_transition::TransitionGuard,
};
use parking_lot::Mutex;

#[test]
fn b1_source_exclusion_only_advances_headless_revision_not_queue_revision() {
    let db = Database::open_in_memory().unwrap();
    let before = db.headless_publication().unwrap();
    let mod_id = db
        .insert_mod(None, None, "Excluded", None, "1", "local", None, None)
        .unwrap();
    let after_insert = db.headless_publication().unwrap();
    assert!(after_insert.stamp.revision > before.stamp.revision);

    let queue_before = db
        .conn()
        .query_row("SELECT count(*) FROM pending_operations", [], |r| {
            r.get::<_, i64>(0)
        })
        .unwrap();
    db.save_groups_atomic(&[(
        "No Headless".into(),
        "no-headless".into(),
        "optional".into(),
        true,
        vec![mod_id],
    )])
    .unwrap();
    let after_exclusion = db.headless_publication().unwrap();
    assert!(after_exclusion.stamp.revision > after_insert.stamp.revision);
    let queue_after = db
        .conn()
        .query_row("SELECT count(*) FROM pending_operations", [], |r| {
            r.get::<_, i64>(0)
        })
        .unwrap();
    assert_eq!(queue_after, queue_before);
}

#[test]
fn b1_source_fence_survives_policy_only_revision_and_clears_conditionally() {
    let temp = tempfile::tempdir().unwrap();
    let dirs = QumaDirs::from_root(temp.path().to_path_buf());
    let db = Database::open(&dirs.db_path()).unwrap();
    let boot = Boot {
        id: "a".repeat(64),
        started_at: "2026-12-13T10:00:00Z".into(),
    };
    let intent = WriteIntent::new(
        "write-fence",
        None,
        vec![],
        Some(BootFence::Previous(boot.clone())),
    );
    db.begin_publication_intent(
        &intent,
        &dirs.staging_dir().join("stage"),
        &dirs.staging_dir().join("final"),
    )
    .unwrap();
    let state = db.headless_publication().unwrap();
    assert_eq!(state.fence, Some(BootFence::Previous(boot.clone())));

    db.conn()
        .execute("INSERT INTO pending_operations (action, forge_mod_id, mod_name) VALUES ('install', 1, 'queued')", [])
        .unwrap();
    assert_eq!(db.headless_publication().unwrap().fence, state.fence);
    assert!(db
        .clear_boot_fence(&state.stamp, state.fence.as_ref().unwrap())
        .unwrap());
    assert_eq!(db.headless_publication().unwrap().fence, None);
}

#[test]
fn b1_source_crash_reopen_keeps_intent_dirty_until_seal() {
    let temp = tempfile::tempdir().unwrap();
    let dirs = QumaDirs::from_root(temp.path().to_path_buf());
    let db_path = dirs.db_path();
    let id;
    {
        let db = Database::open(&db_path).unwrap();
        let intent = WriteIntent::new("write-crash", None, vec![], None);
        let transition = TransitionGuard::try_acquire(&dirs).unwrap();
        let write = PublicationWrite::begin(&dirs, &db, &transition, intent).unwrap();
        id = write.id().to_owned();
        assert!(db.publication_intent(&id).unwrap().is_some());
        assert_eq!(
            db.headless_publication().unwrap().active.as_deref(),
            Some("write-crash")
        );
        std::mem::forget(write);
    }
    let db = Database::open(&db_path).unwrap();
    assert!(db.publication_intent(&id).unwrap().is_some());
    assert_eq!(
        db.headless_publication().unwrap().active.as_deref(),
        Some("write-crash")
    );
}

#[test]
fn b1_source_writer_matrix_rejects_outdated_predecessor_without_effects() {
    let temp = tempfile::tempdir().unwrap();
    let dirs = QumaDirs::from_root(temp.path().to_path_buf());
    let db = Database::open(&dirs.db_path()).unwrap();
    let transition = TransitionGuard::try_acquire(&dirs).unwrap();
    let first = PublicationWrite::begin(
        &dirs,
        &db,
        &transition,
        WriteIntent::new("write-a", None, vec![], None),
    )
    .unwrap();
    let first_stamp = first.seal(&db, &transition).unwrap();
    assert_eq!(first_stamp.revision, 1);

    let stale = WriteIntent::new(
        "write-stale",
        Some(Stamp {
            lineage: first_stamp.lineage.clone(),
            revision: 0,
        }),
        vec![],
        None,
    );
    let error = PublicationWrite::begin(&dirs, &db, &transition, stale).unwrap_err();
    assert!(error.to_string().contains("predecessor"));
    assert_eq!(db.headless_publication().unwrap().stamp, first_stamp);
}

#[test]
fn b1_source_fence_requires_exact_stamp_and_fence() {
    let db = Database::open_in_memory().unwrap();
    let state = db.headless_publication().unwrap();
    let wrong = Stamp {
        lineage: state.stamp.lineage.clone(),
        revision: state.stamp.revision + 1,
    };
    let fence = BootFence::Stopped;
    assert!(!db.clear_boot_fence(&wrong, &fence).unwrap());
    assert_eq!(db.headless_publication().unwrap().fence, None);
}

#[test]
fn b1_verify_cli_is_read_only_for_an_unresolved_write() {
    let temp = tempfile::tempdir().unwrap();
    let dirs = QumaDirs::from_root(temp.path().to_path_buf());
    let db = Database::open(&dirs.db_path()).unwrap();
    let transition = TransitionGuard::try_acquire(&dirs).unwrap();
    let write = PublicationWrite::begin(
        &dirs,
        &db,
        &transition,
        WriteIntent::new("verify-only", None, vec![], None),
    )
    .unwrap();
    let before = db.headless_publication().unwrap();
    let error = verify_publication(&dirs, &Mutex::new(db), &transition, write.id()).unwrap_err();
    assert!(error.to_string().contains("unresolved") || error.to_string().contains("evidence"));
    let db = Database::open(&dirs.db_path()).unwrap();
    assert_eq!(db.headless_publication().unwrap(), before);
    assert!(db.publication_intent(write.id()).unwrap().is_some());
    assert!(!dirs.root.join("headless-publication").exists());
}
