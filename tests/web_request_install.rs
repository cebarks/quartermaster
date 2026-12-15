mod common;

use actix_web::http::StatusCode;
use common::TestAppBuilder;
use std::io::Write;
use std::sync::Arc;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn forge_archive(name: &str) -> Vec<u8> {
    let mut bytes = std::io::Cursor::new(Vec::new());
    let mut zip = zip::ZipWriter::new(&mut bytes);
    zip.start_file(
        format!("SPT/user/mods/{name}/package.json"),
        zip::write::SimpleFileOptions::default(),
    )
    .unwrap();
    zip.write_all(format!(r#"{{"name":"{name}","version":"1.0.0"}}"#).as_bytes())
        .unwrap();
    zip.finish().unwrap();
    bytes.into_inner()
}

async fn mock_forge() -> MockServer {
    let server = MockServer::start().await;
    let archive_url = format!("{}/archive.zip", server.uri());
    let dependency_url = format!("{}/dependency.zip", server.uri());
    Mock::given(method("GET"))
        .and(path("/mod/791/versions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(
            serde_json::json!({"data":[{"id":991,"version":"1.0.0","link":archive_url}]}),
        ))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/mod/791"))
        .respond_with(ResponseTemplate::new(200).set_body_json(
            serde_json::json!({"data":{"id":791,"name":"BatchMod","slug":"batch-mod"}}),
        ))
        .mount(&server)
        .await;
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

fn install_spt_fixture(app: &common::TestApp) {
    std::fs::write(
        app.dirs().spt_server.join("SPT/SPT.Server.deps.json"),
        r#"{"libraries":{"SPT.Server/3.10.0-RELEASE":"1.0.0"}}"#,
    )
    .unwrap();
}

async fn wait_until(app: &common::TestApp, mut predicate: impl FnMut() -> bool) {
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        loop {
            if predicate() {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("install task did not finish");
}

fn assert_parent_dependency_edge(app: &common::TestApp) {
    let db = app.db.lock();
    assert!(db.get_mod_by_forge_id(791).unwrap().is_some());
    assert!(db.get_mod_by_forge_id(792).unwrap().is_some());
    let edge_count: i64 = db.conn().query_row(
        "SELECT COUNT(*) FROM mod_dependencies d JOIN installed_mods p ON p.id=d.mod_id JOIN installed_mods c ON c.id=d.depends_on_mod_id WHERE p.forge_mod_id=791 AND c.forge_mod_id=792",
        [], |row| row.get(0)).unwrap();
    assert_eq!(edge_count, 1, "dependency edge was not persisted");
}

#[actix_web::test]
async fn direct_forge_install_creates_parent_dependency_and_edge() {
    let server = mock_forge().await;
    let mut app = TestAppBuilder::new()
        .with_user("admin", "password", "admin")
        .with_mock_server(server)
        .build()
        .await;
    install_spt_fixture(&app);
    app.login_as("admin", "password").await;
    let csrf = app.csrf_token_from("/quma/mods").await;
    let response = app
        .post_form(
            "/quma/mods/install",
            &format!("csrf_token={csrf}&mod_ref=791"),
        )
        .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    wait_until(&app, || {
        app.app_state
            .tasks
            .task_views()
            .iter()
            .all(|task| !task.is_running)
    })
    .await;
    assert_parent_dependency_edge(&app);
}

struct PausedArchive {
    started: std::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    gate: Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
}

impl wiremock::Respond for PausedArchive {
    fn respond(&self, _request: &wiremock::Request) -> ResponseTemplate {
        if let Some(started) = self.started.lock().unwrap().take() {
            let _ = started.send(());
        }
        let (released, wake) = &*self.gate;
        let mut released = released.lock().unwrap();
        while !*released {
            released = wake.wait(released).unwrap();
        }
        ResponseTemplate::new(200).set_body_bytes(forge_archive("BatchMod"))
    }
}

#[actix_web::test]
async fn rejecting_approved_request_during_download_prevents_batch_effects() {
    let server = MockServer::start().await;
    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let gate = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
    Mock::given(method("GET")).and(path("/mod/791/versions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"data":[{"id":991,"version":"1.0.0","link":format!("{}/archive.zip", server.uri())}]})))
        .mount(&server).await;
    Mock::given(method("GET"))
        .and(path("/mods/dependencies"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"data":[]})))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/archive.zip"))
        .respond_with(PausedArchive {
            started: std::sync::Mutex::new(Some(started_tx)),
            gate: Arc::clone(&gate),
        })
        .mount(&server)
        .await;
    let mut app = TestAppBuilder::new()
        .with_user("admin", "password", "admin")
        .with_mock_server(server)
        .build()
        .await;
    install_spt_fixture(&app);
    app.login_as("admin", "password").await;
    let request_id = {
        let db = app.db.lock();
        let id = db
            .create_mod_request(1, 791, "BatchMod", Some("batch-mod"), None, "unknown", None)
            .unwrap();
        assert!(db
            .transition_request_status(
                id,
                &[spt_quartermaster::db::requests::RequestStatus::Pending],
                spt_quartermaster::db::requests::RequestStatus::Approved,
                Some(1),
                Some("approved")
            )
            .unwrap());
        id
    };
    let csrf = app.csrf_token_from("/quma/mods").await;
    assert_eq!(
        app.post_form(
            &format!("/quma/api/requests/{request_id}/install"),
            &format!("csrf_token={csrf}")
        )
        .await
        .status(),
        StatusCode::OK
    );
    started_rx.await.expect("archive download did not pause");
    assert_eq!(
        app.post_form(
            &format!("/quma/api/requests/{request_id}/resolve"),
            &format!("csrf_token={csrf}&action=reject")
        )
        .await
        .status(),
        StatusCode::OK
    );
    let (released, wake) = &*gate;
    *released.lock().unwrap() = true;
    wake.notify_all();
    wait_until(&app, || {
        app.app_state
            .tasks
            .task_views()
            .iter()
            .all(|task| !task.is_running)
    })
    .await;
    let db = app.db.lock();
    assert_eq!(
        db.get_mod_request(request_id).unwrap().unwrap().status,
        "rejected"
    );
    assert!(db.get_mod_by_forge_id(791).unwrap().is_none());
    assert_eq!(
        db.conn()
            .query_row("SELECT COUNT(*) FROM installed_files", [], |row| row
                .get::<_, i64>(0))
            .unwrap(),
        0
    );
    assert_eq!(
        db.conn()
            .query_row("SELECT COUNT(*) FROM mod_dependencies", [], |row| row
                .get::<_, i64>(0))
            .unwrap(),
        0
    );
    assert!(!app
        .dirs()
        .server_mods_dir()
        .unwrap()
        .join("BatchMod")
        .exists());
}

#[actix_web::test]
async fn cancelled_resolve_retains_transition_until_blocking_status_write_finishes() {
    let mut app = TestAppBuilder::new()
        .with_user("admin", "password", "admin")
        .build()
        .await;
    app.login_as("admin", "password").await;
    let request_id = {
        let db = app.db.lock();
        let id = db
            .create_mod_request(1, 791, "BatchMod", Some("batch-mod"), None, "unknown", None)
            .unwrap();
        assert!(db
            .transition_request_status(
                id,
                &[spt_quartermaster::db::requests::RequestStatus::Pending],
                spt_quartermaster::db::requests::RequestStatus::Approved,
                Some(1),
                Some("approved")
            )
            .unwrap());
        id
    };
    let csrf = app.csrf_token_from("/quma/mods").await;
    let dirs = app.dirs().clone();
    let db_arc = Arc::clone(&app.db);
    let mut competing_writer = spt_quartermaster::db::Database::open(&dirs.db_path()).unwrap();
    competing_writer
        .conn()
        .execute_batch("BEGIN IMMEDIATE")
        .unwrap();
    let app = Arc::new(tokio::sync::Mutex::new(app));
    let request_app = Arc::clone(&app);
    let request = actix_web::rt::spawn(async move {
        request_app
            .lock()
            .await
            .post_form(
                &format!("/quma/api/requests/{request_id}/resolve"),
                &format!("csrf_token={csrf}&action=reject"),
            )
            .await
    });
    let mut blocked = false;
    // Probing T before the handler takes it can make its nonblocking acquisition fail.
    for _ in 0..1_000 {
        if db_arc.try_lock().is_none()
            && spt_quartermaster::server_transition::TransitionGuard::try_acquire(&dirs).is_err()
        {
            blocked = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
    }
    assert!(
        blocked,
        "resolve did not retain T while the SQLite writer was blocked"
    );
    request.abort();
    let _ = request.await;
    assert!(
        spt_quartermaster::server_transition::TransitionGuard::try_acquire(&dirs).is_err(),
        "cancelled handler released T before its blocking writer completed"
    );
    competing_writer.conn().execute_batch("ROLLBACK").unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(12), async {
        loop {
            if db_arc
                .lock()
                .get_mod_request(request_id)
                .unwrap()
                .unwrap()
                .status
                == "rejected"
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("blocking status write did not finish");
}

#[actix_web::test]
async fn approved_request_installs_parent_dependency_edge_and_one_status_transition() {
    let server = mock_forge().await;
    let mut app = TestAppBuilder::new()
        .with_user("admin", "password", "admin")
        .with_mock_server(server)
        .build()
        .await;
    install_spt_fixture(&app);
    app.login_as("admin", "password").await;
    let request_id = {
        let db = app.db.lock();
        let id = db
            .create_mod_request(1, 791, "BatchMod", Some("batch-mod"), None, "unknown", None)
            .unwrap();
        assert!(db
            .transition_request_status(
                id,
                &[spt_quartermaster::db::requests::RequestStatus::Pending],
                spt_quartermaster::db::requests::RequestStatus::Approved,
                Some(1),
                Some("approved")
            )
            .unwrap());
        id
    };
    let csrf = app.csrf_token_from("/quma/mods").await;
    let response = app
        .post_form(
            &format!("/quma/api/requests/{request_id}/install"),
            &format!("csrf_token={csrf}"),
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    wait_until(&app, || {
        app.db
            .lock()
            .get_mod_request(request_id)
            .unwrap()
            .unwrap()
            .status
            == "installed"
    })
    .await;
    assert_parent_dependency_edge(&app);
    let db = app.db.lock();
    assert_eq!(db.conn().query_row("SELECT COUNT(*) FROM request_status_log WHERE request_id=?1 AND to_status='installed'", [request_id], |row| row.get::<_, i64>(0)).unwrap(), 1);
}
