mod common;

use actix_web::http::StatusCode;
use common::TestAppBuilder;
use spt_quartermaster::db::rbac::Permission;
use spt_quartermaster::db::users::{InsertPendingOp, QueueAction};

fn seed_private_pending_item(app: &common::TestApp) {
    app.db
        .lock()
        .insert_pending_op(&InsertPendingOp {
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
