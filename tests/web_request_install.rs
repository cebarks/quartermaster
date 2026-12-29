mod common;
#[path = "common/queue_inspection.rs"]
mod queue_inspection;

use actix_web::{http::StatusCode, test::read_body};
use common::{TestApp, TestAppBuilder};
use spt_quartermaster::{
    db::{queue_review::ReviewPolicy, requests::RequestStatus, Database},
    queue::review::{review, ReviewScope},
    server_transition::TransitionGuard,
};
use std::{io::Write, sync::mpsc, time::Duration};
use tokio::sync::oneshot;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn package(name: &str) -> String {
    format!(r#"{{"name":"{name}","version":"1.0.0"}}"#)
}

fn forge_archive(name: &str) -> Vec<u8> {
    let mut bytes = std::io::Cursor::new(Vec::new());
    let mut zip = zip::ZipWriter::new(&mut bytes);
    zip.start_file(
        format!("SPT/user/mods/{name}/package.json"),
        zip::write::SimpleFileOptions::default(),
    )
    .unwrap();
    zip.write_all(package(name).as_bytes()).unwrap();
    zip.finish().unwrap();
    bytes.into_inner()
}

async fn mock_forge() -> MockServer {
    let server = MockServer::start().await;
    let archive_url = format!("{}/archive.zip", server.uri());
    let dependency_url = format!("{}/dependency.zip", server.uri());
    Mock::given(method("GET"))
        .and(path("/mod/791/versions"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"data":[
                {"id":993,"version":"2.0.0","link":format!("{}/newer.zip", server.uri())},
                {"id":991,"version":"1.0.0","link":archive_url}
            ]})),
        )
        .mount(&server)
        .await;
    for (id, name, slug) in [
        (791, "BatchMod", "batch-mod"),
        (792, "BatchDependency", "batch-dependency"),
    ] {
        Mock::given(method("GET"))
            .and(path(format!("/mod/{id}")))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"data":{"id":id,"name":name,"slug":slug}})),
            )
            .mount(&server)
            .await;
    }
    Mock::given(method("GET"))
        .and(path("/mods/dependencies"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"data":{"791:1.0.0":[{"id":792,"name":"BatchDependency","slug":"batch-dependency","guid":null,"conflict":false,"latest_compatible_version":{"id":992,"version":"1.0.0","link":dependency_url},"dependencies":[]}]}})))
        .mount(&server).await;
    Mock::given(method("GET"))
        .and(path("/mod/792/versions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(
            serde_json::json!({"data":[{"id":992,"version":"1.0.0","link":dependency_url}]}),
        ))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/archive.zip"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(forge_archive("BatchMod")))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/dependency.zip"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(forge_archive("BatchDependency")))
        .mount(&server)
        .await;
    server
}

async fn fixture(server: MockServer) -> TestApp {
    let mut app = TestAppBuilder::new()
        .with_user("admin", "password", "admin")
        .with_managed_container("stopped")
        .with_mock_server(server)
        .build()
        .await;
    std::fs::write(
        app.dirs().spt_server.join("SPT/SPT.Server.deps.json"),
        r#"{"libraries":{"SPT.Server/3.10.0-RELEASE":"1.0.0"}}"#,
    )
    .unwrap();
    app.login_as("admin", "password").await;
    app
}

fn approved_request(app: &TestApp) -> i64 {
    let db = app.db.lock();
    let id = db
        .create_mod_request(1, 791, "BatchMod", Some("batch-mod"), None, "unknown", None)
        .unwrap();
    assert!(db
        .transition_request_status(
            id,
            &[RequestStatus::Pending],
            RequestStatus::Approved,
            Some(1),
            Some("approved"),
        )
        .unwrap());
    db.conn()
        .execute(
            "UPDATE mod_requests SET target_version_id=991,target_version='1.0.0' WHERE id=?1",
            [id],
        )
        .unwrap();
    id
}

fn assert_no_runtime_effects(app: &TestApp) {
    let db = app.db.lock();
    assert!(db.list_mods().unwrap().is_empty());
    for statement in [
        "SELECT COUNT(*) FROM installed_files",
        "SELECT COUNT(*) FROM mod_dependencies",
    ] {
        assert_eq!(
            db.conn()
                .query_row(statement, [], |r| r.get::<_, i64>(0))
                .unwrap(),
            0
        );
    }
    for name in ["BatchMod", "BatchDependency"] {
        assert!(!app.dirs().server_mods_dir().unwrap().join(name).exists());
        assert!(!app
            .dirs()
            .mod_overlay()
            .join("SPT/user/mods")
            .join(name)
            .exists());
    }
}

fn assert_protected_batch(app: &TestApp) {
    assert_no_runtime_effects(app);
    let db = app.db.lock();
    let mut rows = db
        .list_pending_ops()
        .unwrap()
        .into_iter()
        .map(|op| {
            assert_eq!(op.review_policy, ReviewPolicy::ReviewRequired);
            (op.forge_mod_id, op.forge_version_id)
        })
        .collect::<Vec<_>>();
    rows.sort_unstable();
    assert_eq!(rows, [(Some(791), Some(991)), (Some(792), Some(992))]);
}

async fn apply_reviewed_batch(app: &mut TestApp) {
    let digest = review(&app.db.lock(), ReviewScope::Protected)
        .unwrap()
        .digest;
    let csrf = app.csrf_token_from("/quma/api/queue/content").await;
    let response = app
        .post_form(
            "/quma/queue/apply",
            &format!("csrf_token={csrf}&scope=protected&digest={digest}"),
        )
        .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        response.headers().get("Location").unwrap(),
        "/quma/mods?tab=staged"
    );
    assert!(app.db.lock().list_pending_ops().unwrap().is_empty());
}

fn assert_parent_dependency_edge(app: &TestApp) {
    let db = app.db.lock();
    for (forge_id, version_id, name) in [(791, 991, "BatchMod"), (792, 992, "BatchDependency")] {
        let installed = db.get_mod_by_forge_id(forge_id).unwrap().unwrap();
        assert_eq!(installed.forge_version_id, Some(version_id));
        assert_eq!(installed.version, "1.0.0");
        assert_eq!(
            std::fs::read_to_string(
                app.dirs()
                    .mod_overlay()
                    .join(format!("SPT/user/mods/{name}/package.json"))
            )
            .unwrap(),
            package(name),
        );
    }
    let edge_count: i64 = db.conn().query_row(
        "SELECT COUNT(*) FROM mod_dependencies d JOIN installed_mods p ON p.id=d.mod_id JOIN installed_mods c ON c.id=d.depends_on_mod_id WHERE p.forge_mod_id=791 AND c.forge_mod_id=792",
        [], |row| row.get(0)).unwrap();
    assert_eq!(edge_count, 1, "dependency edge was not persisted");
}

#[test]
fn staged_forge_install_applies_parent_dependency_and_edge() {
    queue_inspection::inspected(
        "staged_forge_install_applies_parent_dependency_and_edge",
        || {
            actix_web::rt::System::new().block_on(async {
                let mut app = fixture(mock_forge().await).await;
                let csrf = app.csrf_token_from("/quma/mods").await;
                let response = app
                    .post_form(
                        "/quma/mods/install",
                        &format!("csrf_token={csrf}&mod_ref=791&version_id=991"),
                    )
                    .await;
                assert_eq!(response.status(), StatusCode::SEE_OTHER);
                assert_protected_batch(&app);
                apply_reviewed_batch(&mut app).await;
                assert_parent_dependency_edge(&app);
            });
        },
    );
}

async fn pause_parent_archive(server: &MockServer) -> (oneshot::Receiver<()>, mpsc::Sender<()>) {
    let (started, downloading) = oneshot::channel();
    let started = std::sync::Mutex::new(Some(started));
    let (resume, released) = mpsc::channel();
    let released = std::sync::Mutex::new(released);
    Mock::given(method("GET"))
        .and(path("/archive.zip"))
        .respond_with(move |_: &wiremock::Request| {
            started.lock().unwrap().take().unwrap().send(()).unwrap();
            released
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(15))
                .unwrap();
            ResponseTemplate::new(200).set_body_bytes(forge_archive("BatchMod"))
        })
        .with_priority(1)
        .expect(1)
        .mount(server)
        .await;
    (downloading, resume)
}

#[actix_web::test]
async fn rejecting_approved_request_during_download_prevents_batch_effects() {
    let server = mock_forge().await;
    let (downloading, resume) = pause_parent_archive(&server).await;
    let mut app = fixture(server).await;
    let id = approved_request(&app);
    let csrf = app.csrf_token_from("/quma/mods").await;

    // Separate authenticated browser sessions, same application and decision state.
    let mut resolver = TestAppBuilder::new().build().await;
    resolver.app_state = app.app_state.clone();
    resolver.session_key = app.session_key.clone();
    resolver.login_as("admin", "password").await;
    let resolver_csrf = resolver.csrf_token_from("/quma/mods").await;
    let stage_url = format!("/quma/api/requests/{id}/install");
    let stage_form = format!("csrf_token={csrf}");
    let (staged, rejected) = tokio::join!(app.post_form_hx(&stage_url, &stage_form), async {
        tokio::time::timeout(Duration::from_secs(15), downloading)
            .await
            .unwrap()
            .unwrap();
        let rejected = resolver
            .post_form(
                &format!("/quma/api/requests/{id}/resolve"),
                &format!("csrf_token={resolver_csrf}&action=reject"),
            )
            .await;
        resume.send(()).unwrap();
        rejected
    });
    assert_eq!(rejected.status(), StatusCode::SEE_OTHER);
    assert_eq!(staged.status(), StatusCode::OK);
    let html = String::from_utf8(read_body(staged).await.to_vec()).unwrap();
    assert!(
        html.contains("conflicting work or a changed request prevents admission"),
        "{html}"
    );
    assert_no_runtime_effects(&app);
    assert!(std::fs::read_dir(app.dirs().queue_dir())
        .unwrap()
        .all(|entry| entry.unwrap().file_type().unwrap().is_dir()));
    let db = app.db.lock();
    let request = db.get_mod_request(id).unwrap().unwrap();
    assert_eq!(request.status, "rejected");
    assert_eq!(request.target_version_id, Some(991));
    assert_eq!(request.target_version.as_deref(), Some("1.0.0"));
    assert!(
        !request.stage_failed,
        "stale staging must not rewrite the rejected decision"
    );
    assert!(db.list_pending_ops().unwrap().is_empty());
    assert_eq!(
        db.conn()
            .query_row(
                "SELECT COUNT(*) FROM request_queue_links WHERE request_id=?1",
                [id],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
        0
    );
    let history = db.get_request_status_log(id).unwrap();
    assert_eq!(history.len(), 2);
    assert!(history
        .iter()
        .any(|e| e.from_status == "approved" && e.to_status == "rejected"));
}

#[actix_web::test]
async fn cancelling_request_stage_retains_transition_through_admission_writer() {
    let server = mock_forge().await;
    let (downloading, resume) = pause_parent_archive(&server).await;
    let mut app = fixture(server).await;
    let id = approved_request(&app);
    let csrf = app.csrf_token_from("/quma/mods").await;
    let dirs = app.dirs().clone();
    let db = app.db.clone();
    let app = std::rc::Rc::new(tokio::sync::Mutex::new(app));
    let stage_app = app.clone();
    let stage = actix_web::rt::spawn(async move {
        stage_app
            .lock()
            .await
            .post_form_hx(
                &format!("/quma/api/requests/{id}/install"),
                &format!("csrf_token={csrf}"),
            )
            .await
    });
    tokio::time::timeout(Duration::from_secs(15), downloading)
        .await
        .unwrap()
        .unwrap();
    let abort = stage.abort_handle();

    // Arm the SQLite writer at the paused final archive, after the preliminary
    // request read and before guarded admission can begin. Use another thread
    // because the admission transaction itself makes a synchronous SQLite call.
    let witness = std::thread::spawn(move || {
        let writer = Database::open(&dirs.db_path()).unwrap();
        writer.conn().execute_batch("BEGIN IMMEDIATE").unwrap();
        resume.send(()).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while db.try_lock().is_some() {
            assert!(
                std::time::Instant::now() < deadline,
                "admission did not reach the blocked SQLite writer"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(
            !abort.is_finished(),
            "stage completed with its writer still blocked"
        );
        abort.abort();
        let error = TransitionGuard::try_acquire(&dirs).unwrap_err();
        assert!(
            error.to_string().contains("server operation busy"),
            "{error:#}"
        );
        writer.conn().execute_batch("ROLLBACK").unwrap();
    });
    let _ = stage.await;
    witness.join().unwrap();
    let app = app.lock().await;
    assert!(TransitionGuard::try_acquire(app.dirs()).is_ok());
    assert_protected_batch(&app);
    let history = app.db.lock().get_request_status_log(id).unwrap();
    assert_eq!(history.len(), 2);
    assert!(history
        .iter()
        .any(|entry| entry.from_status == "approved" && entry.to_status == "queued"));
}

#[test]
fn staged_approved_request_applies_dependency_edge_and_one_installed_transition() {
    queue_inspection::inspected(
        "staged_approved_request_applies_dependency_edge_and_one_installed_transition",
        || {
            actix_web::rt::System::new().block_on(async {
                let mut app = fixture(mock_forge().await).await;
                let id = approved_request(&app);
                let csrf = app.csrf_token_from("/quma/mods").await;
                let response = app
                    .post_form(
                        &format!("/quma/api/requests/{id}/install"),
                        &format!("csrf_token={csrf}"),
                    )
                    .await;
                assert_eq!(response.status(), StatusCode::SEE_OTHER);
                assert_protected_batch(&app);
                assert_eq!(
                    app.db.lock().get_mod_request(id).unwrap().unwrap().status,
                    "queued"
                );
                apply_reviewed_batch(&mut app).await;
                assert_parent_dependency_edge(&app);
                let db = app.db.lock();
                let request = db.get_mod_request(id).unwrap().unwrap();
                assert_eq!(request.status, "installed");
                assert_eq!(request.target_version_id, Some(991));
                let history = db.get_request_status_log(id).unwrap();
                let installed = history
                    .iter()
                    .filter(|entry| entry.to_status == "installed")
                    .collect::<Vec<_>>();
                assert_eq!(installed.len(), 1);
                assert_eq!(installed[0].from_status, "queued");
            });
        },
    );
}
