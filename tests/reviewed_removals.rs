use spt_quartermaster::{
    cli::{apply, common::CliContext, remove},
    config::Config,
    db::{
        queue_review::ReviewPolicy,
        users::{InsertPendingOp, QueueAction},
        Database,
    },
    dirs::QumaDirs,
    forge::client::ForgeClient,
    spt::detect::SptInfo,
};

#[tokio::test]
async fn reviewed_queue_removal_publication_waits_for_finalization() {
    use spt_quartermaster::{
        db::requests::RequestStatus,
        queue::removal::{reserve, RemovalRequest},
        server_transition,
    };
    let f = Fixture::new(false);
    let db = &f.ctx.db;
    let user = db
        .insert_user("requester", None, None, "player", false)
        .unwrap();
    let request = db
        .create_mod_request(user, 10, "Mod10", None, None, "compatible", None)
        .unwrap();
    db.transition_request_status(
        request,
        &[RequestStatus::Pending],
        RequestStatus::Installed,
        None,
        None,
    )
    .unwrap();
    let guard = server_transition::acquire(&f.ctx.dirs).await.unwrap();
    let prepared =
        server_transition::prepare_update(guard.clone(), &f.ctx.config, &f.ctx.dirs, None, None)
            .await
            .unwrap();
    let reservation = reserve(
        db,
        &f.ctx.dirs,
        guard,
        RemovalRequest::TargetMod(f.ids[0]),
        None,
    )
    .unwrap();
    db.conn().execute_batch("CREATE TRIGGER fail_removal_completion BEFORE UPDATE OF status ON queue_removals WHEN NEW.status='applied' BEGIN SELECT RAISE(ABORT,'fixture interrupted completion'); END;").unwrap();
    assert!(reservation
        .execute(&prepared, db, &f.ctx.dirs, &f.ctx.config)
        .is_err());
    assert_eq!(
        db.get_mod_request(request).unwrap().unwrap().status,
        RequestStatus::Installed.as_str()
    );
}

#[tokio::test]
async fn automatic_removal_uncertainty_preserves_outcomes_and_continues() {
    use parking_lot::Mutex;
    use spt_quartermaster::{
        queue::{
            removal::{reserve, RemovalRequest},
            review::{apply_selection, ApplyContext, ApplySelection},
        },
        server_transition,
    };
    use std::sync::Arc;
    let f = Fixture::new(false);
    let rows = [10, 20, 30, 40].map(|forge| {
        f.stage(
            forge,
            false,
            QueueAction::Remove,
            ReviewPolicy::CliAutomatic,
        )
        .unwrap()
    });
    let guard = server_transition::acquire(&f.ctx.dirs).await.unwrap();
    let _other_owner = reserve(
        &f.ctx.db,
        &f.ctx.dirs,
        guard.clone(),
        RemovalRequest::TargetMod(f.ids[3]),
        None,
    )
    .unwrap();
    f.ctx.db.conn().execute_batch(&format!("CREATE TRIGGER interrupt_second_removal BEFORE UPDATE OF status ON queue_removals WHEN NEW.status='applied' AND NEW.row_id={} BEGIN SELECT RAISE(ABORT,'fixture interrupted finalization'); END;", rows[1])).unwrap();
    let db = Arc::new(Mutex::new(Database::open(&f.ctx.dirs.db_path()).unwrap()));
    let ctx = ApplyContext {
        config: &f.ctx.config,
        dirs: &f.ctx.dirs,
        forge: &f.ctx.forge,
        container_mgr: None,
        svm: None,
        db: db.clone(),
    };
    let first = apply_selection(&ctx, guard.clone(), ApplySelection::AutomaticOnly)
        .await
        .unwrap();
    assert_eq!(
        first.applied.iter().map(|x| x.row_id).collect::<Vec<_>>(),
        vec![rows[0], rows[2]]
    );
    assert_eq!(first.uncertain.len(), 1);
    assert_eq!(first.uncertain[0].row_id, rows[1]);
    assert!(first.uncertain[0]
        .reason
        .contains("fixture interrupted finalization"));
    assert_eq!(first.blocked.len(), 1);
    assert_eq!(first.blocked[0].row_id, rows[3]);
    let removed = f.temp.path().join("SPT/user/mods/Mod20/payload");
    assert!(
        !removed.exists(),
        "failure must occur after actual filesystem mutation"
    );
    let original_reason: String = db
        .lock()
        .conn()
        .query_row(
            "SELECT reason FROM queue_removals WHERE row_id=?1 AND status='uncertain'",
            [rows[1]],
            |r| r.get(0),
        )
        .unwrap();
    std::fs::create_dir_all(removed.parent().unwrap()).unwrap();
    std::fs::write(&removed, b"must not replay").unwrap();
    let again = apply_selection(&ctx, guard, ApplySelection::AutomaticOnly)
        .await
        .unwrap();
    assert!(again.applied.is_empty());
    assert_eq!(again.uncertain.len(), 1);
    assert_eq!(again.uncertain[0].row_id, rows[1]);
    assert_eq!(again.blocked.len(), 1);
    assert_eq!(std::fs::read(removed).unwrap(), b"must not replay");
    let db = db.lock();
    assert_eq!(db.list_pending_ops().unwrap().len(), 2);
    assert_eq!(
        db.conn()
            .query_row::<String, _, _>(
                "SELECT reason FROM queue_removals WHERE row_id=?1",
                [rows[1]],
                |r| r.get(0)
            )
            .unwrap(),
        original_reason
    );
    assert_eq!(
        db.conn()
            .query_row::<i64, _, _>(
                "SELECT count(*) FROM queue_removals WHERE status='applied'",
                [],
                |r| r.get(0)
            )
            .unwrap(),
        2
    );
    assert_eq!(
        db.conn()
            .query_row::<i64, _, _>(
                "SELECT count(*) FROM queue_claims WHERE row_id=?1",
                [rows[1]],
                |r| r.get(0)
            )
            .unwrap(),
        0
    );
    assert!(db
        .recent_queue_outcomes()
        .unwrap()
        .iter()
        .any(|o| o.row_id == rows[1] && o.status == "uncertain"));
}

struct Fixture {
    temp: tempfile::TempDir,
    ctx: CliContext,
    ids: [i64; 4],
    addon: i64,
}
impl Fixture {
    fn new(edges: bool) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let dirs = QumaDirs::from_legacy(temp.path().into());
        std::fs::create_dir_all(temp.path().join("SPT")).unwrap();
        std::fs::write(temp.path().join("SPT/SPT.Server.exe"), b"").unwrap();
        let db = Database::open(&dirs.db_path()).unwrap();
        let ids = [10, 20, 30, 40].map(|forge| {
            let id = db
                .insert_mod(
                    Some(forge),
                    Some(1),
                    &format!("Mod{forge}"),
                    None,
                    "1",
                    "forge",
                    None,
                    None,
                )
                .unwrap();
            let path = format!("SPT/user/mods/Mod{forge}/payload");
            std::fs::create_dir_all(temp.path().join(&path).parent().unwrap()).unwrap();
            std::fs::write(temp.path().join(&path), format!("payload{forge}")).unwrap();
            db.insert_file(id, &path, Some("hash"), Some(9)).unwrap();
            id
        });
        let addon = db
            .insert_addon(30, ids[1], 1, "Owned", None, "1", None)
            .unwrap();
        std::fs::write(temp.path().join("addon-payload"), b"owned").unwrap();
        db.conn().execute("INSERT INTO installed_files(addon_id,file_path,file_hash,file_size,source) VALUES (?1,'addon-payload','hash',5,'server')", [addon]).unwrap();
        if edges {
            Self::edges(&db, &ids);
        }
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
        Self {
            temp,
            ctx,
            ids,
            addon,
        }
    }
    fn edges(db: &Database, ids: &[i64; 4]) {
        db.insert_dependency(ids[1], Some(ids[0]), Some(10), Some("A"), None)
            .unwrap();
        db.insert_dependency(ids[2], Some(ids[1]), Some(20), Some("B"), None)
            .unwrap();
    }
    fn stage(
        &self,
        forge: i64,
        addon: bool,
        action: QueueAction,
        policy: ReviewPolicy,
    ) -> rusqlite::Result<i64> {
        let archive = self.temp.path().join(format!("archive-{forge}-{addon}"));
        if !archive.exists() {
            std::fs::write(&archive, b"protected archive").unwrap();
        }
        self.ctx.db.insert_pending_op(&InsertPendingOp {
            action,
            forge_mod_id: (!addon).then_some(forge),
            forge_version_id: Some(2),
            mod_name: "fixture",
            metadata: Some(r#"{"version":"2","dependencies":[]}"#),
            queued_by: None,
            item_type: if addon { "addon" } else { "mod" },
            forge_addon_id: addon.then_some(forge),
            archive_path: if action == QueueAction::Remove {
                None
            } else {
                archive.to_str()
            },
            source: "forge",
            source_url: None,
            origin: if policy == ReviewPolicy::CliAutomatic {
                "cli"
            } else {
                "web"
            },
            review_policy: policy,
        })
    }
    fn intact(&self) {
        for (forge, id) in [10, 20, 30].into_iter().zip(self.ids) {
            assert!(
                self.ctx.db.get_mod(id).unwrap().is_some(),
                "mod {forge} deleted"
            );
            assert_eq!(
                std::fs::read(
                    self.temp
                        .path()
                        .join(format!("SPT/user/mods/Mod{forge}/payload"))
                )
                .unwrap(),
                format!("payload{forge}").as_bytes()
            );
        }
        assert!(self.ctx.db.get_addon(self.addon).unwrap().is_some());
        assert_eq!(
            std::fs::read(self.temp.path().join("addon-payload")).unwrap(),
            b"owned"
        );
    }
}

#[tokio::test]
async fn reviewed_queue_unknown_graph_keeps_removal_and_runs_unrelated_work() {
    let f = Fixture::new(false);
    let queued = f
        .stage(10, false, QueueAction::Remove, ReviewPolicy::CliAutomatic)
        .unwrap();
    f.stage(40, false, QueueAction::Remove, ReviewPolicy::CliAutomatic)
        .unwrap();
    f.ctx
        .db
        .insert_dependency(f.ids[0], None, Some(999), Some("missing"), None)
        .unwrap();
    // Display text must never be interpreted as an outcome category.
    f.ctx
        .db
        .conn()
        .execute(
            "UPDATE pending_operations SET mod_name='Protected work pretending' WHERE id=?1",
            [queued],
        )
        .unwrap();
    let error = apply::drain_automatic(&f.ctx).await.unwrap_err();
    assert!(error.to_string().contains("unresolvable"));
    f.intact();
    assert!(f.ctx.db.get_mod(f.ids[3]).unwrap().is_none());
    assert!(f
        .ctx
        .db
        .list_pending_ops()
        .unwrap()
        .iter()
        .any(|op| op.id == queued));
}

#[tokio::test]
async fn reviewed_queue_direct_addon_and_local_identity_control() {
    let f = Fixture::new(false);
    f.stage(30, true, QueueAction::Update, ReviewPolicy::ReviewRequired)
        .unwrap();
    assert!(remove::run("30", true, true, true, &f.ctx).await.is_err());
    // The mod and addon Forge namespaces are distinct.
    remove::run("30", true, true, false, &f.ctx).await.unwrap();
    assert!(f.ctx.db.get_addon(f.addon).unwrap().is_some());
    assert_eq!(
        std::fs::read(f.temp.path().join("addon-payload")).unwrap(),
        b"owned"
    );
    let local = f
        .ctx
        .db
        .insert_mod(None, None, "Local", None, "1", "file", None, None)
        .unwrap();
    f.stage(
        local,
        false,
        QueueAction::Install,
        ReviewPolicy::ReviewRequired,
    )
    .unwrap();
    remove::run("Local", true, true, false, &f.ctx)
        .await
        .unwrap();
    assert!(
        f.ctx.db.get_mod(local).unwrap().is_none(),
        "local database ID must not alias a Forge subject"
    );
    let f = Fixture::new(false);
    remove::run("30", true, true, true, &f.ctx).await.unwrap();
    assert!(f.ctx.db.get_addon(f.addon).unwrap().is_none());
    assert!(f.ctx.db.get_mod(f.ids[1]).unwrap().is_some());
    assert!(!f.temp.path().join("addon-payload").exists());
}

#[tokio::test]
async fn reviewed_queue_interrupted_removal_keeps_ownership_without_retry() {
    let f = Fixture::new(false);
    f.ctx.db.conn().execute_batch(&format!("CREATE TRIGGER interrupt_removal BEFORE DELETE ON installed_mods WHEN OLD.id={} BEGIN SELECT RAISE(ABORT,'fixture interruption'); END;",f.ids[0])).unwrap();
    assert!(remove::run("10", true, true, false, &f.ctx).await.is_err());
    let path = f.temp.path().join("SPT/user/mods/Mod10/payload");
    assert!(
        !path.exists(),
        "fixture interrupts after filesystem intention"
    );
    let reopened = Database::open(&f.ctx.dirs.db_path()).unwrap();
    let (status, reason): (String, String) = reopened
        .conn()
        .query_row("SELECT status,reason FROM queue_removals", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .unwrap();
    assert_eq!(status, "uncertain");
    assert!(reason.contains("fixture interruption"), "{reason}");
    let write_id: String = reopened
        .conn()
        .query_row(
            "SELECT i.id FROM headless_publication p
             JOIN headless_publication_intents i ON i.id = p.active_id
             WHERE p.id = 1 AND i.phase = 'active'",
            [],
            |r| r.get(0),
        )
        .expect("interrupted removal must leave a durable dirty publication");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, b"do not retry").unwrap();
    assert!(remove::run("10", true, true, false, &f.ctx).await.is_err());
    assert_eq!(std::fs::read(&path).unwrap(), b"do not retry");
    assert!(f
        .stage(10, false, QueueAction::Update, ReviewPolicy::ReviewRequired)
        .is_err());

    let automatic = f
        .stage(40, false, QueueAction::Remove, ReviewPolicy::CliAutomatic)
        .unwrap();
    let protected = f
        .stage(20, false, QueueAction::Update, ReviewPolicy::ReviewRequired)
        .unwrap();
    let error = apply::drain_automatic(&f.ctx).await.unwrap_err();
    assert!(
        error.to_string().contains("active publication"),
        "{error:#}"
    );
    assert!(reopened.recent_queue_outcomes().unwrap().is_empty());

    let error = remove::run("40", true, true, false, &f.ctx)
        .await
        .unwrap_err();
    assert!(
        format!("{error:#}").contains("unresolved write intent"),
        "{error:#}"
    );
    assert_eq!(
        std::fs::read(f.temp.path().join("SPT/user/mods/Mod40/payload")).unwrap(),
        b"payload40"
    );
    assert!(reopened.get_mod(f.ids[3]).unwrap().is_some());
    assert_eq!(
        reopened
            .conn()
            .query_row("SELECT count(*) FROM queue_removals", [], |r| r
                .get::<_, i64>(0))
            .unwrap(),
        1,
        "a publication refusal must not strand a second removal reservation"
    );

    use spt_quartermaster::cli::headless::{run, HeadlessAction};
    let verify = HeadlessAction::VerifyPublication { write_id };
    run(&verify, &f.ctx.dirs, None)
        .await
        .expect_err("mixed filesystem/DB evidence must not seal the publication");
    // Simulate manual reconciliation to the exact recorded target, not a retry.
    reopened
        .conn()
        .execute_batch("DROP TRIGGER interrupt_removal")
        .unwrap();
    std::fs::remove_file(path).unwrap();
    reopened.delete_mod(f.ids[0]).unwrap();
    run(&verify, &f.ctx.dirs, None).await.unwrap();
    assert_eq!(apply::drain_automatic(&f.ctx).await.unwrap(), 1);
    assert!(reopened.get_mod(f.ids[3]).unwrap().is_none());
    assert_eq!(
        reopened
            .list_pending_ops()
            .unwrap()
            .iter()
            .map(|op| op.id)
            .collect::<Vec<_>>(),
        vec![protected],
        "automatic Apply should retire only the independent queued removal {automatic}"
    );
}

#[test]
fn reviewed_queue_named_cascade_rejects_expansion_and_cycles_are_finite() {
    use spt_quartermaster::{
        queue::removal::{reserve, RemovalRequest},
        server_transition::TransitionGuard,
    };
    let f = Fixture::new(true);
    let guard = TransitionGuard::try_acquire(&f.ctx.dirs).unwrap();
    assert!(reserve(
        &f.ctx.db,
        &f.ctx.dirs,
        guard.clone(),
        RemovalRequest::NamedCascade {
            root: f.ids[0],
            dependents: vec![f.ids[1]]
        },
        None
    )
    .is_err());
    f.intact();
    f.ctx
        .db
        .insert_dependency(f.ids[0], Some(f.ids[2]), Some(30), None, None)
        .unwrap();
    let prepared = tokio::runtime::Runtime::new()
        .unwrap()
        .block_on(spt_quartermaster::server_transition::prepare_update(
            guard.clone(),
            &f.ctx.config,
            &f.ctx.dirs,
            None,
            None,
        ))
        .unwrap();
    let owned = reserve(
        &f.ctx.db,
        &f.ctx.dirs,
        guard,
        RemovalRequest::NamedCascade {
            root: f.ids[0],
            dependents: vec![f.ids[1], f.ids[2]],
        },
        None,
    )
    .unwrap();
    owned
        .execute(&prepared, &f.ctx.db, &f.ctx.dirs, &f.ctx.config)
        .unwrap();
    for id in f.ids.iter().take(3) {
        assert!(f.ctx.db.get_mod(*id).unwrap().is_none());
    }
    assert!(f.ctx.db.get_mod(f.ids[3]).unwrap().is_some());
}

#[tokio::test]
async fn reviewed_queue_active_claim_protects_transitive_effects() {
    let f = Fixture::new(true);
    let row = f
        .stage(30, false, QueueAction::Update, ReviewPolicy::CliAutomatic)
        .unwrap();
    f.ctx
        .db
        .conn()
        .execute(
            "INSERT INTO queue_attempts(scope,digest) VALUES ('automatic','C-active')",
            [],
        )
        .unwrap();
    f.ctx.db.conn().execute("INSERT INTO queue_claims(attempt_id,row_id,ordinal,subject_key,archive_path,frozen,required_rows,status) VALUES (1,?1,0,'mod:forge:30','private','{}','[]','uncertain')",[row]).unwrap();
    assert!(f
        .stage(10, false, QueueAction::Remove, ReviewPolicy::CliAutomatic)
        .is_err());
    assert!(remove::run("10", true, true, false, &f.ctx).await.is_err());
    f.intact();
}

#[test]
fn reviewed_queue_dependency_reuse_checks_policy_version_and_transaction() {
    let f = Fixture::new(false);
    let dep = f
        .stage(
            30,
            false,
            QueueAction::Install,
            ReviewPolicy::ReviewRequired,
        )
        .unwrap();
    assert!(f
        .ctx
        .db
        .pending_for_policy(
            "mod:forge:30",
            QueueAction::Install,
            ReviewPolicy::CliAutomatic
        )
        .is_err());
    assert!(f
        .ctx
        .db
        .link_pending_dependency(30, 2, 50, ReviewPolicy::CliAutomatic)
        .is_err());
    assert!(f
        .ctx
        .db
        .link_pending_dependency(30, 99, 50, ReviewPolicy::ReviewRequired)
        .is_err());
    let before = f.ctx.db.list_pending_ops().unwrap()[0].clone();
    {
        let _tx = rusqlite::Transaction::new_unchecked(
            f.ctx.db.conn(),
            rusqlite::TransactionBehavior::Immediate,
        )
        .unwrap();
        f.stage(50, false, QueueAction::Install, ReviewPolicy::CliAutomatic)
            .unwrap();
        assert!(f
            .ctx
            .db
            .link_pending_dependency(30, 2, 50, ReviewPolicy::CliAutomatic)
            .is_err());
    }
    let rows = f.ctx.db.list_pending_ops().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].id, dep);
    assert_eq!(rows[0].metadata, before.metadata);
    f.stage(
        50,
        false,
        QueueAction::Install,
        ReviewPolicy::ReviewRequired,
    )
    .unwrap();
    f.ctx
        .db
        .link_pending_dependency(30, 2, 50, ReviewPolicy::ReviewRequired)
        .unwrap();
    let row = f
        .ctx
        .db
        .list_pending_ops()
        .unwrap()
        .into_iter()
        .find(|op| op.id == dep)
        .unwrap();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(row.metadata.as_deref().unwrap()).unwrap()
            ["queued_for"],
        serde_json::json!([50])
    );
    assert_eq!(
        std::fs::read(row.archive_path.unwrap()).unwrap(),
        b"protected archive"
    );
}

#[test]
fn reviewed_queue_cross_policy_link_cannot_mutate_existing_metadata() {
    let f = Fixture::new(false);
    let protected = f
        .stage(30, false, QueueAction::Update, ReviewPolicy::ReviewRequired)
        .unwrap();
    f.stage(40, false, QueueAction::Install, ReviewPolicy::CliAutomatic)
        .unwrap();
    let before = f
        .ctx
        .db
        .list_pending_ops()
        .unwrap()
        .into_iter()
        .find(|p| p.id == protected)
        .unwrap();
    assert!(f
        .ctx
        .db
        .update_pending_op_metadata(
            protected,
            r#"{"version":"2","dependencies":[],"queued_for":[40]}"#
        )
        .is_err());
    let after = f
        .ctx
        .db
        .list_pending_ops()
        .unwrap()
        .into_iter()
        .find(|p| p.id == protected)
        .unwrap();
    assert_eq!(after.metadata, before.metadata);
    assert_eq!(after.archive_path, before.archive_path);
    assert_eq!(
        std::fs::read(after.archive_path.unwrap()).unwrap(),
        b"protected archive"
    );
}

#[test]
fn reviewed_queue_removal_reservation_excludes_second_connection_and_survives_reopen() {
    use spt_quartermaster::queue::removal::{reserve, RemovalRequest};
    use spt_quartermaster::server_transition::TransitionGuard;
    let f = Fixture::new(true);
    let queued = f
        .stage(10, false, QueueAction::Remove, ReviewPolicy::CliAutomatic)
        .unwrap();
    let guard = TransitionGuard::try_acquire(&f.ctx.dirs).unwrap();
    let prepared = tokio::runtime::Runtime::new()
        .unwrap()
        .block_on(spt_quartermaster::server_transition::prepare_update(
            guard.clone(),
            &f.ctx.config,
            &f.ctx.dirs,
            None,
            None,
        ))
        .unwrap();
    let reservation = reserve(
        &f.ctx.db,
        &f.ctx.dirs,
        guard,
        RemovalRequest::CascadeMod(f.ids[0]),
        Some(queued),
    )
    .unwrap();
    // The committed reservation is the deterministic pause before filesystem work.
    let other = Database::open(&f.ctx.dirs.db_path()).unwrap();
    assert!(other.delete_pending_op(queued).is_err());
    assert!(other.conn().execute("INSERT INTO pending_operations(action,forge_mod_id,mod_name,origin,review_policy) VALUES ('update',30,'C','web','review_required')",[]).is_err());
    assert!(other.conn().execute("INSERT INTO pending_operations(action,forge_mod_id,mod_name,origin,review_policy) VALUES ('update',50,'unrelated','web','review_required')",[]).is_ok());
    f.intact();
    reservation
        .execute(&prepared, &f.ctx.db, &f.ctx.dirs, &f.ctx.config)
        .unwrap();
    assert!(f.ctx.db.get_mod(f.ids[0]).unwrap().is_none());
    assert!(f.ctx.db.get_mod(f.ids[1]).unwrap().is_none());
    assert!(f.ctx.db.get_addon(f.addon).unwrap().is_none());
    assert!(other.conn().execute("INSERT INTO pending_operations(action,forge_mod_id,mod_name,origin,review_policy) VALUES ('install',30,'C','web','review_required')",[]).is_ok());

    let f = Fixture::new(true);
    let guard = TransitionGuard::try_acquire(&f.ctx.dirs).unwrap();
    let reservation = reserve(
        &f.ctx.db,
        &f.ctx.dirs,
        guard,
        RemovalRequest::TargetMod(f.ids[0]),
        None,
    )
    .unwrap();
    drop(reservation);
    let reopened = Database::open(&f.ctx.dirs.db_path()).unwrap();
    assert!(reopened.conn().execute("INSERT INTO pending_operations(action,forge_mod_id,mod_name,origin,review_policy) VALUES ('update',30,'C','web','review_required')",[]).is_err());
    let guard = TransitionGuard::try_acquire(&f.ctx.dirs).unwrap();
    assert!(reserve(
        &reopened,
        &f.ctx.dirs,
        guard,
        RemovalRequest::TargetMod(f.ids[0]),
        None
    )
    .is_err());
    f.intact();
}

#[test]
fn reviewed_queue_automatic_removal_conflict_both_admission_orders() {
    for addon in [false, true] {
        for reverse in [false, true] {
            let f = Fixture::new(true);
            let first = if reverse {
                f.stage(10, false, QueueAction::Remove, ReviewPolicy::CliAutomatic)
            } else {
                f.stage(30, addon, QueueAction::Update, ReviewPolicy::ReviewRequired)
            }
            .unwrap();
            let second = if reverse {
                f.stage(30, addon, QueueAction::Update, ReviewPolicy::ReviewRequired)
            } else {
                f.stage(10, false, QueueAction::Remove, ReviewPolicy::CliAutomatic)
            };
            assert!(
                second.is_err(),
                "overlapping admission must reject either order"
            );
            assert_eq!(f.ctx.db.list_pending_ops().unwrap()[0].id, first);
            assert_eq!(f.ctx.db.list_pending_ops().unwrap().len(), 1);
            f.stage(40, false, QueueAction::Remove, ReviewPolicy::CliAutomatic)
                .unwrap();
            f.intact();
        }
    }
}

#[tokio::test]
async fn reviewed_queue_direct_removal_conflict_and_target_only_control() {
    for addon in [false, true] {
        let f = Fixture::new(true);
        let protected = f
            .stage(30, addon, QueueAction::Update, ReviewPolicy::ReviewRequired)
            .unwrap();
        if addon {
            f.ctx
                .db
                .conn()
                .execute(
                    "UPDATE mod_dependencies SET depends_on_mod_id=NULL WHERE mod_id=?1",
                    [f.ids[1]],
                )
                .unwrap();
        }
        let error = remove::run("10", true, true, false, &f.ctx)
            .await
            .expect_err("force/yes must not undercut protected dependent");
        assert!(error.to_string().contains("protected"), "{error:#}");
        f.intact();
        assert_eq!(f.ctx.db.list_pending_ops().unwrap()[0].id, protected);
        assert_eq!(
            std::fs::read(f.temp.path().join(format!("archive-30-{addon}"))).unwrap(),
            b"protected archive"
        );
        remove::run("40", true, true, false, &f.ctx).await.unwrap();
        assert!(f.ctx.db.get_mod(f.ids[3]).unwrap().is_none());
    }
    let f = Fixture::new(true);
    remove::run("10", true, true, false, &f.ctx).await.unwrap();
    assert!(f.ctx.db.get_mod(f.ids[0]).unwrap().is_none());
    assert!(
        f.ctx.db.get_mod(f.ids[1]).unwrap().is_some(),
        "--yes must not expand to cascade"
    );
    assert!(f.ctx.db.get_mod(f.ids[2]).unwrap().is_some());
    assert!(f.ctx.db.get_addon(f.addon).unwrap().is_some());
}

#[tokio::test]
async fn reviewed_queue_automatic_removal_conflict_graph_expansion_and_safe_control() {
    let f = Fixture::new(false);
    let removal = f
        .stage(10, false, QueueAction::Remove, ReviewPolicy::CliAutomatic)
        .unwrap();
    let protected = f
        .stage(30, false, QueueAction::Update, ReviewPolicy::ReviewRequired)
        .unwrap();
    let safe = f
        .stage(40, false, QueueAction::Remove, ReviewPolicy::CliAutomatic)
        .unwrap();
    Fixture::edges(&f.ctx.db, &f.ids);
    let guard =
        spt_quartermaster::server_transition::TransitionGuard::try_acquire(&f.ctx.dirs).unwrap();
    let error = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        apply::drain_automatic_under_transition(&f.ctx, guard.clone()),
    )
    .await
    .unwrap()
    .expect_err("blocked remainder is not an empty successful drain");
    assert!(
        spt_quartermaster::server_transition::TransitionGuard::try_acquire(&f.ctx.dirs).is_err()
    );
    assert!(error.to_string().contains("protected"), "{error:#}");
    f.intact();
    let rows = f.ctx.db.list_pending_ops().unwrap();
    assert!(rows.iter().any(|p| p.id == removal));
    assert!(rows.iter().any(|p| p.id == protected));
    assert!(!rows.iter().any(|p| p.id == safe));
    assert!(f.ctx.db.get_mod(f.ids[3]).unwrap().is_none());
    assert!(!f.temp.path().join("SPT/user/mods/Mod40/payload").exists());
}
