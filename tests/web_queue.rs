mod common;

use actix_web::http::StatusCode;
use common::TestAppBuilder;

#[actix_web::test]
async fn empty_web_queue_ignores_busy_transition_and_consumers_without_starting_task() {
    use spt_quartermaster::{
        headless::exclusions::PolicyOperationGuard, server_transition::TransitionGuard,
    };
    let mut app = TestAppBuilder::new()
        .with_user("admin", "pass", "admin")
        .with_nested_layout()
        .build()
        .await;
    app.login_as("admin", "pass").await;
    let csrf = app.csrf_token_from("/quma/").await;
    let footprint = app.dirs().headless_runtime(1).join("live-sentinel");
    std::fs::create_dir_all(footprint.parent().unwrap()).unwrap();
    std::fs::write(&footprint, b"live bytes").unwrap();
    let _transition = TransitionGuard::try_acquire(app.dirs()).unwrap();
    let _client = PolicyOperationGuard::acquire(app.dirs(), 1).unwrap();

    let response = app
        .post_form("/quma/queue/apply", &format!("csrf_token={csrf}"))
        .await;

    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert!(
        app.app_state.tasks.task_views().is_empty(),
        "empty queue must return before transition ownership or a failing application task"
    );
    assert_eq!(std::fs::read(footprint).unwrap(), b"live bytes");
    assert!(app.db.lock().list_pending_ops().unwrap().is_empty());
    assert!(app.db.lock().list_pending_updates().unwrap().is_empty());
}

#[actix_web::test]
async fn busy_web_queue_retains_archive_metadata_pending_marker_and_inventory() {
    use spt_quartermaster::{
        db::users::{InsertPendingOp, QueueAction},
        headless::exclusions::PolicyOperationGuard,
        server_transition::TransitionGuard,
    };
    use std::time::Duration;
    for client_busy in [false, true] {
        let mut app = TestAppBuilder::new()
            .with_user("admin", "pass", "admin")
            .with_mod(800, "Queued", "1")
            .with_nested_layout()
            .build()
            .await;
        app.login_as("admin", "pass").await;
        let csrf = app.csrf_token_from("/quma/").await;
        let id = app.db.lock().get_mod_by_forge_id(800).unwrap().unwrap().id;
        let relative = "BepInEx/plugins/Queued.dll";
        let shared = app.dirs().mod_overlay().join(relative);
        std::fs::create_dir_all(shared.parent().unwrap()).unwrap();
        std::fs::write(&shared, b"current bytes").unwrap();
        std::fs::create_dir_all(app.dirs().queue_dir()).unwrap();
        let archive = app.dirs().queue_dir().join("download.zip");
        std::fs::write(&archive, b"staged archive").unwrap();
        let metadata = r#"{"version":"2","queued_for":[42]}"#;
        let op = {
            let db = app.db.lock();
            db.insert_file(id, relative, Some("current-hash"), Some(13))
                .unwrap();
            db.insert_pending_update(id, 2, "2", "[]", "[]").unwrap();
            db.insert_pending_op(&InsertPendingOp {
                action: QueueAction::Update,
                forge_mod_id: Some(800),
                forge_version_id: Some(2),
                mod_name: "Queued",
                metadata: Some(metadata),
                queued_by: Some("admin"),
                item_type: "mod",
                forge_addon_id: None,
                archive_path: Some(archive.to_str().unwrap()),
                source: "forge",
                source_url: None,
            })
            .unwrap()
        };
        let _transition = if client_busy {
            None
        } else {
            Some(TransitionGuard::try_acquire(app.dirs()).unwrap())
        };
        let _client = if client_busy {
            Some(PolicyOperationGuard::acquire(app.dirs(), 1).unwrap())
        } else {
            None
        };

        let response = app
            .post_form("/quma/queue/apply", &format!("csrf_token={csrf}"))
            .await;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        tokio::time::timeout(Duration::from_secs(5), async {
            while app.app_state.tasks.has_active() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("busy queue application did not report refusal");

        let tasks = app.app_state.tasks.task_views();
        assert_eq!(tasks.len(), 1);
        assert!(tasks[0].message.contains("busy"), "{}", tasks[0].message);
        assert_eq!(std::fs::read(&archive).unwrap(), b"staged archive");
        assert_eq!(std::fs::read(shared).unwrap(), b"current bytes");
        let db = app.db.lock();
        let pending = db.list_pending_ops().unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].id, op);
        assert_eq!(pending[0].metadata.as_deref(), Some(metadata));
        assert_eq!(pending[0].archive_path.as_deref(), archive.to_str());
        assert_eq!(db.list_pending_updates().unwrap().len(), 1);
        let files = db.get_files_for_mod(id).unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].file_path, relative);
        assert_eq!(files[0].file_hash.as_deref(), Some("current-hash"));
        assert_eq!(db.get_mod(id).unwrap().unwrap().version, "1");
    }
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
