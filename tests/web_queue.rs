mod common;

use actix_web::http::StatusCode;
use common::TestAppBuilder;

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
async fn web_queue_dirty_publication_refuses_before_archive_or_dispatch() {
    use spt_quartermaster::db::users::{InsertPendingOp, QueueAction};
    use std::io::Write;

    let mut app = TestAppBuilder::new()
        .with_user("admin", "pass", "admin")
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
            metadata: None,
            queued_by: None,
            item_type: "mod",
            forge_addon_id: None,
            archive_path: Some(archive.to_str().unwrap()),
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
    let response = app
        .post_form("/quma/queue/apply", &format!("csrf_token={csrf}"))
        .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);

    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let tasks = app.app_state.tasks.task_views();
            if let Some(failed) = tasks.iter().find(|task| !task.is_running) {
                assert!(
                    failed.message.contains("active publication"),
                    "{}",
                    failed.message
                );
                assert_eq!(app.db.lock().list_pending_ops().unwrap().len(), 1);
                assert!(archive.exists(), "failed preflight must preserve archive");
                assert!(app.db.lock().get_mod_by_forge_id(901).unwrap().is_none());
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("queue task did not reach a terminal state");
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
