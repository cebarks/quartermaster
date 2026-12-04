mod common;
#[path = "common/queue_inspection.rs"]
mod queue_inspection;
use actix_web::http::StatusCode;
use common::TestAppBuilder;
use spt_quartermaster::{
    db::{
        queue_review::ReviewPolicy,
        rbac::Permission,
        users::{InsertPendingOp, QueueAction},
    },
    queue::review::{review, ReviewScope},
};
use std::io::Write;

fn stage(app: &common::TestApp) -> (i64, String) {
    let path = app.dirs().root.join("update.zip");
    let mut zip = zip::ZipWriter::new(std::fs::File::create(&path).unwrap());
    zip.start_file(
        "SPT/user/mods/fixture/payload",
        zip::write::SimpleFileOptions::default(),
    )
    .unwrap();
    zip.write_all(b"pinned update bytes").unwrap();
    zip.finish().unwrap();
    let db = app.db.lock();
    let id = db
        .insert_pending_op(&InsertPendingOp {
            action: QueueAction::Update,
            forge_mod_id: Some(42),
            forge_version_id: Some(43),
            mod_name: "private reviewed fixture",
            metadata: Some(r#"{"version":"2.0","dependencies":[]}"#),
            queued_by: None,
            item_type: "mod",
            forge_addon_id: None,
            archive_path: path.to_str(),
            source: "forge",
            source_url: None,
            origin: "web",
            review_policy: ReviewPolicy::ReviewRequired,
        })
        .unwrap();
    (id, review(&db, ReviewScope::Protected).unwrap().digest)
}

#[test]
fn reviewed_queue_web_rejects_unverified_stop() {
    queue_inspection::inspected("reviewed_queue_web_rejects_unverified_stop", || {
        actix_web::rt::System::new().block_on(async {
            for state in ["running", "unknown", "failed"] {
                let mut app = TestAppBuilder::new()
                    .with_user("manager", "pass", "admin")
                    .with_mod(42, "private reviewed fixture", "1.0")
                    .with_managed_container(state)
                    .build()
                    .await;
                let (_, digest) = stage(&app);
                app.login_as("manager", "pass").await;
                let csrf = app.csrf_token_from("/quma/api/queue/content").await;
                let response = app
                    .post_form(
                        "/quma/queue/apply",
                        &format!("csrf_token={csrf}&scope=protected&digest={digest}"),
                    )
                    .await;
                assert_eq!(response.status(), StatusCode::CONFLICT);
                assert_eq!(
                    app.db
                        .lock()
                        .get_mod_by_forge_id(42)
                        .unwrap()
                        .unwrap()
                        .version,
                    "1.0"
                );
                assert_eq!(app.db.lock().list_pending_ops().unwrap().len(), 1);
                assert!(!app
                    .dirs()
                    .mod_overlay()
                    .join("SPT/user/mods/fixture/payload")
                    .exists());
                let response = app.get("/quma/api/queue/content").await;
                let html =
                    String::from_utf8(actix_web::test::read_body(response).await.to_vec()).unwrap();
                assert!(
                    html.contains("managed-stop preparation failed"),
                    "durable failure missing: {html}"
                );
            }
        });
    });
}

#[actix_web::test]
async fn reviewed_queue_web_player_post_has_no_private_details() {
    let mut app = TestAppBuilder::new()
        .with_user("player", "pass", "player")
        .with_mod(42, "private reviewed fixture", "1.0")
        .build()
        .await;
    let (_, digest) = stage(&app);
    app.login_as("player", "pass").await;
    let csrf = app.csrf_token_from("/quma/").await;
    let response = app
        .post_form(
            "/quma/queue/apply",
            &format!("csrf_token={csrf}&scope=protected&digest={digest}"),
        )
        .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let body = String::from_utf8(actix_web::test::read_body(response).await.to_vec()).unwrap();
    assert!(!body.contains("private reviewed fixture"));
    assert!(!body.contains(&digest));
    assert_eq!(app.db.lock().list_pending_ops().unwrap().len(), 1);
}

#[test]
fn reviewed_queue_web_lifecycle_isolates_protected_work() {
    queue_inspection::inspected(
        "reviewed_queue_web_lifecycle_isolates_protected_work",
        || {
            actix_web::rt::System::new().block_on(async {
                for container in ["lifecycle-stopped", "lifecycle-failed"] {
                    let mut app = TestAppBuilder::new()
                        .with_user("manager", "pass", "admin")
                        .with_mod(42, "private reviewed fixture", "1.0")
                        .with_managed_container(container)
                        .build()
                        .await;
                    app.enable_auto_drain();
                    let (protected, _) = stage(&app);
                    let path = app.dirs().root.join("automatic.zip");
                    let mut zip = zip::ZipWriter::new(std::fs::File::create(&path).unwrap());
                    zip.start_file(
                        "SPT/user/mods/automatic/payload",
                        zip::write::SimpleFileOptions::default(),
                    )
                    .unwrap();
                    zip.write_all(b"automatic payload").unwrap();
                    zip.finish().unwrap();
                    app.db
                        .lock()
                        .insert_pending_op(&InsertPendingOp {
                            action: QueueAction::Install,
                            forge_mod_id: Some(200),
                            forge_version_id: Some(201),
                            mod_name: "automatic fixture",
                            metadata: Some(r#"{"version":"2","dependencies":[]}"#),
                            queued_by: None,
                            item_type: "mod",
                            forge_addon_id: None,
                            archive_path: path.to_str(),
                            source: "forge",
                            source_url: None,
                            origin: "cli",
                            review_policy: ReviewPolicy::CliAutomatic,
                        })
                        .unwrap();
                    app.login_as("manager", "pass").await;
                    let csrf = app.csrf_token_from("/quma/").await;
                    assert_eq!(
                        app.post_form("/quma/server/restart", &format!("csrf_token={csrf}"))
                            .await
                            .status(),
                        StatusCode::SEE_OTHER
                    );
                    assert!(app
                        .db
                        .lock()
                        .list_pending_ops()
                        .unwrap()
                        .iter()
                        .any(|op| op.id == protected));
                    assert_eq!(
                        app.db
                            .lock()
                            .get_mod_by_forge_id(42)
                            .unwrap()
                            .unwrap()
                            .version,
                        "1.0"
                    );
                    let success = container == "lifecycle-stopped";
                    assert_eq!(
                        app.db.lock().get_mod_by_forge_id(200).unwrap().is_some(),
                        success
                    );
                    let payload = app
                        .dirs()
                        .mod_overlay()
                        .join("SPT/user/mods/automatic/payload");
                    if success {
                        assert_eq!(std::fs::read(payload).unwrap(), b"automatic payload");
                    } else {
                        assert!(!payload.exists());
                    }
                    let log = std::fs::read_to_string(
                        std::env::var("QUMA_OPERATOR_REQUEST_LOG").unwrap(),
                    )
                    .unwrap();
                    assert_eq!(
                        log.lines()
                            .any(|line| line.contains(container) && line.contains("/start ")),
                        success
                    );
                }
            });
        },
    );
}

#[actix_web::test]
async fn reviewed_queue_unstage_claim_is_conflict() {
    let mut app = TestAppBuilder::new()
        .with_user("manager", "pass", "admin")
        .with_mod(42, "private reviewed fixture", "1.0")
        .build()
        .await;
    let (row, digest) = stage(&app);
    let archive = app.dirs().root.join("update.zip");
    let bytes = std::fs::read(&archive).unwrap();
    {
        let db = app.db.lock();
        let batch = review(&db, ReviewScope::Protected).unwrap();
        db.conn()
            .execute(
                "INSERT INTO queue_attempts(scope,digest) VALUES ('protected',?1)",
                [&digest],
            )
            .unwrap();
        let attempt = db.conn().last_insert_rowid();
        db.conn().execute("INSERT INTO queue_claims(attempt_id,row_id,ordinal,subject_key,archive_path,frozen,required_rows,status) VALUES (?1,?2,0,?3,?4,?5,'[]','claimed')",
            rusqlite::params![attempt,row,batch.items[0].subject_key,archive.to_str().unwrap(),serde_json::to_string(&batch.items[0]).unwrap()]).unwrap();
    }
    app.login_as("manager", "pass").await;
    let csrf = app.csrf_token_from("/quma/").await;
    let response = app
        .post_form(
            &format!("/quma/queue/{row}/cancel"),
            &format!("csrf_token={csrf}"),
        )
        .await;
    assert_eq!(response.status(), StatusCode::CONFLICT);
    assert_eq!(std::fs::read(archive).unwrap(), bytes);
    assert_eq!(app.db.lock().list_pending_ops().unwrap().len(), 1);
}

#[test]
fn reviewed_queue_web_confirmation() {
    queue_inspection::inspected("reviewed_queue_web_confirmation", || {
        actix_web::rt::System::new().block_on(async {
            for htmx in [false, true] {
                let mut app = TestAppBuilder::new()
                    .with_user("manager", "pass", "admin")
                    .with_mod(42, "private reviewed fixture", "1.0")
                    .with_managed_container("stopped")
                    .build()
                    .await;
                {
                    let db = app.db.lock();
                    db.create_role("queue-only", "Queue only", &[Permission::QueueManage])
                        .unwrap();
                    let user = db.get_user_by_username("manager").unwrap().unwrap();
                    db.update_user_role(user.id, "queue-only").unwrap();
                }
                let (_id, digest) = stage(&app);
                app.login_as("manager", "pass").await;
                let csrf = app.csrf_token_from("/quma/api/queue/content").await;
                let response = app.get("/quma/api/queue/content").await;
                let html =
                    String::from_utf8(actix_web::test::read_body(response).await.to_vec()).unwrap();
                assert!(
                    html.contains("name=\"digest\""),
                    "no real confirmation form: {html}"
                );
                for data in [
                    format!("scope=protected&digest={digest}"),
                    format!("csrf_token=bad&scope=protected&digest={digest}"),
                ] {
                    assert_eq!(
                        app.post_form("/quma/queue/apply", &data).await.status(),
                        StatusCode::FORBIDDEN
                    );
                }
                for data in [
                    format!("csrf_token={csrf}"),
                    format!("csrf_token={csrf}&scope=bad&digest={digest}"),
                    format!("csrf_token={csrf}&scope=protected&digest=stale"),
                ] {
                    assert_eq!(
                        app.post_form("/quma/queue/apply", &data).await.status(),
                        StatusCode::CONFLICT
                    );
                }
                let form = format!("csrf_token={csrf}&scope=protected&digest={digest}");
                let guard = spt_quartermaster::server_transition::acquire(app.dirs())
                    .await
                    .unwrap();
                assert_eq!(
                    app.post_form("/quma/queue/apply", &form).await.status(),
                    StatusCode::CONFLICT
                );
                drop(guard);
                assert_eq!(
                    app.db
                        .lock()
                        .get_mod_by_forge_id(42)
                        .unwrap()
                        .unwrap()
                        .version,
                    "1.0"
                );
                let response = if htmx {
                    app.send_authenticated(
                        actix_web::test::TestRequest::post()
                            .uri("/quma/queue/apply")
                            .insert_header(("HX-Request", "true"))
                            .insert_header(("content-type", "application/x-www-form-urlencoded"))
                            .set_payload(form.clone()),
                    )
                    .await
                } else {
                    app.post_form("/quma/queue/apply", &form).await
                };
                assert_eq!(
                    response.status(),
                    if htmx {
                        StatusCode::OK
                    } else {
                        StatusCode::SEE_OTHER
                    }
                );
                if htmx {
                    assert_eq!(
                        response.headers().get("HX-Redirect").unwrap(),
                        "/quma/mods#queue"
                    );
                }
                assert_eq!(
                    app.db
                        .lock()
                        .get_mod_by_forge_id(42)
                        .unwrap()
                        .unwrap()
                        .version,
                    "2.0"
                );
                assert!(app.db.lock().list_pending_ops().unwrap().is_empty());
                assert_eq!(
                    std::fs::read(
                        app.dirs()
                            .mod_overlay()
                            .join("SPT/user/mods/fixture/payload")
                    )
                    .unwrap(),
                    b"pinned update bytes"
                );
                assert_eq!(
                    app.post_form("/quma/queue/apply", &form).await.status(),
                    StatusCode::CONFLICT
                );
                let tasks = app.get("/quma/api/tasks/status").await;
                let tasks =
                    String::from_utf8(actix_web::test::read_body(tasks).await.to_vec()).unwrap();
                assert!(
                    tasks.contains("private reviewed fixture"),
                    "successful execution must retain manager-visible task progress: {tasks}"
                );
                let refresh = app.get("/quma/api/queue/content").await;
                let html =
                    String::from_utf8(actix_web::test::read_body(refresh).await.to_vec()).unwrap();
                assert!(
                    html.contains("applied") && html.contains("private reviewed fixture"),
                    "durable result missing: {html}"
                );
            }
        });
    });
}
