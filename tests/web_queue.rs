mod common;

use actix_web::http::StatusCode;
use common::TestAppBuilder;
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
