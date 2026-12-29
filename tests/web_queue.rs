mod common;
#[path = "common/legacy_queue.rs"]
mod legacy_queue;
#[path = "common/queue_inspection.rs"]
mod queue_inspection;

use actix_web::http::StatusCode;
use common::TestAppBuilder;
use spt_quartermaster::db::rbac::Permission;
use spt_quartermaster::db::users::{InsertPendingOp, QueueAction};

fn seed_private_pending_item(app: &common::TestApp) {
    app.db
        .lock()
        .insert_pending_op(&InsertPendingOp {
            origin: "web",
            review_policy: spt_quartermaster::db::queue_review::ReviewPolicy::ReviewRequired,
            action: QueueAction::Install,
            forge_mod_id: Some(42),
            forge_version_id: Some(43),
            mod_name: "workbench-private-pending-item",
            metadata: None,
            queued_by: Some("host"),
            item_type: "mod",
            forge_addon_id: None,
            archive_path: None,
            source: "forge",
            source_url: None,
        })
        .unwrap();
}

#[actix_web::test]
async fn queue_content_requires_auth() {
    let mut app = TestAppBuilder::new().build().await;

    let resp = app.get("/quma/api/queue/content").await;
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
}

#[actix_web::test]
async fn queue_content_loads() {
    let mut app = TestAppBuilder::new()
        .with_user("admin", "pass", "admin")
        .build()
        .await;

    app.login_as("admin", "pass").await;

    let resp = app.get("/quma/api/queue/content").await;
    assert_eq!(resp.status(), StatusCode::OK);
}

#[actix_web::test]
async fn workbench_player_cannot_read_batch() {
    let mut app = TestAppBuilder::new()
        .with_user("player", "pass", "player")
        .build()
        .await;
    seed_private_pending_item(&app);

    app.login_as("player", "pass").await;

    let queue = app.get("/quma/api/queue/content").await;
    assert_eq!(queue.status(), StatusCode::FORBIDDEN);
    let queue_html = String::from_utf8(actix_web::test::read_body(queue).await.to_vec()).unwrap();
    assert!(!queue_html.contains("workbench-private-pending-item"));
    assert!(!queue_html.contains("data-review-digest"));
    assert!(!queue_html.contains("1 pending"));

    let tasks = app.get("/quma/api/tasks/status").await;
    assert_eq!(tasks.status(), StatusCode::FORBIDDEN);
    let task_html = String::from_utf8(actix_web::test::read_body(tasks).await.to_vec()).unwrap();
    assert!(!task_html.contains("workbench-private-pending-item"));

    let overview = app.get("/quma/api/dashboard/mods").await;
    assert_eq!(overview.status(), StatusCode::OK);
    let overview_html =
        String::from_utf8(actix_web::test::read_body(overview).await.to_vec()).unwrap();
    assert!(!overview_html.contains("workbench-private-pending-item"));
    assert!(!overview_html.contains("1 pending"));
}

#[actix_web::test]
async fn task_visibility_applies_to_reads_and_dismissals() {
    let mut controller = TestAppBuilder::new()
        .with_user("controller", "pass", "player")
        .build()
        .await;
    {
        let db = controller.db.lock();
        db.create_role(
            "server-controller-only",
            "Server controller only",
            &[Permission::ServerControl],
        )
        .unwrap();
        let user = db.get_user_by_username("controller").unwrap().unwrap();
        db.update_user_role(user.id, "server-controller-only")
            .unwrap();
    }
    let dismissed_task = controller.start_task("Checking", "workbench-dismissed-task", 1);
    controller.start_task("Checking", "workbench-other-task", 2);
    controller.login_as("controller", "pass").await;

    assert_eq!(
        controller.get("/quma/api/tasks/status").await.status(),
        StatusCode::FORBIDDEN
    );
    let csrf = controller.csrf_token_from("/quma/").await;
    let response = controller
        .post_form(
            &format!("/quma/api/tasks/{dismissed_task}/dismiss"),
            &format!("csrf_token={csrf}"),
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let controller_html =
        String::from_utf8(actix_web::test::read_body(response).await.to_vec()).unwrap();
    assert!(!controller_html.contains("workbench-dismissed-task"));
    assert!(!controller_html.contains("workbench-other-task"));

    let mut queue_manager = TestAppBuilder::new()
        .with_user("queue-manager", "pass", "player")
        .build()
        .await;
    {
        let db = queue_manager.db.lock();
        db.create_role(
            "queue-reader-only",
            "Queue reader only",
            &[Permission::QueueManage],
        )
        .unwrap();
        let user = db.get_user_by_username("queue-manager").unwrap().unwrap();
        db.update_user_role(user.id, "queue-reader-only").unwrap();
    }
    queue_manager.start_task("Checking", "workbench-visible-task", 3);
    queue_manager.login_as("queue-manager", "pass").await;
    let response = queue_manager.get("/quma/api/tasks/status").await;
    assert_eq!(response.status(), StatusCode::OK);
    let queue_html =
        String::from_utf8(actix_web::test::read_body(response).await.to_vec()).unwrap();
    assert!(queue_html.contains("workbench-visible-task"));
}

#[actix_web::test]
async fn workbench_desktop_review_disclosure() {
    let mut app = TestAppBuilder::new()
        .with_user("manager", "pass", "admin")
        .build()
        .await;
    app.app_state.config.write().server_container = None;
    seed_private_pending_item(&app);
    let archive = app.dirs().root.join("desktop-review.zip");
    std::fs::write(&archive, b"inert artifact projection fixture").unwrap();
    {
        let db = app.db.lock();
        db.insert_mod(
            Some(987),
            Some(9870),
            "Pinned prerequisite",
            None,
            "3.0",
            "forge",
            None,
            None,
        )
        .unwrap();
        db.insert_pending_op(&InsertPendingOp {
            origin: "web",
            review_policy: spt_quartermaster::db::queue_review::ReviewPolicy::ReviewRequired,
            action: QueueAction::Install,
            forge_mod_id: Some(58),
            forge_version_id: Some(580),
            mod_name: "Ready for review fixture",
            metadata: Some(
                r#"{"version":"2.1","dependencies":[{"forge_mod_id":987,"version_id":9870}]}"#,
            ),
            queued_by: Some("manager"),
            item_type: "mod",
            forge_addon_id: None,
            archive_path: archive.to_str(),

            source: "forge",
            source_url: None,
        })
        .unwrap();
    }
    app.login_as("manager", "pass").await;
    let response = app.get("/quma/api/queue/content").await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = String::from_utf8(actix_web::test::read_body(response).await.to_vec()).unwrap();
    assert_eq!(body.matches("Apply unavailable").count(), 1);
    assert!(body.contains("No managed server is configured."));
    assert!(!body.contains("action=\"/quma/queue/apply\""));
    assert!(!body.contains("data-review-confirm"));
    assert!(body.contains("Review blocked") && body.contains("Artifact identity unavailable"));
    assert!(body.contains("No staged changes in this scope."));
    let (summary, diagnostics) = body
        .split_once("<details class=\"staged-review-details\">")
        .unwrap();
    assert!(summary.contains("Ready for review fixture") && summary.contains("absent → 2.1"));
    assert!(summary.contains(">Ready for review</span>"));
    assert!(
        summary.contains("Declared prerequisites: ")
            && summary.contains("mod 987 at version ID 9870")
    );
    assert!(!summary.contains("Artifact SHA256") && !summary.contains("Review identity:"));
    assert!(
        diagnostics.contains("Artifact SHA256") && diagnostics.contains("Target version ID: 580")
    );
    assert!(diagnostics.contains("Review identity:"));
}

#[actix_web::test]
async fn workbench_desktop_review_shows_removal_order_before_details() {
    use spt_quartermaster::queue::stage::{removal_preview, stage_lifecycle, RemovalRoot};

    let mut app = TestAppBuilder::new()
        .with_user("manager", "pass", "admin")
        .build()
        .await;
    {
        let db = app.db.lock();
        let root = db
            .insert_mod(
                Some(701),
                Some(7010),
                "Removal root",
                None,
                "1.0",
                "forge",
                None,
                None,
            )
            .unwrap();
        let child = db
            .insert_mod(
                Some(702),
                Some(7020),
                "Dependent mod",
                None,
                "2.0",
                "forge",
                None,
                None,
            )
            .unwrap();
        db.insert_dependency(child, Some(root), Some(701), Some("Removal root"), None)
            .unwrap();
        let root = RemovalRoot::Mod(root);
        let preview = removal_preview(&db, root).unwrap();
        stage_lifecycle(
            &db,
            root,
            QueueAction::Remove,
            Some(&preview.digest),
            "manager",
        )
        .unwrap();
    }
    app.login_as("manager", "pass").await;
    let response = app.get("/quma/api/queue/content").await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = String::from_utf8(actix_web::test::read_body(response).await.to_vec()).unwrap();
    let (summary, details) = body
        .split_once("<details class=\"staged-review-details\">")
        .unwrap();
    let order = summary
        .split_once("aria-label=\"Confirmed removal set\"")
        .unwrap()
        .1
        .split_once("</ol>")
        .unwrap()
        .0;
    assert!(order.find("Dependent mod — 2.0").unwrap() < order.find("Removal root — 1.0").unwrap());
    assert!(!order.contains("ID 702"));
    assert!(details.contains("Dependent mod: mod ID"));
}

#[actix_web::test]
async fn reviewed_queue_get_shows_scopes_and_legacy_blocker() {
    let mut app = TestAppBuilder::new()
        .with_user("manager", "pass", "admin")
        .with_mod(42, "workbench-private-pending-item", "1.0")
        .build()
        .await;
    seed_private_pending_item(&app);
    {
        let db = app.db.lock();
        db.create_role("queue-only", "Queue only", &[Permission::QueueManage])
            .unwrap();
        let user = db.get_user_by_username("manager").unwrap().unwrap();
        db.update_user_role(user.id, "queue-only").unwrap();
        db.conn().execute("INSERT INTO pending_operations (action, mod_name, source, source_url) VALUES ('install', 'unresolved legacy file', 'file', 'https://example.invalid/legacy.zip')", []).unwrap();
        db.conn().execute("INSERT INTO pending_operations (action, forge_mod_id, mod_name, origin, review_policy) VALUES ('install', 500, 'automatic legacy metadata', 'cli', 'cli_automatic')", []).unwrap();
    }

    app.db
        .lock()
        .conn()
        .execute(
            "UPDATE pending_operations SET metadata = '{\"version\":\"2.0\"}'",
            [],
        )
        .unwrap();
    app.login_as("manager", "pass").await;
    let response = app.get("/quma/api/queue/content").await;
    assert_eq!(response.status(), StatusCode::OK);
    let html = String::from_utf8(actix_web::test::read_body(response).await.to_vec()).unwrap();
    for text in [
        "Protected review",
        "Automatic review",
        "review_required",
        "forge",
        "web",
        "1.0",
        "2.0",
        "Artifact identity unavailable",
        "data-review-digest=",
        "legacy",
        "https://example.invalid/legacy.zip",
        "Automatic policy: selected",
        "Review blocked",
    ] {
        assert!(html.contains(text), "missing {text}: {html}");
    }
    assert!(!html.contains("Apply All"));
    assert!(!html.contains("action=\"/quma/queue/apply\""));
    assert_eq!(
        html.matches("No changes in this scope are ready to apply.")
            .count(),
        2
    );
}

#[actix_web::test]
async fn reviewed_queue_old_form_cannot_start_or_consume_batch() {
    let mut app = TestAppBuilder::new()
        .with_user("manager", "pass", "admin")
        .build()
        .await;
    seed_private_pending_item(&app);
    let live = app.dirs().spt_server.join("SPT/user/mods/untouched.txt");
    std::fs::write(&live, b"original").unwrap();
    app.login_as("manager", "pass").await;
    let csrf = app.csrf_token_from("/quma/").await;
    let digest = spt_quartermaster::queue::review::review(
        &app.db.lock(),
        spt_quartermaster::queue::review::ReviewScope::Protected,
    )
    .unwrap()
    .digest;
    let exact = format!("&scope=protected&digest={digest}");
    for extra in ["", "&scope=protected&digest=stale", exact.as_str()] {
        let response = app
            .post_form("/quma/queue/apply", &format!("csrf_token={csrf}{extra}"))
            .await;
        assert_eq!(response.status(), StatusCode::CONFLICT);
        assert_eq!(app.db.lock().list_pending_ops().unwrap().len(), 1);
        assert_eq!(std::fs::read(&live).unwrap(), b"original");
    }
    let response = app.get("/quma/api/tasks/status").await;
    let html = String::from_utf8(actix_web::test::read_body(response).await.to_vec()).unwrap();
    assert!(!html.contains("Applying queue"));
}

#[actix_web::test]
async fn reviewed_queue_web_auto_drain_preserves_protected_closure_and_removals() {
    use spt_quartermaster::db::queue_review::ReviewPolicy;
    use std::io::Write;
    let app = TestAppBuilder::new().build().await;
    let mut protected_archive = None;
    let mut protected_bytes = None;
    {
        let db = app.db.lock();
        legacy_queue::with_preexisting_links(&db, || {
            for (id, name, policy) in [
                (10, "Protected", ReviewPolicy::ReviewRequired),
                (20, "Dependent", ReviewPolicy::CliAutomatic),
                (30, "Control", ReviewPolicy::CliAutomatic),
            ] {
                let archive = app.dirs().root.join(format!("{name}.zip"));
                let mut zip = zip::ZipWriter::new(std::fs::File::create(&archive).unwrap());
                zip.start_file(
                    format!("SPT/user/mods/{name}/package.json"),
                    zip::write::SimpleFileOptions::default(),
                )
                .unwrap();
                zip.write_all(b"fixture payload").unwrap();
                zip.finish().unwrap();
                if id == 10 {
                    protected_bytes = Some(std::fs::read(&archive).unwrap());
                    protected_archive = Some(archive.clone());
                }
                db.insert_pending_op(&InsertPendingOp {
                    action: QueueAction::Install,
                    forge_mod_id: Some(id),
                    forge_version_id: Some(1),
                    mod_name: name,
                    metadata: Some(if id == 10 {
                        r#"{"version":"1","dependencies":[],"queued_for":[20]}"#
                    } else {
                        r#"{"version":"1","dependencies":[]}"#
                    }),
                    queued_by: None,
                    item_type: "mod",
                    forge_addon_id: None,
                    archive_path: archive.to_str(),
                    source: "forge",
                    source_url: None,
                    origin: if id == 10 { "web" } else { "cli" },
                    review_policy: policy,
                })
                .unwrap();
            }
        });
    }
    // Queue first, then expand the installed graph: execution must recheck effects.
    let db = app.db.lock();
    let installed = db
        .insert_mod(Some(40), Some(1), "Keep", None, "1", "forge", None, None)
        .unwrap();
    db.insert_pending_op(&InsertPendingOp {
        action: QueueAction::Remove,
        forge_mod_id: Some(40),
        forge_version_id: None,
        mod_name: "Keep",
        metadata: None,
        queued_by: None,
        item_type: "mod",
        forge_addon_id: None,
        archive_path: None,
        source: "forge",
        source_url: None,
        origin: "cli",
        review_policy: ReviewPolicy::CliAutomatic,
    })
    .unwrap();
    let dependent = db
        .insert_mod(
            Some(10),
            Some(1),
            "Protected installed",
            None,
            "1",
            "forge",
            None,
            None,
        )
        .unwrap();
    db.insert_dependency(dependent, Some(installed), Some(40), None, None)
        .unwrap();
    let safe = db
        .insert_mod(
            Some(50),
            Some(1),
            "Safe removal",
            None,
            "1",
            "forge",
            None,
            None,
        )
        .unwrap();
    db.conn().execute("INSERT INTO pending_operations(action,forge_mod_id,mod_name,origin,review_policy) VALUES ('remove',50,'Safe removal','cli','cli_automatic')", []).unwrap();
    for (id, name) in [
        (installed, "Keep"),
        (dependent, "ProtectedInstalled"),
        (safe, "SafeRemoval"),
    ] {
        let relative = format!("SPT/user/mods/{name}/payload");
        let path = app.dirs().mod_file_path(&relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, b"original payload").unwrap();
        db.insert_file(id, &relative, Some("hash"), Some(16))
            .unwrap();
    }
    let before = db.list_pending_ops().unwrap().remove(0);
    drop(db);
    let guard = spt_quartermaster::server_transition::acquire(app.dirs())
        .await
        .unwrap();
    let error = spt_quartermaster::web::handlers::queue::drain_automatic_under_transition(
        &app.app_state,
        guard,
    )
    .await
    .unwrap_err();
    assert!(error.to_string().contains("protected"));
    let db = app.db.lock();
    assert!(db.get_mod(safe).unwrap().is_none());
    assert!(!app
        .dirs()
        .mod_file_path("SPT/user/mods/SafeRemoval/payload")
        .exists());
    for name in ["Keep", "ProtectedInstalled"] {
        assert_eq!(
            std::fs::read(
                app.dirs()
                    .mod_file_path(&format!("SPT/user/mods/{name}/payload"))
            )
            .unwrap(),
            b"original payload"
        );
    }
    assert!(db.get_mod_by_forge_id(30).unwrap().is_some());
    assert!(db.get_mod_by_forge_id(20).unwrap().is_none());
    assert!(db.get_mod_by_forge_id(10).unwrap().is_some());
    assert!(db.get_mod(installed).unwrap().is_some());
    let remaining = db.list_pending_ops().unwrap();
    assert_eq!(remaining.len(), 3);
    let after = remaining.iter().find(|op| op.id == before.id).unwrap();
    assert_eq!(after.metadata, before.metadata);
    assert_eq!(after.archive_path, before.archive_path);
    assert_eq!(
        std::fs::read(protected_archive.unwrap()).unwrap(),
        protected_bytes.unwrap()
    );
}

#[test]
fn web_queue_dirty_publication_refuses_before_archive_or_dispatch() {
    queue_inspection::inspected(
        "web_queue_dirty_publication_refuses_before_archive_or_dispatch",
        || {
            actix_web::rt::System::new().block_on(async {
                use std::io::Write;

                let mut app = TestAppBuilder::new()
                    .with_user("admin", "pass", "admin")
                    .with_managed_container("stopped")
                    .build()
                    .await;
                app.login_as("admin", "pass").await;
                let archive = app._tmp_dir.path().join("queued.zip");
                let mut zip = zip::ZipWriter::new(std::fs::File::create(&archive).unwrap());
                zip.start_file(
                    "SPT/user/mods/WebQueued/package.json",
                    zip::write::SimpleFileOptions::default(),
                )
                .unwrap();
                zip.write_all(b"web queue payload").unwrap();
                zip.finish().unwrap();
                app.db
                    .lock()
                    .insert_pending_op(&InsertPendingOp {
                        action: QueueAction::Install,
                        forge_mod_id: Some(901),
                        forge_version_id: Some(902),
                        mod_name: "WebQueued",
                        metadata: Some(r#"{"version":"1.0","dependencies":[]}"#),
                        queued_by: None,
                        item_type: "mod",
                        forge_addon_id: None,
                        archive_path: Some(archive.to_str().unwrap()),
                        origin: "web",
                        review_policy: spt_quartermaster::db::queue_review::ReviewPolicy::ReviewRequired,
                        source: "forge",
                        source_url: None,
                    })
                    .unwrap();
                let guard =
                    spt_quartermaster::server_transition::TransitionGuard::try_acquire(app.dirs()).unwrap();
                app.db
                    .lock()
                    .conn()
                    .execute(
                        "UPDATE headless_publication SET active_id = 'web-queue-dirty', active_kind = 'source' WHERE id = 1",
                        [],
                    )
                    .unwrap();
                drop(guard);

                let csrf = app.csrf_token_from("/quma/").await;
                let digest = spt_quartermaster::queue::review::review(
                    &app.db.lock(),
                    spt_quartermaster::queue::review::ReviewScope::Protected,
                )
                .unwrap()
                .digest;
                let response = app
                    .post_form(
                        "/quma/queue/apply",
                        &format!("csrf_token={csrf}&scope=protected&digest={digest}"),
                    )
                    .await;
                assert_eq!(response.status(), StatusCode::CONFLICT);
                let body = String::from_utf8(actix_web::test::read_body(response).await.to_vec()).unwrap();
                assert!(body.contains("active publication"), "{body}");
                assert!(app.app_state.tasks.task_views().is_empty());
                assert_eq!(app.db.lock().list_pending_ops().unwrap().len(), 1);
                assert!(archive.exists(), "failed preflight must preserve archive");
                assert!(app.db.lock().get_mod_by_forge_id(901).unwrap().is_none());
            });
        },
    );
}

#[actix_web::test]
async fn apply_queue_requires_capability() {
    let mut app = TestAppBuilder::new()
        .with_user("player", "pass", "player")
        .build()
        .await;

    app.login_as("player", "pass").await;
    let csrf = app.csrf_token_from("/quma/").await;

    let resp = app
        .post_form("/quma/queue/apply", &format!("csrf_token={}", csrf))
        .await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
}
