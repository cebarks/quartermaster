mod common;
#[path = "common/queue_inspection.rs"]
mod queue_inspection;

use actix_web::{http::StatusCode, test::read_body};
use common::{TestApp, TestAppBuilder};
use spt_quartermaster::db::rbac::Permission;
use std::io::Write;
use wiremock::{
    matchers::{method, path},
    Mock, MockServer, ResponseTemplate,
};

async fn fixture(download_status: u16) -> TestApp {
    graph_fixture(download_status, false, false).await
}

async fn graph_fixture(download_status: u16, shared: bool, fail_q: bool) -> TestApp {
    let forge = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/mod/42"))
        .respond_with(ResponseTemplate::new(200).set_body_json(
            serde_json::json!({"data":{"id":42,"name":"Requested mod","slug":"requested"}}),
        ))
        .mount(&forge)
        .await;
    Mock::given(method("GET")).and(path("/mod/42/versions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"data":[{"id":420,"version":"1.0","link":format!("{}/archive", forge.uri())}]})))
        .mount(&forge).await;
    let dep = serde_json::json!({"id":20,"name":"D","latest_compatible_version":{"id":200,"version":"1.0"},"dependencies":[],"conflict":false});
    let deps = if shared { vec![dep] } else { vec![] };
    Mock::given(method("GET")).and(path("/mods/dependencies"))
        .respond_with(move |req: &wiremock::Request| {
            let id = if req.url.query().unwrap_or("").contains("43") { 43 } else if req.url.query().unwrap_or("").contains("20") { 20 } else { 42 };
            let deps = if id == 20 { vec![] } else { deps.clone() };
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"data":{format!("{id}:1.0"):[{"id":id,"name":"Parent","latest_compatible_version":{"id":id*10,"version":"1.0"},"dependencies":deps,"conflict":false}]}}))
        }).mount(&forge).await;
    if shared {
        for id in [20, 43] {
            Mock::given(method("GET")).and(path(format!("/mod/{id}")))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"data":{"id":id,"name":format!("Mod {id}"),"slug":format!("mod-{id}")}}))).mount(&forge).await;
            Mock::given(method("GET")).and(path(format!("/mod/{id}/versions")))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"data":[{"id":id*10,"version":"1.0","link":format!("{}/archive/{id}",forge.uri())}]}))).mount(&forge).await;
            let mut archive = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
            archive
                .start_file(
                    format!("SPT/user/mods/mod-{id}/payload"),
                    zip::write::SimpleFileOptions::default(),
                )
                .unwrap();
            archive
                .write_all(format!("payload {id}").as_bytes())
                .unwrap();
            Mock::given(method("GET"))
                .and(path(format!("/archive/{id}")))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_bytes(archive.finish().unwrap().into_inner()),
                )
                .with_priority(2)
                .mount(&forge)
                .await;
            if fail_q && id == 43 {
                Mock::given(method("GET"))
                    .and(path("/archive/43"))
                    .respond_with(ResponseTemplate::new(200).set_body_bytes(b"invalid Q archive"))
                    .with_priority(1)
                    .up_to_n_times(1)
                    .mount(&forge)
                    .await;
            }
        }
    }
    let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    zip.start_file(
        "SPT/user/mods/requested/payload",
        zip::write::SimpleFileOptions::default(),
    )
    .unwrap();
    zip.write_all(b"requested payload").unwrap();
    let bytes = zip.finish().unwrap().into_inner();
    Mock::given(method("GET"))
        .and(path("/archive"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(bytes.clone()))
        .with_priority(3)
        .mount(&forge)
        .await;
    Mock::given(method("GET"))
        .and(path("/archive"))
        .respond_with(ResponseTemplate::new(download_status).set_body_bytes(bytes))
        .with_priority(2)
        .up_to_n_times(1)
        .mount(&forge)
        .await;
    let app = TestAppBuilder::new()
        .with_mock_server(forge)
        .with_user("player", "pass", "player")
        .with_user("resolver", "pass", "player")
        .with_user("manager", "pass", "player")
        .with_user("remover", "pass", "player")
        .with_managed_container("stopped")
        .build()
        .await;
    std::fs::write(
        app.dirs().spt_server.join("SPT/SPT.Server.deps.json"),
        r#"{"libraries":{"SPT.Server/3.10.0":{}}}"#,
    )
    .unwrap();
    {
        let db = app.db.lock();
        for (name, permissions) in [
            (
                "resolver",
                vec![Permission::RequestsResolve, Permission::ModsInstall],
            ),
            ("manager", vec![Permission::QueueManage]),
            ("remover", vec![Permission::ModsRemove]),
        ] {
            db.create_role(name, name, &permissions).unwrap();
            db.update_user_role(db.get_user_by_username(name).unwrap().unwrap().id, name)
                .unwrap();
        }
    }
    app
}

fn request(app: &TestApp) -> i64 {
    let db = app.db.lock();
    let user = db.get_user_by_username("player").unwrap().unwrap();
    // Legacy fixture rows intentionally bypass the public active-request dedup policy.
    db.create_mod_request(user.id, 42, "Requested mod", None, None, "unknown", None)
        .unwrap()
}

async fn approve(app: &mut TestApp, id: i64) -> String {
    app.login_as("resolver", "pass").await;
    let csrf = app.csrf_token_from("/quma/").await;
    let response = app
        .post_form_hx(
            &format!("/quma/api/requests/{id}/resolve"),
            &format!("csrf_token={csrf}&action=approve&install=false"),
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    String::from_utf8(read_body(response).await.to_vec()).unwrap()
}

#[actix_web::test]
async fn workbench_request_approval() {
    let mut app = fixture(200).await;
    let first = request(&app);
    let second = request(&app);
    approve(&mut app, first).await;
    let before = spt_quartermaster::queue::review::review(
        &app.db.lock(),
        spt_quartermaster::queue::review::ReviewScope::Protected,
    )
    .unwrap()
    .digest;
    approve(&mut app, second).await;
    let after = spt_quartermaster::queue::review::review(
        &app.db.lock(),
        spt_quartermaster::queue::review::ReviewScope::Protected,
    )
    .unwrap()
    .digest;
    assert_ne!(
        before, after,
        "new recipient must invalidate earlier review"
    );
    {
        let db = app.db.lock();
        assert_eq!(db.get_mod_request(first).unwrap().unwrap().status, "queued");
        assert_eq!(
            db.get_mod_request(second).unwrap().unwrap().status,
            "queued"
        );
        assert_eq!(db.list_pending_ops().unwrap().len(), 1);
        assert!(db.get_mod_by_forge_id(42).unwrap().is_none());
        let linked: i64 = db
            .conn()
            .query_row("SELECT count(*) FROM request_queue_links", [], |r| r.get(0))
            .unwrap();
        assert_eq!(linked, 2);
    }
    app.login_as("player", "pass").await;
    let response = app.get("/quma/api/requests/tab?status=queued").await;
    let html = String::from_utf8(read_body(response).await.to_vec()).unwrap();
    assert!(html.contains("awaiting installation") && !html.contains("View batch"));
    assert!(!html.contains("queued-") && !html.contains("sha256"));
}

#[actix_web::test]
async fn workbench_request_retry_and_unstage() {
    let mut failed = fixture(503).await;
    let id = request(&failed);
    approve(&mut failed, id).await;
    {
        let db = failed.db.lock();
        let row = db.get_mod_request(id).unwrap().unwrap();
        assert_eq!(row.status, "pending");
        assert!(row.resolved_by.is_none());
        assert!(db.list_pending_ops().unwrap().is_empty());
        assert!(db.get_request_status_log(id).unwrap().is_empty());
    }
    let response = failed.get("/quma/api/requests/tab?status=pending").await;
    let html = String::from_utf8(read_body(response).await.to_vec()).unwrap();
    assert!(
        html.contains("Staging failed")
            && html.contains("could not fetch or verify")
            && html.contains("retry staging")
    );
    approve(&mut failed, id).await;
    assert_eq!(
        failed
            .db
            .lock()
            .get_mod_request(id)
            .unwrap()
            .unwrap()
            .status,
        "queued"
    );
    let mut app = failed;
    let op = app.db.lock().list_pending_ops().unwrap()[0].id;
    app.login_as("manager", "pass").await;
    let csrf = app.csrf_token_from("/quma/").await;
    let denied = app
        .post_form(
            &format!("/quma/queue/{op}/cancel-reject"),
            &format!("csrf_token={csrf}"),
        )
        .await;
    assert_eq!(denied.status(), StatusCode::FORBIDDEN);
    let response = app
        .post_form(
            &format!("/quma/queue/{op}/cancel"),
            &format!("csrf_token={csrf}"),
        )
        .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let destination = response
        .headers()
        .get("Location")
        .unwrap()
        .to_str()
        .unwrap();
    assert_eq!(destination, "/quma/mods?tab=staged");
    let page = app.get(destination).await;
    let html = String::from_utf8(read_body(page).await.to_vec()).unwrap();
    assert!(
        html.contains("id=\"staged-review\"")
            && html.contains("Unstaged · linked requests need review")
    );
    assert_eq!(
        app.db.lock().get_mod_request(id).unwrap().unwrap().status,
        "pending"
    );
    approve(&mut app, id).await;
    assert_eq!(
        app.db.lock().get_mod_request(id).unwrap().unwrap().status,
        "queued"
    );
}

#[test]
fn workbench_request_stage_never_mutates_runtime() {
    queue_inspection::inspected("workbench_request_stage_never_mutates_runtime", || {
        actix_web::rt::System::new().block_on(async {
            for running in ["running", "stopped"] {
                for queue_changes in [false, true] {
                    let mut app = fixture(200).await;
                    {
                        let mut config = app.app_state.config.write();
                        config.server_container = Some(running.into());
                        config.queue_changes = queue_changes;
                    }
                    let id = request(&app);
                    approve(&mut app, id).await;
                    assert_eq!(
                        app.db.lock().get_mod_request(id).unwrap().unwrap().status,
                        "queued"
                    );
                    assert!(app.db.lock().get_mod_by_forge_id(42).unwrap().is_none());
                    assert!(!app
                        .dirs()
                        .mod_overlay()
                        .join("SPT/user/mods/requested/payload")
                        .exists());
                }
            }
        });
    });
}

#[actix_web::test]
async fn workbench_request_legacy_stage_requires_install_not_decision() {
    use spt_quartermaster::db::requests::RequestStatus;
    let mut app = fixture(200).await;
    let legacy = request(&app);
    let pending = request(&app);
    let original_decision = {
        let db = app.db.lock();
        db.transition_request_status(
            legacy,
            &[RequestStatus::Pending],
            RequestStatus::Approved,
            None,
            Some("legacy approval"),
        )
        .unwrap();
        db.create_role("installer", "Installer", &[Permission::ModsInstall])
            .unwrap();
        db.update_user_role(
            db.get_user_by_username("resolver").unwrap().unwrap().id,
            "installer",
        )
        .unwrap();
        let original_actor = db.get_user_by_username("manager").unwrap().unwrap().id;
        db.set_request_resolver(legacy, original_actor, Some("original decision"))
            .unwrap();
        db.get_mod_request(legacy).unwrap().unwrap()
    };
    app.login_as("resolver", "pass").await;
    let csrf = app.csrf_token_from("/quma/").await;
    let denied = app
        .post_form_hx(
            &format!("/quma/api/requests/{pending}/install"),
            &format!("csrf_token={csrf}"),
        )
        .await;
    assert_eq!(denied.status(), StatusCode::BAD_REQUEST);
    let response = app.get("/quma/api/requests/tab?status=approved").await;
    let html = String::from_utf8(read_body(response).await.to_vec()).unwrap();
    assert!(html.contains("Stage install") && !html.contains("value=\"reject\""));
    assert!(
        html.contains("data-request-status=\"approved\"") && html.contains("Needs staging (1)")
    );
    assert!(html.contains("<th scope=\"col\">Status</th>"));
    let response = app
        .post_form_hx(
            "/quma/api/requests/install-all",
            &format!("csrf_token={csrf}"),
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        app.db
            .lock()
            .get_mod_request(legacy)
            .unwrap()
            .unwrap()
            .status,
        "queued"
    );
    assert_eq!(
        app.db
            .lock()
            .get_mod_request(pending)
            .unwrap()
            .unwrap()
            .status,
        "pending"
    );
    assert!(app.db.lock().get_mod_by_forge_id(42).unwrap().is_none());
    let staged = app.db.lock().get_mod_request(legacy).unwrap().unwrap();
    assert_eq!(staged.resolved_by, original_decision.resolved_by);
    assert_eq!(staged.resolved_at, original_decision.resolved_at);
    assert_eq!(staged.resolve_comment, original_decision.resolve_comment);
    let db = app.db.lock();
    let installer = db.get_user_by_username("resolver").unwrap().unwrap().id;
    assert!(db
        .get_request_status_log(legacy)
        .unwrap()
        .iter()
        .any(|entry| entry.to_status == "queued" && entry.changed_by == Some(installer)));
}

#[test]
fn workbench_request_role_journey() {
    queue_inspection::inspected("workbench_request_role_journey", || {
        actix_web::rt::System::new().block_on(async {
            let manual = std::env::var_os("QUMA_REQUEST_BROWSER_FIXTURE").is_some();
            let state_fixture = manual && std::env::var_os("QUMA_REQUEST_BROWSER_STATE").is_some();
            let mut app = if state_fixture { graph_fixture(200, true, false).await } else { fixture(200).await };
            if manual {
                if state_fixture { configure_state_browser_fixture(&app).await; }
                if std::env::var_os("QUMA_REQUEST_BROWSER_FAIL_ARCHIVE").is_some() {
                    Mock::given(method("GET")).and(path("/archive"))
                        .respond_with(ResponseTemplate::new(503)).up_to_n_times(1)
                        .with_priority(1).mount(&app._mock_server).await;
                    println!("MANUAL_BROWSER_FIXTURE: first archive request fails; normal retry remains available");
                }
                println!("MANUAL_BROWSER_FIXTURE: ordinary journey assertions are not run in this explicit mode");
                serve_browser_fixture(&app).await;
                return;
            }
            // Create through the registered player route, not a manager fixture shortcut.
            app.login_as("player", "pass").await;
            let csrf = app.csrf_token_from("/quma/").await;
            let response = app
                .post_form_hx(
                    "/quma/api/requests",
                    &format!("csrf_token={csrf}&forge_mod_id=42&reason=please"),
                )
                .await;
            assert_eq!(response.status(), StatusCode::OK);
            let id = app.db.lock().list_mod_requests(None, 1).unwrap()[0]
                .request
                .id;
            approve(&mut app, id).await;
            assert!(app.db.lock().get_mod_by_forge_id(42).unwrap().is_none());
            app.login_as("manager", "pass").await;
            let csrf = app.csrf_token_from("/quma/api/queue/content").await;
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
            assert_eq!(response.status(), StatusCode::SEE_OTHER);
            assert_eq!(
                app.db.lock().get_mod_request(id).unwrap().unwrap().status,
                "installed"
            );
            assert_eq!(
                app.db
                    .lock()
                    .get_mod_by_forge_id(42)
                    .unwrap()
                    .unwrap()
                    .forge_version_id,
                Some(420)
            );
            assert_eq!(
                std::fs::read(
                    app.dirs()
                        .mod_overlay()
                        .join("SPT/user/mods/requested/payload")
                )
                .unwrap(),
                b"requested payload"
            );
            app.login_as("player", "pass").await;
            let response = app.get("/quma/api/requests/tab?status=completed").await;
            let html = String::from_utf8(read_body(response).await.to_vec()).unwrap();
            assert!(html.contains("Installed") && !html.contains("View batch"));
            let installed_id = app.db.lock().get_mod_by_forge_id(42).unwrap().unwrap().id;
            app.login_as("remover", "pass").await;
            let csrf = app.csrf_token_from("/quma/").await;
            let response = app.get(&format!("/quma/mods/{installed_id}/remove")).await;
            assert_eq!(response.status(), StatusCode::OK);
            let html = String::from_utf8(read_body(response).await.to_vec()).unwrap();
            let removal_digest = html.split("name=\"digest\" value=\"").nth(1).unwrap().split('"').next().unwrap();
            assert_eq!(
                app.post_form(
                    &format!("/quma/mods/{installed_id}/remove"),
                    &format!("csrf_token={csrf}&digest={removal_digest}")
                )
                .await
                .status(),
                StatusCode::SEE_OTHER
            );
            assert!(app.dirs().mod_overlay().join("SPT/user/mods/requested/payload").exists(), "staging cannot remove files");
            app.login_as("manager", "pass").await;
            let csrf = app.csrf_token_from("/quma/api/queue/content").await;
            let digest = spt_quartermaster::queue::review::review(&app.db.lock(), spt_quartermaster::queue::review::ReviewScope::Protected).unwrap().digest;
            assert_eq!(app.post_form("/quma/queue/apply", &format!("csrf_token={csrf}&scope=protected&digest={digest}")).await.status(), StatusCode::SEE_OTHER);
            assert!(!app
                .dirs()
                .mod_overlay()
                .join("SPT/user/mods/requested/payload")
                .exists());
            assert_eq!(
                app.db.lock().get_mod_request(id).unwrap().unwrap().status,
                "installed"
            );
            app.login_as("player", "pass").await;
            let response = app.get("/quma/api/requests/tab?status=completed").await;
            let html = String::from_utf8(read_body(response).await.to_vec()).unwrap();
            assert!(html.contains("Previously fulfilled") && html.contains("no longer installed"));
        });
    });
}

#[actix_web::test]
async fn workbench_request_permissions() {
    for permission in [Permission::RequestsResolve, Permission::ModsInstall] {
        let mut app = fixture(200).await;
        let id = request(&app);
        {
            let db = app.db.lock();
            db.create_role("partial", "Partial", &[permission]).unwrap();
            db.update_user_role(
                db.get_user_by_username("resolver").unwrap().unwrap().id,
                "partial",
            )
            .unwrap();
        }
        app.login_as("resolver", "pass").await;
        let csrf = app.csrf_token_from("/quma/").await;
        let response = app
            .post_form_hx(
                &format!("/quma/api/requests/{id}/resolve"),
                &format!("csrf_token={csrf}&action=approve"),
            )
            .await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        let db = app.db.lock();
        assert_eq!(db.get_mod_request(id).unwrap().unwrap().status, "pending");
        assert!(db.get_request_status_log(id).unwrap().is_empty());
        assert!(db.list_pending_ops().unwrap().is_empty());
    }
}

fn seed_state_request(app: &TestApp, forge_id: i64, approved: bool) -> i64 {
    use spt_quartermaster::db::requests::RequestStatus;
    let db = app.db.lock();
    let user = db.get_user_by_username("player").unwrap().unwrap().id;
    let id = db
        .create_mod_request(
            user,
            forge_id,
            &format!("Fixture {forge_id}"),
            None,
            None,
            "unknown",
            None,
        )
        .unwrap();
    if approved {
        db.transition_request_status(
            id,
            &[RequestStatus::Pending],
            RequestStatus::Approved,
            None,
            None,
        )
        .unwrap();
    }
    id
}

async fn configure_state_browser_fixture(app: &TestApp) {
    use std::io::Read;
    for (id, approved) in [
        (42, false),
        (43, false),
        (46, false),
        (44, true),
        (45, true),
    ] {
        seed_state_request(app, id, approved);
    }
    Mock::given(method("GET"))
        .and(path("/mod/45/versions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"data":[]})))
        .mount(&app._mock_server)
        .await;
    if let Ok(gate) = std::env::var("QUMA_REQUEST_BROWSER_GATE") {
        let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        zip.start_file(
            "SPT/user/mods/requested/payload",
            zip::write::SimpleFileOptions::default(),
        )
        .unwrap();
        zip.write_all(b"requested payload").unwrap();
        let bytes = zip.finish().unwrap().into_inner();
        Mock::given(method("GET"))
            .and(path("/archive"))
            .respond_with(move |_: &wiremock::Request| {
                std::fs::write(format!("{gate}.waiting"), "archive response reached gate").unwrap();
                // Explicit manual-only FIFO: real response, deterministic external release.
                std::fs::File::open(&gate)
                    .unwrap()
                    .read_exact(&mut [0u8; 1])
                    .unwrap();
                ResponseTemplate::new(200).set_body_bytes(bytes.clone())
            })
            .with_priority(1)
            .up_to_n_times(1)
            .mount(&app._mock_server)
            .await;
    }
}

async fn serve_browser_fixture(app: &TestApp) {
    let state = app.app_state.clone();
    let key = app.session_key.clone();
    let server = actix_web::HttpServer::new(move || {
        let key = key.clone();
        actix_web::App::new()
            .app_data(state.clone())
            .app_data(state.convoy_publisher.clone())
            .configure(move |cfg| {
                spt_quartermaster::web::configure_app(cfg, key, false, false, None, None)
            })
    })
    .bind(("127.0.0.1", 0))
    .unwrap();
    println!("BROWSER_FIXTURE_URL=http://{}", server.addrs()[0]);
    let _ = tokio::time::timeout(std::time::Duration::from_secs(600), server.run()).await;
}

#[actix_web::test]
#[ignore = "local browser reproduction with a delayed provider and disposable database"]
async fn workbench_request_phase_race_fixture() {
    let evidence =
        std::path::PathBuf::from(std::env::var_os("QUMA_REQUEST_PHASE_EVIDENCE_DIR").unwrap());
    assert!(evidence.is_absolute());
    let app = fixture(200).await;
    let staging = seed_state_request(&app, 42, true);
    let drafting = seed_state_request(&app, 44, false);
    let hash = spt_quartermaster::web::auth::hash_password("fixture-phase-local-67").unwrap();
    app.db
        .lock()
        .insert_user("owner", None, Some(&hash), "admin", false)
        .unwrap();
    Mock::given(method("GET"))
        .and(path("/mod/42/versions"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_delay(std::time::Duration::from_secs(8))
                .set_body_json(serde_json::json!({"data":[{
                    "id":420,"version":"1.0","link":format!("{}/archive", app._mock_server.uri())
                }]})),
        )
        .with_priority(1)
        .mount(&app._mock_server)
        .await;

    let (server, port) = app.serve_loopback().await;
    std::fs::write(evidence.join("ready.tmp"), port.to_string()).unwrap();
    std::fs::rename(evidence.join("ready.tmp"), evidence.join("ready")).unwrap();
    wait_ga_marker(&evidence, "stop").await;
    server.stop(true).await;
    {
        let db = app.db.lock();
        assert_eq!(
            db.get_mod_request(staging).unwrap().unwrap().status,
            "queued"
        );
        let pending = db.get_mod_request(drafting).unwrap().unwrap();
        assert_eq!(pending.status, "pending");
        assert!(pending.resolve_comment.is_none());
        let ops = db.list_pending_ops().unwrap();
        assert_eq!(ops.len(), 1);
        assert_eq!(ops[0].forge_version_id, Some(420));
        assert!(db.get_mod_by_forge_id(42).unwrap().is_none());
    }
    std::fs::remove_file(evidence.join("ready")).unwrap();
    std::fs::write(
        evidence.join("verified"),
        "one exact stage; unrelated request retained; no install",
    )
    .unwrap();
}

#[test]
#[ignore = "local browser journey with a disposable database, mock Forge and private inspection double"]
fn workbench_ga_review_fixture() {
    queue_inspection::inspected("workbench_ga_review_fixture", || {
        actix_web::rt::System::new().block_on(async {
            let evidence =
                std::path::PathBuf::from(std::env::var_os("QUMA_GA_EVIDENCE_DIR").unwrap());
            let app = graph_fixture(200, true, false).await;
            let hash = spt_quartermaster::web::auth::hash_password("fixture-ga-local-98").unwrap();
            {
                let db = app.db.lock();
                for username in ["player", "resolver"] {
                    let id = db.get_user_by_username(username).unwrap().unwrap().id;
                    db.update_user_password(id, &hash).unwrap();
                }
                db.insert_user("owner", None, Some(&hash), "admin", false)
                    .unwrap();
                db.create_invite("ga-fixture-invite", None, None, Some(1))
                    .unwrap();
            }
            let (server, port) = app.serve_loopback().await;
            let ready = evidence.join("ready.tmp");
            std::fs::write(&ready, port.to_string()).unwrap();
            std::fs::rename(ready, evidence.join("ready")).unwrap();

            wait_ga_marker(&evidence, "lose-proof").await;
            let staged = ga_staged_snapshot(&app);
            app.app_state.config.write().server_container = Some("unknown".into());
            std::fs::write(
                evidence.join("proof-unavailable"),
                "3 exact stages; no live writes",
            )
            .unwrap();

            wait_ga_marker(&evidence, "restore-proof").await;
            assert_eq!(ga_staged_snapshot(&app), staged);
            app.app_state.config.write().server_container = Some("stopped".into());
            std::fs::write(
                evidence.join("proof-restored"),
                "retained intents and archives; no live writes",
            )
            .unwrap();

            wait_ga_marker(&evidence, "stop").await;
            server.stop(true).await;
            let db = app.db.lock();
            assert!(db.list_pending_ops().unwrap().is_empty());
            let player = db.get_user_by_username("player").unwrap().unwrap().id;
            let requests = db.list_mod_requests(None, player).unwrap();
            assert_eq!(requests.len(), 1);
            assert_eq!(requests[0].request.status, "installed");
            assert_eq!(requests[0].request.target_version_id, Some(420));
            for (id, version, dir, bytes) in [
                (20, 200, "mod-20", "payload 20"),
                (42, 420, "requested", "requested payload"),
                (43, 430, "mod-43", "payload 43"),
            ] {
                assert_eq!(
                    db.get_mod_by_forge_id(id)
                        .unwrap()
                        .unwrap()
                        .forge_version_id,
                    Some(version)
                );
                assert_eq!(
                    std::fs::read_to_string(
                        app.dirs()
                            .mod_overlay()
                            .join("SPT/user/mods")
                            .join(dir)
                            .join("payload")
                    )
                    .unwrap(),
                    bytes
                );
            }
            assert_eq!(
                db.recent_queue_outcomes()
                    .unwrap()
                    .iter()
                    .filter(|outcome| outcome.status == "applied")
                    .count(),
                3
            );
            std::fs::remove_file(evidence.join("ready")).unwrap();
            std::fs::write(
                evidence.join("verified"),
                "3 exact installs; one request fulfilled; no pending operations",
            )
            .unwrap();
        });
    });
}

async fn wait_ga_marker(evidence: &std::path::Path, name: &str) {
    let path = evidence.join(name);
    tokio::time::timeout(std::time::Duration::from_secs(200), async {
        while !path.exists() {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("fixture timed out waiting for {name}"));
}

fn ga_staged_snapshot(app: &TestApp) -> Vec<(i64, i64, i64, Vec<u8>)> {
    let db = app.db.lock();
    let player = db.get_user_by_username("player").unwrap().unwrap().id;
    let requests = db.list_mod_requests(None, player).unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].request.status, "queued");
    assert_eq!(requests[0].request.target_version_id, Some(420));
    let mut staged = Vec::new();
    for op in db.list_pending_ops().unwrap() {
        assert_eq!(
            op.review_policy,
            spt_quartermaster::db::queue_review::ReviewPolicy::ReviewRequired
        );
        let id = op.forge_mod_id.unwrap();
        assert!(db.get_mod_by_forge_id(id).unwrap().is_none());
        let archive = std::path::PathBuf::from(op.archive_path.unwrap());
        assert!(archive.starts_with(&app.dirs().root));
        staged.push((
            id,
            op.forge_version_id.unwrap(),
            op.id,
            std::fs::read(archive).unwrap(),
        ));
    }
    staged.sort_unstable_by_key(|op| op.0);
    assert_eq!(
        staged.iter().map(|op| (op.0, op.1)).collect::<Vec<_>>(),
        [(20, 200), (42, 420), (43, 430)]
    );
    let overlay = app.dirs().mod_overlay().join("SPT/user/mods");
    assert!(["mod-20", "requested", "mod-43"]
        .into_iter()
        .all(|dir| !overlay.join(dir).exists()));
    staged
}

#[actix_web::test]
async fn workbench_request_wrong_installed_target_is_not_fulfilled() {
    let mut app = fixture(200).await;
    let id = request(&app);
    app.db
        .lock()
        .insert_mod(
            Some(42),
            Some(419),
            "Other version",
            None,
            "old",
            "forge",
            None,
            None,
        )
        .unwrap();
    approve(&mut app, id).await;
    let db = app.db.lock();
    assert_eq!(db.get_mod_request(id).unwrap().unwrap().status, "pending");
    assert!(db
        .get_mod_request(id)
        .unwrap()
        .unwrap()
        .resolved_by
        .is_none());
    assert!(db.list_pending_ops().unwrap().is_empty());
    assert_eq!(
        db.get_mod_by_forge_id(42)
            .unwrap()
            .unwrap()
            .forge_version_id,
        Some(419)
    );
}

#[actix_web::test]
async fn workbench_request_existing_pin_cannot_change_version_text() {
    let mut app = fixture(200).await;
    let id = request(&app);
    app.db
        .lock()
        .conn()
        .execute(
            "UPDATE mod_requests SET target_version_id=420,target_version='different' WHERE id=?1",
            [id],
        )
        .unwrap();
    approve(&mut app, id).await;
    assert_eq!(
        app.db.lock().get_mod_request(id).unwrap().unwrap().status,
        "pending"
    );
    assert!(app.db.lock().list_pending_ops().unwrap().is_empty());
}

#[actix_web::test]
async fn workbench_request_conflicting_installed_dependency() {
    let mut app = graph_fixture(200, true, false).await;
    let id = request(&app);
    app.db
        .lock()
        .insert_mod(
            Some(20),
            Some(999),
            "Different D",
            None,
            "wrong",
            "forge",
            None,
            None,
        )
        .unwrap();
    approve(&mut app, id).await;
    let db = app.db.lock();
    assert_eq!(db.get_mod_request(id).unwrap().unwrap().status, "pending");
    assert!(db.list_pending_ops().unwrap().is_empty());
    assert!(db.get_request_status_log(id).unwrap().is_empty());
}

#[actix_web::test]
async fn workbench_request_legacy_reverse_reference_prevents_unstage() {
    let mut app = graph_fixture(200, true, false).await;
    let id = request(&app);
    approve(&mut app, id).await;
    let child = {
        let db = app.db.lock();
        let parent = db
            .get_pending_op_by_forge_id(42, spt_quartermaster::db::users::QueueAction::Install)
            .unwrap()
            .unwrap();
        // Legacy parents may declare the relationship only on the child's queued_for.
        db.update_pending_op_metadata(parent.id, r#"{"version":"1.0"}"#)
            .unwrap();
        db.get_pending_op_by_forge_id(20, spt_quartermaster::db::users::QueueAction::Install)
            .unwrap()
            .unwrap()
            .id
    };
    app.login_as("manager", "pass").await;
    let csrf = app.csrf_token_from("/quma/").await;
    assert_eq!(
        app.post_form(
            &format!("/quma/queue/{child}/cancel"),
            &format!("csrf_token={csrf}")
        )
        .await
        .status(),
        StatusCode::CONFLICT
    );
    assert_eq!(app.db.lock().list_pending_ops().unwrap().len(), 2);
    assert_eq!(
        app.db.lock().get_mod_request(id).unwrap().unwrap().status,
        "queued"
    );
}

#[actix_web::test]
async fn workbench_request_shared_reference_unstage() {
    let mut app = graph_fixture(200, true, false).await;
    let p = request(&app);
    let q = {
        let db = app.db.lock();
        db.create_mod_request(
            db.get_user_by_username("player").unwrap().unwrap().id,
            43,
            "Q",
            None,
            None,
            "unknown",
            None,
        )
        .unwrap()
    };
    approve(&mut app, p).await;
    approve(&mut app, q).await;
    let parent = app
        .db
        .lock()
        .get_pending_op_by_forge_id(42, spt_quartermaster::db::users::QueueAction::Install)
        .unwrap()
        .unwrap()
        .id;
    let dep = app
        .db
        .lock()
        .get_pending_op_by_forge_id(20, spt_quartermaster::db::users::QueueAction::Install)
        .unwrap()
        .unwrap()
        .id;
    assert!(
        app.db.lock().cancel_pending_tree(dep).is_err(),
        "cannot remove referenced prerequisite"
    );
    app.login_as("manager", "pass").await;
    let csrf = app.csrf_token_from("/quma/").await;
    assert_eq!(
        app.post_form(
            &format!("/quma/queue/{parent}/cancel"),
            &format!("csrf_token={csrf}")
        )
        .await
        .status(),
        StatusCode::SEE_OTHER
    );
    let db = app.db.lock();
    assert_eq!(db.get_mod_request(p).unwrap().unwrap().status, "pending");
    assert_eq!(db.get_mod_request(q).unwrap().unwrap().status, "queued");
    assert_eq!(db.list_pending_ops().unwrap().len(), 2);
    assert!(db
        .get_pending_op_by_forge_id(20, spt_quartermaster::db::users::QueueAction::Install)
        .unwrap()
        .is_some());
}

#[actix_web::test]
async fn workbench_request_rollback_and_conflicting_target() {
    let mut app = fixture(200).await;
    let id = request(&app);
    app.db.lock().conn().execute_batch("CREATE TRIGGER deny_link BEFORE INSERT ON request_queue_links BEGIN SELECT RAISE(ABORT,'fixture publication failure'); END;").unwrap();
    approve(&mut app, id).await;
    {
        let db = app.db.lock();
        assert_eq!(db.get_mod_request(id).unwrap().unwrap().status, "pending");
        assert!(db
            .get_mod_request(id)
            .unwrap()
            .unwrap()
            .resolved_by
            .is_none());
        assert!(db.get_request_status_log(id).unwrap().is_empty());
        assert!(db.list_pending_ops().unwrap().is_empty());
        let links: i64 = db
            .conn()
            .query_row("SELECT count(*) FROM request_queue_links", [], |r| r.get(0))
            .unwrap();
        assert_eq!(links, 0);
        db.conn().execute_batch("DROP TRIGGER deny_link").unwrap();
    }
    assert_eq!(
        std::fs::read_dir(app.dirs().queue_dir())
            .unwrap()
            .flatten()
            .filter(|e| e.file_type().unwrap().is_file())
            .count(),
        0
    );
    approve(&mut app, id).await;
    assert_eq!(
        app.db.lock().get_mod_request(id).unwrap().unwrap().status,
        "queued"
    );
    let other = request(&app);
    app.db
        .lock()
        .conn()
        .execute(
            "UPDATE mod_requests SET target_version_id=999 WHERE id=?1",
            [other],
        )
        .unwrap();
    approve(&mut app, other).await;
    assert_eq!(
        app.db
            .lock()
            .get_mod_request(other)
            .unwrap()
            .unwrap()
            .status,
        "pending"
    );
    assert_eq!(app.db.lock().list_pending_ops().unwrap().len(), 1);
}

#[test]
fn workbench_request_shared_dep_partial_failure() {
    queue_inspection::inspected("workbench_request_shared_dep_partial_failure", || {
        actix_web::rt::System::new().block_on(async {
            let mut app = graph_fixture(200, true, true).await;
            let p = request(&app);
            let q = {
                let db = app.db.lock();
                db.create_mod_request(
                    db.get_user_by_username("player").unwrap().unwrap().id,
                    43,
                    "Q",
                    None,
                    None,
                    "unknown",
                    None,
                )
                .unwrap()
            };
            approve(&mut app, p).await;
            approve(&mut app, q).await;
            assert_eq!(app.db.lock().list_pending_ops().unwrap().len(), 3);
            // Q's first response is an invalid archive captured honestly at admission.
            // Preflight fails Q, not the successful D/P or the batch's hash verification.
            app.login_as("manager", "pass").await;
            let csrf = app.csrf_token_from("/quma/api/queue/content").await;
            let digest = spt_quartermaster::queue::review::review(
                &app.db.lock(),
                spt_quartermaster::queue::review::ReviewScope::Protected,
            )
            .unwrap()
            .digest;
            assert_eq!(
                app.post_form(
                    "/quma/queue/apply",
                    &format!("csrf_token={csrf}&scope=protected&digest={digest}")
                )
                .await
                .status(),
                StatusCode::SEE_OTHER
            );
            let reopened = spt_quartermaster::db::Database::open(&app.dirs().db_path()).unwrap();
            assert_eq!(
                reopened.get_mod_request(p).unwrap().unwrap().status,
                "installed"
            );
            assert_eq!(
                reopened.get_mod_request(q).unwrap().unwrap().status,
                "queued"
            );
            let d = reopened.get_mod_by_forge_id(20).unwrap().unwrap();
            assert_eq!(reopened.get_reverse_dependencies(d.id).unwrap().len(), 1);
            let pending = reopened.list_pending_ops().unwrap();
            assert_eq!(pending.len(), 1);
            assert_eq!(pending[0].forge_mod_id, Some(43));
            assert!(std::path::Path::new(pending[0].archive_path.as_deref().unwrap()).exists());
            assert_eq!(
                reopened
                    .get_request_status_log(q)
                    .unwrap()
                    .iter()
                    .filter(|l| l.to_status == "installed")
                    .count(),
                0
            );
            let d_id = d.id;
            *app.db.lock() = reopened;
            app.login_as("player", "pass").await;
            let response = app.get("/quma/api/requests/tab?status=queued").await;
            let html = String::from_utf8(read_body(response).await.to_vec()).unwrap();
            assert!(
                !html.contains("Installed") && html.contains("retry needed"),
                "player response: {html}; outcomes: {:?}",
                app.db.lock().recent_queue_outcomes().unwrap()
            );
            // Bad immutable bytes cannot be overwritten: use the real unstage and
            // approval routes to prepare Q again, with D now satisfied by installed evidence.
            app.login_as("manager", "pass").await;
            let csrf = app.csrf_token_from("/quma/api/queue/content").await;
            assert_eq!(
                app.post_form(
                    &format!("/quma/queue/{}/cancel", pending[0].id),
                    &format!("csrf_token={csrf}")
                )
                .await
                .status(),
                StatusCode::SEE_OTHER
            );
            approve(&mut app, q).await;
            app.login_as("manager", "pass").await;
            let csrf = app.csrf_token_from("/quma/api/queue/content").await;
            let digest = spt_quartermaster::queue::review::review(
                &app.db.lock(),
                spt_quartermaster::queue::review::ReviewScope::Protected,
            )
            .unwrap()
            .digest;
            assert_eq!(
                app.post_form(
                    "/quma/queue/apply",
                    &format!("csrf_token={csrf}&scope=protected&digest={digest}")
                )
                .await
                .status(),
                StatusCode::SEE_OTHER
            );
            let db = app.db.lock();
            assert_eq!(db.get_mod_request(q).unwrap().unwrap().status, "installed");
            assert_eq!(db.get_mod_by_forge_id(20).unwrap().unwrap().id, d_id);
            assert_eq!(db.get_reverse_dependencies(d_id).unwrap().len(), 2);
            assert!(db.list_pending_ops().unwrap().is_empty());
        });
    });
}

#[test]
fn workbench_request_direct_install_matches_only_explicit_unlinked_pin() {
    queue_inspection::inspected(
        "workbench_request_direct_install_matches_only_explicit_unlinked_pin",
        || actix_web::rt::System::new().block_on(assert_direct_install_matches_only_explicit_pin()),
    );
}

async fn assert_direct_install_matches_only_explicit_pin() {
    use spt_quartermaster::{
        db::requests::RequestStatus,
        ops::{InstallRequest, ModSource},
    };
    let app = fixture(200).await;
    let matched = request(&app);
    let different = request(&app);
    let unknown = request(&app);
    let wrong_text = request(&app);
    let archive = app.dirs().root.join("direct.zip");
    let mut zip = zip::ZipWriter::new(std::fs::File::create(&archive).unwrap());
    zip.start_file(
        "SPT/user/mods/direct/payload",
        zip::write::SimpleFileOptions::default(),
    )
    .unwrap();
    zip.write_all(b"direct payload").unwrap();
    zip.finish().unwrap();
    let config = app.app_state.config_cloned();
    let guard = spt_quartermaster::server_transition::acquire(app.dirs())
        .await
        .unwrap();
    let prepared = spt_quartermaster::server_transition::prepare_update(
        guard,
        &config,
        app.dirs(),
        app.app_state.container_mgr.as_deref(),
        None,
    )
    .await
    .unwrap();
    let db = app.db.lock();
    for (id, pin) in [
        (matched, Some(420)),
        (different, Some(421)),
        (unknown, None),
        (wrong_text, Some(420)),
    ] {
        db.transition_request_status(
            id,
            &[RequestStatus::Pending],
            RequestStatus::Approved,
            None,
            None,
        )
        .unwrap();
        db.conn()
            .execute(
                "UPDATE mod_requests SET target_version_id=?2 WHERE id=?1",
                rusqlite::params![id, pin],
            )
            .unwrap();
    }
    db.conn()
        .execute(
            "UPDATE mod_requests SET target_version='conflicting' WHERE id=?1",
            [wrong_text],
        )
        .unwrap();
    spt_quartermaster::ops::install_mod_from_archive_prepared(
        &prepared,
        &InstallRequest {
            db: &db,
            dirs: app.dirs(),
            config: &config,
            forge_mod_id: Some(42),
            version_id: Some(420),
            name: "Direct",
            slug: None,
            version: "1.0",
            archive_path: &archive,
            source: ModSource::Forge,
            source_url: None,
            guid: None,
        },
    )
    .unwrap();
    assert_eq!(
        db.get_mod_request(matched).unwrap().unwrap().status,
        "installed"
    );
    assert_eq!(
        db.get_mod_request(different).unwrap().unwrap().status,
        "approved"
    );
    assert_eq!(
        db.get_mod_request(unknown).unwrap().unwrap().status,
        "approved"
    );
    assert_eq!(
        db.get_mod_request(wrong_text).unwrap().unwrap().status,
        "approved"
    );
}

async fn library_stage(app: &TestApp, id: i64) {
    spt_quartermaster::queue::stage_and_queue_mod(
        &app.app_state.forge,
        &app.db,
        app.dirs(),
        &spt_quartermaster::queue::StageRequest {
            forge_mod_id: id,
            version_id: id * 10,
            mod_name: "Library root",
            slug: None,
            queued_by: Some("operator"),
            metadata: None,
        },
    )
    .await
    .unwrap();
}

async fn cascade_ownership(case: &str) {
    use spt_quartermaster::db::{users::QueueAction, Database};
    let mut app = graph_fixture(200, true, false).await;
    if case == "independent" {
        library_stage(&app, 20).await;
    }
    let p = request(&app);
    approve(&mut app, p).await;
    if case == "promoted" {
        library_stage(&app, 20).await;
    }
    if case == "missing_reverse" {
        library_stage(&app, 43).await;
    }
    let (parent, dep, bytes) = {
        let db = app.db.lock();
        let parent = db
            .get_pending_op_by_forge_id(42, QueueAction::Install)
            .unwrap()
            .unwrap();
        let dep = db
            .get_pending_op_by_forge_id(20, QueueAction::Install)
            .unwrap()
            .unwrap();
        if matches!(case, "legacy" | "missing_reverse") {
            let mut metadata: serde_json::Value =
                serde_json::from_str(dep.metadata.as_deref().unwrap()).unwrap();
            metadata["queued_for"] = serde_json::json!([42]);
            if case == "legacy" {
                metadata.as_object_mut().unwrap().remove("auto_dependency");
            }
            db.update_pending_op_metadata(dep.id, &metadata.to_string())
                .unwrap();
        }
        let bytes = std::fs::read(dep.archive_path.as_ref().unwrap()).unwrap();
        (parent, dep, bytes)
    };
    app.login_as("manager", "pass").await;
    let csrf = app.csrf_token_from("/quma/").await;
    let response = app
        .post_form(
            &format!("/quma/queue/{}/cancel", parent.id),
            &format!("csrf_token={csrf}"),
        )
        .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let reopened = Database::open(&app.dirs().db_path()).unwrap();
    spt_quartermaster::queue::sweep_orphaned_archives(app.dirs(), &reopened);
    assert!(!reopened
        .list_pending_ops()
        .unwrap()
        .iter()
        .any(|op| op.id == parent.id));
    assert_eq!(
        reopened.get_mod_request(p).unwrap().unwrap().status,
        "pending"
    );
    let retained = reopened
        .list_pending_ops()
        .unwrap()
        .into_iter()
        .find(|op| op.id == dep.id);
    if case == "last_auto" {
        assert!(
            retained.is_none(),
            "last exclusively auto-owned dependency should be collected"
        );
        assert!(!std::path::Path::new(dep.archive_path.as_ref().unwrap()).exists());
    } else {
        assert!(
            retained.is_some(),
            "{case}: cascade must preserve original dependency row"
        );
        assert_eq!(
            std::fs::read(dep.archive_path.as_ref().unwrap()).unwrap(),
            bytes
        );
        if case == "missing_reverse" {
            let q = reopened
                .get_pending_op_by_forge_id(43, QueueAction::Install)
                .unwrap()
                .unwrap();
            assert!(q.metadata.unwrap().contains("\"forge_mod_id\":20"));
        }
    }
}

#[test]
fn fix1_f2_web_producer_checks_pin_and_idempotence() {
    queue_inspection::inspected("fix1_f2_web_producer_checks_pin_and_idempotence", || {
        actix_web::rt::System::new().block_on(async {
            let mut app = fixture(200).await;
            {
                let mut config = app.app_state.config.write();
                config.queue_changes = true;
                config.server_container = Some("running".into());
            }
            app.login_as("resolver", "pass").await;
            let csrf = app.csrf_token_from("/quma/").await;
            for _ in 0..2 {
                let response = app
                    .post_form(
                        "/quma/mods/install",
                        &format!("csrf_token={csrf}&mod_ref=42&version_id=420"),
                    )
                    .await;
                assert_eq!(response.status(), StatusCode::SEE_OTHER);
                assert_eq!(app.db.lock().list_pending_ops().unwrap().len(), 1);
            }
            let before = app.db.lock().list_pending_ops().unwrap().remove(0);
            let retained_bytes = std::fs::read(before.archive_path.as_ref().unwrap()).unwrap();
            app.db
                .lock()
                .conn()
                .execute(
                    "UPDATE pending_operations SET forge_version_id=421 WHERE id=?1",
                    [before.id],
                )
                .unwrap();
            let response = app
                .post_form(
                    "/quma/mods/install",
                    &format!("csrf_token={csrf}&mod_ref=42&version_id=420"),
                )
                .await;
            assert_eq!(response.status(), StatusCode::SEE_OTHER);
            let bytes = read_body(app.get("/quma/mods").await).await;
            let html = String::from_utf8_lossy(&bytes);
            assert!(
                html.contains("Requested mod: failed to stage install"),
                "wrong-version pending work must have visible failure feedback"
            );
            assert!(!html.contains("already staged install"));
            let after = app.db.lock().list_pending_ops().unwrap().remove(0);
            assert_eq!(after.id, before.id);
            assert_eq!(after.forge_version_id, Some(421));
            assert_eq!(after.archive_path, before.archive_path);
            assert_eq!(
                std::fs::read(after.archive_path.as_ref().unwrap()).unwrap(),
                retained_bytes
            );
            assert!(app.db.lock().list_mods().unwrap().is_empty());
        });
    });
}

async fn queued_cli_fixture() -> (TestApp, spt_quartermaster::cli::common::CliContext) {
    use spt_quartermaster::{cli::common::CliContext, db::Database};
    let app = fixture(200).await;
    Mock::given(method("GET"))
        .and(path("/mods/dependencies"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"data":[]})))
        .with_priority(1)
        .mount(&app._mock_server)
        .await;
    {
        let mut config = app.app_state.config.write();
        config.queue_changes = true;
        config.server_container = Some("running".into());
    }
    let ctx = CliContext {
        dirs: app.dirs().clone(),
        spt_info: app.app_state.spt_info.clone(),
        config: app.app_state.config.read().clone(),
        db: Database::open(&app.dirs().db_path()).unwrap(),
        forge: spt_quartermaster::forge::client::ForgeClient::with_base_url(app._mock_server.uri())
            .unwrap(),
        container_mgr: app.app_state.container_mgr.as_deref().cloned(),
    };
    (app, ctx)
}

async fn check_unhealthy_retained_cli(missing: bool) {
    use spt_quartermaster::cli::install;
    let (app, ctx) = queued_cli_fixture().await;
    install::run("42", Some("1.0"), None, false, false, &ctx)
        .await
        .unwrap();
    let before = ctx.db.list_pending_ops().unwrap().remove(0);
    let path = std::path::Path::new(before.archive_path.as_deref().unwrap());
    if missing {
        std::fs::remove_file(path).unwrap();
    } else {
        let size = std::fs::metadata(path).unwrap().len() as usize;
        std::fs::write(path, vec![b'x'; size]).unwrap();
    }
    assert!(
        install::run("42", Some("1.0"), None, false, false, &ctx)
            .await
            .is_err(),
        "idempotent success must verify the copy retained, not discard the only verified download"
    );
    let after = ctx.db.list_pending_ops().unwrap();
    assert_eq!(after.len(), 1);
    assert_eq!(after[0].id, before.id);
    assert_eq!(after[0].archive_path, before.archive_path);
    assert_eq!(after[0].artifact_sha256, before.artifact_sha256);
    assert_eq!(after[0].metadata, before.metadata);
    assert_eq!(path.exists(), !missing);
    let files = std::fs::read_dir(app.dirs().queue_dir())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|p| p.is_file())
        .collect::<Vec<_>>();
    assert!(
        files.iter().all(|p| p == path),
        "only this attempt's unreferenced preparation may be cleaned"
    );
    assert!(ctx.db.list_mods().unwrap().is_empty());
}

#[test]
fn fix2_n1_cli_refuses_missing_retained_archive() {
    queue_inspection::inspected_with_input(
        "fix2_n1_cli_refuses_missing_retained_archive",
        "y\ny\n",
        || actix_web::rt::System::new().block_on(check_unhealthy_retained_cli(true)),
    );
}

#[test]
fn fix2_n1_cli_refuses_changed_retained_archive() {
    queue_inspection::inspected_with_input(
        "fix2_n1_cli_refuses_changed_retained_archive",
        "y\ny\n",
        || actix_web::rt::System::new().block_on(check_unhealthy_retained_cli(false)),
    );
}

#[test]
fn fix1_f2_cli_producer_idempotence_and_cross_policy() {
    queue_inspection::inspected_with_input(
        "fix1_f2_cli_producer_idempotence_and_cross_policy",
        "y\ny\ny\n",
        || {
            actix_web::rt::System::new().block_on(async {
                use spt_quartermaster::cli::install;
                let (mut app, ctx) = queued_cli_fixture().await;
                install::run("42", Some("1.0"), None, false, false, &ctx)
                    .await
                    .unwrap();
                let before = ctx.db.list_pending_ops().unwrap().remove(0);
                install::run("42", Some("1.0"), None, false, false, &ctx)
                    .await
                    .expect("identical automatic install must be idempotent");
                let after = ctx.db.list_pending_ops().unwrap();
                assert_eq!(after.len(), 1);
                assert_eq!(after[0].id, before.id);
                assert_eq!(after[0].archive_path, before.archive_path);
                app.login_as("resolver", "pass").await;
                let csrf = app.csrf_token_from("/quma/").await;
                let retained_bytes = std::fs::read(before.archive_path.as_ref().unwrap()).unwrap();
                let response = app
                    .post_form(
                        "/quma/mods/install",
                        &format!("csrf_token={csrf}&mod_ref=42&version_id=420"),
                    )
                    .await;
                assert_eq!(response.status(), StatusCode::SEE_OTHER);
                let bytes = read_body(app.get("/quma/mods").await).await;
                let html = String::from_utf8_lossy(&bytes);
                assert!(html.contains("Requested mod: failed to stage install"));
                assert!(!html.contains("already staged install"));
                assert_eq!(ctx.db.list_pending_ops().unwrap()[0].id, before.id);
                assert_eq!(
                    std::fs::read(before.archive_path.as_ref().unwrap()).unwrap(),
                    retained_bytes
                );
                ctx.db.cancel_pending_tree(before.id).unwrap();
                library_stage(&app, 42).await;
                let protected = ctx.db.list_pending_ops().unwrap().remove(0);
                assert!(install::run("42", Some("1.0"), None, false, false, &ctx)
                    .await
                    .is_err());
                assert_eq!(ctx.db.list_pending_ops().unwrap()[0].id, protected.id);
                assert!(ctx.db.list_mods().unwrap().is_empty());
            });
        },
    );
}

#[actix_web::test]
async fn fix1_f2_replaced_prerequisite_rolls_back_approval() {
    use spt_quartermaster::db::{
        users::{InsertPendingOp, QueueAction},
        Database,
    };
    let mut app = graph_fixture(200, true, false).await;
    library_stage(&app, 20).await;
    let dep = app
        .db
        .lock()
        .get_pending_op_by_forge_id(20, QueueAction::Install)
        .unwrap()
        .unwrap();
    let old_path = dep.archive_path.clone().unwrap();
    let old_bytes = std::fs::read(&old_path).unwrap();
    let replacement = app.dirs().queue_dir().join("replacement.zip");
    std::fs::write(&replacement, b"different replacement bytes").unwrap();
    let db_path = app.dirs().db_path();
    let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    zip.start_file(
        "SPT/user/mods/requested/payload",
        zip::write::SimpleFileOptions::default(),
    )
    .unwrap();
    zip.write_all(b"requested payload").unwrap();
    let root_bytes = zip.finish().unwrap().into_inner();
    Mock::given(method("GET"))
        .and(path("/archive"))
        .respond_with(move |_: &wiremock::Request| {
            let second = Database::open(&db_path).unwrap();
            second.cancel_pending_tree(dep.id).unwrap();
            second
                .insert_pending_op(&InsertPendingOp {
                    origin: "web",
                    review_policy: dep.review_policy,
                    action: dep.action,
                    forge_mod_id: dep.forge_mod_id,
                    forge_version_id: dep.forge_version_id,
                    mod_name: &dep.mod_name,
                    metadata: dep.metadata.as_deref(),
                    queued_by: None,
                    item_type: "mod",
                    forge_addon_id: None,
                    archive_path: replacement.to_str(),
                    source: &dep.source,
                    source_url: dep.source_url.as_deref(),
                })
                .unwrap();
            ResponseTemplate::new(200).set_body_bytes(root_bytes.clone())
        })
        .with_priority(1)
        .expect(1)
        .mount(&app._mock_server)
        .await;
    let id = request(&app);
    approve(&mut app, id).await;
    let db = Database::open(&app.dirs().db_path()).unwrap();
    let request = db.get_mod_request(id).unwrap().unwrap();
    assert_eq!(
        request.status, "pending",
        "replacement evidence must invalidate preparation"
    );
    assert!(request.resolved_by.is_none());
    assert!(db.get_request_status_log(id).unwrap().is_empty());
    assert_eq!(db.list_pending_ops().unwrap().len(), 1);
    let replacement = db
        .get_pending_op_by_forge_id(20, QueueAction::Install)
        .unwrap()
        .unwrap();
    assert!(db.linked_request_ids(replacement.id).unwrap().is_empty());
    assert!(!replacement.metadata.unwrap().contains("queued_for"));
    assert_eq!(std::fs::read(old_path).unwrap(), old_bytes);
}

#[actix_web::test]
async fn fix2_f2_newly_appeared_root_requires_fresh_preparation() {
    check_root_evidence_boundary(true).await;
}

#[actix_web::test]
async fn fix2_f2_retained_root_changed_after_capture_rolls_back() {
    check_root_evidence_boundary(false).await;
}

async fn check_root_evidence_boundary(appeared: bool) {
    use spt_quartermaster::db::{
        queue_review::ReviewPolicy,
        users::{InsertPendingOp, QueueAction},
        Database,
    };
    let mut app = fixture(200).await;
    let old = if appeared {
        None
    } else {
        library_stage(&app, 42).await;
        Some(
            app.db
                .lock()
                .get_pending_op_by_forge_id(42, QueueAction::Install)
                .unwrap()
                .unwrap(),
        )
    };
    let retained_path = old
        .as_ref()
        .and_then(|op| op.archive_path.as_deref())
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| app.dirs().queue_dir().join("late-root.zip"));
    let mutation_path = retained_path.clone();
    let db_path = app.dirs().db_path();
    let source_url = format!("{}/archive", app._mock_server.uri());
    let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    zip.start_file(
        "SPT/user/mods/requested/payload",
        zip::write::SimpleFileOptions::default(),
    )
    .unwrap();
    zip.write_all(b"requested payload").unwrap();
    let bytes = zip.finish().unwrap().into_inner();
    Mock::given(method("GET"))
        .and(path("/archive"))
        .respond_with(move |_: &wiremock::Request| {
            if appeared {
                std::fs::write(&mutation_path, &bytes).unwrap();
                Database::open(&db_path)
                    .unwrap()
                    .insert_pending_op(&InsertPendingOp {
                        action: QueueAction::Install,
                        forge_mod_id: Some(42),
                        forge_version_id: Some(420),
                        mod_name: "late root",
                        metadata: Some(r#"{"version":"1.0","dependencies":[]}"#),
                        queued_by: None,
                        item_type: "mod",
                        forge_addon_id: None,
                        archive_path: mutation_path.to_str(),
                        source: "forge",
                        source_url: Some(&source_url),
                        origin: "web",
                        review_policy: ReviewPolicy::ReviewRequired,
                    })
                    .unwrap();
            } else {
                std::fs::write(&mutation_path, vec![b'x'; bytes.len()]).unwrap();
            }
            ResponseTemplate::new(200).set_body_bytes(bytes.clone())
        })
        .with_priority(1)
        .expect(1)
        .mount(&app._mock_server)
        .await;
    let id = request(&app);
    approve(&mut app, id).await;
    let db = Database::open(&app.dirs().db_path()).unwrap();
    let request = db.get_mod_request(id).unwrap().unwrap();
    assert_eq!(request.status, "pending");
    assert!(request.resolved_by.is_none());
    assert!(db.get_request_status_log(id).unwrap().is_empty());
    let pending = db.list_pending_ops().unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].archive_path.as_deref(), retained_path.to_str());
    assert!(db.linked_request_ids(pending[0].id).unwrap().is_empty());
    if let Some(old) = old {
        assert_eq!(pending[0].id, old.id);
        assert_eq!(pending[0].artifact_sha256, old.artifact_sha256);
        assert_eq!(pending[0].metadata, old.metadata);
    }
    assert!(db.list_mods().unwrap().is_empty());
    for entry in std::fs::read_dir(app.dirs().queue_dir()).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            assert_eq!(path.file_name().unwrap(), ".preparing");
            assert!(std::fs::read_dir(path).unwrap().next().is_none());
        } else {
            assert_eq!(
                path, retained_path,
                "an unreferenced attempt archive leaked"
            );
        }
    }
}

#[actix_web::test]
async fn fix1_f2_missing_reused_evidence_cannot_approve() {
    use spt_quartermaster::db::users::QueueAction;
    let mut app = graph_fixture(200, true, false).await;
    library_stage(&app, 20).await;
    let dep = app
        .db
        .lock()
        .get_pending_op_by_forge_id(20, QueueAction::Install)
        .unwrap()
        .unwrap();
    {
        let db = app.db.lock();
        db.cancel_pending_tree(dep.id).unwrap();
        // A legacy row with no captured evidence, not an illegal mutation of a captured artifact.
        db.conn().execute("INSERT INTO pending_operations(id,action,forge_mod_id,forge_version_id,mod_name,metadata,archive_path,source,source_url) VALUES(?1,'install',20,200,'Legacy D',?2,?3,'forge',?4)", rusqlite::params![dep.id,dep.metadata,dep.archive_path,dep.source_url]).unwrap();
    }
    let id = request(&app);
    approve(&mut app, id).await;
    let db = app.db.lock();
    let request = db.get_mod_request(id).unwrap().unwrap();
    assert_eq!(
        request.status, "pending",
        "reuse without captured evidence is not preparation"
    );
    assert!(request.resolved_by.is_none());
    assert!(db.get_request_status_log(id).unwrap().is_empty());
    assert_eq!(db.list_pending_ops().unwrap().len(), 1);
    assert_eq!(
        db.list_pending_ops()
            .unwrap()
            .into_iter()
            .find(|op| op.id == dep.id)
            .unwrap()
            .metadata,
        dep.metadata
    );
}

#[actix_web::test]
async fn fix1_f1_independent_root_survives_cascade() {
    cascade_ownership("independent").await;
}
#[actix_web::test]
async fn fix1_f1_promoted_root_survives_cascade() {
    cascade_ownership("promoted").await;
}
#[actix_web::test]
async fn fix1_f1_parent_pin_survives_missing_reverse() {
    cascade_ownership("missing_reverse").await;
}
#[actix_web::test]
async fn fix1_f1_ambiguous_legacy_survives_cascade() {
    cascade_ownership("legacy").await;
}
#[actix_web::test]
async fn fix1_f1_last_auto_dependency_is_collected() {
    cascade_ownership("last_auto").await;
}

#[actix_web::test]
async fn fix1_f4_reopen_replaces_current_decision_not_history() {
    let mut app = fixture(200).await;
    let id = request(&app);
    let b = {
        let db = app.db.lock();
        let b = db.get_user_by_username("manager").unwrap().unwrap().id;
        db.create_role(
            "both",
            "Both",
            &[
                Permission::RequestsResolve,
                Permission::ModsInstall,
                Permission::QueueManage,
            ],
        )
        .unwrap();
        db.update_user_role(b, "both").unwrap();
        b
    };
    app.login_as("resolver", "pass").await;
    let csrf = app.csrf_token_from("/quma/").await;
    assert_eq!(
        app.post_form_hx(
            &format!("/quma/api/requests/{id}/resolve"),
            &format!("csrf_token={csrf}&action=reject&comment=original-reason")
        )
        .await
        .status(),
        StatusCode::OK
    );
    let original = app.db.lock().get_mod_request(id).unwrap().unwrap();
    app.login_as("manager", "pass").await;
    let csrf = app.csrf_token_from("/quma/").await;
    assert_eq!(
        app.post_form_hx(
            &format!("/quma/api/requests/{id}/reopen"),
            &format!("csrf_token={csrf}")
        )
        .await
        .status(),
        StatusCode::OK
    );
    let reopened = app.db.lock().get_mod_request(id).unwrap().unwrap();
    assert!(
        reopened.resolved_by.is_none()
            && reopened.resolve_comment.is_none()
            && reopened.resolved_at.is_none()
    );
    let response = app
        .post_form_hx(
            &format!("/quma/api/requests/{id}/resolve"),
            &format!("csrf_token={csrf}&action=approve&comment=new-reason"),
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let html = String::from_utf8(read_body(response).await.to_vec()).unwrap();
    let current = app.db.lock().get_mod_request(id).unwrap().unwrap();
    assert_eq!(current.resolved_by, Some(b));
    assert_eq!(current.resolve_comment.as_deref(), Some("new-reason"));
    assert!(
        html.contains("awaiting installation")
            && !html.contains(&format!("<tbody id=\"request-{id}\""))
    );
    let response = app.get("/quma/api/requests/tab?status=queued").await;
    let row_html = String::from_utf8(read_body(response).await.to_vec()).unwrap();
    assert!(
        row_html.contains("manager")
            && row_html.contains("new-reason")
            && !row_html.contains("original-reason")
    );
    let history = app.db.lock().get_request_status_log(id).unwrap();
    assert!(history
        .iter()
        .any(|entry| entry.changed_by == original.resolved_by
            && entry.comment.as_deref() == Some("original-reason")));
    assert!(history.iter().any(|entry| entry.changed_by == Some(b)
        && entry.to_status == "queued"
        && entry.comment.as_deref() == Some("new-reason")));
}

#[actix_web::test]
async fn fix1_f4_cancel_reject_records_the_rejecting_actor() {
    let mut app = fixture(200).await;
    let id = request(&app);
    approve(&mut app, id).await;
    let (actor, row) = {
        let db = app.db.lock();
        let actor = db.get_user_by_username("manager").unwrap().unwrap().id;
        db.create_role(
            "rejector",
            "Rejector",
            &[Permission::QueueManage, Permission::RequestsResolve],
        )
        .unwrap();
        db.update_user_role(actor, "rejector").unwrap();
        (actor, db.list_pending_ops().unwrap()[0].id)
    };
    app.login_as("manager", "pass").await;
    let csrf = app.csrf_token_from("/quma/").await;
    let response = app
        .post_form(
            &format!("/quma/queue/{row}/cancel-reject"),
            &format!("csrf_token={csrf}&request_id={id}"),
        )
        .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let db = app.db.lock();
    let current = db.get_mod_request(id).unwrap().unwrap();
    assert_eq!(current.status, "rejected");
    assert_eq!(current.resolved_by, Some(actor));
    assert_eq!(
        current.resolve_comment.as_deref(),
        Some("Unstaged and rejected")
    );
    let history = db.get_request_status_log(id).unwrap();
    assert_eq!(history.last().unwrap().changed_by, Some(actor));
    assert_ne!(history.first().unwrap().changed_by, Some(actor));
}

#[actix_web::test]
async fn fix1_f3_unpinned_history_does_not_claim_reinstall_matches() {
    use spt_quartermaster::db::requests::RequestStatus;
    let mut app = fixture(200).await;
    let id = request(&app);
    app.db
        .lock()
        .transition_request_status(
            id,
            &[RequestStatus::Pending],
            RequestStatus::Installed,
            None,
            Some("Legacy fulfillment"),
        )
        .unwrap();
    app.login_as("player", "pass").await;
    let response = app.get("/quma/api/requests/tab?status=completed").await;
    assert!(String::from_utf8(read_body(response).await.to_vec())
        .unwrap()
        .contains("no longer installed"));
    app.db
        .lock()
        .insert_mod(
            Some(42),
            Some(999),
            "Reinstalled",
            None,
            "different",
            "forge",
            None,
            None,
        )
        .unwrap();
    let response = app.get("/quma/api/requests/tab?status=completed").await;
    let html = String::from_utf8(read_body(response).await.to_vec()).unwrap();
    assert!(
        html.contains("original version unknown"),
        "unknown historical pin is not a verified installed match"
    );
    assert_eq!(
        app.db.lock().get_mod_request(id).unwrap().unwrap().status,
        "installed"
    );
}

#[actix_web::test]
async fn fix1_f5_native_forms_and_post_redirect_get() {
    let mut app = fixture(200).await;
    let id = request(&app);
    app.login_as("resolver", "pass").await;
    let response = app.get("/quma/api/mods/requests").await;
    let html = String::from_utf8(read_body(response).await.to_vec()).unwrap();
    let forms = regex::Regex::new(r#"(?s)<form\b[^>]*>"#).unwrap();
    let actions = regex::Regex::new(r#"hx-post="([^"]+)""#).unwrap();
    for form in forms.find_iter(&html) {
        if let Some(action) = actions.captures(form.as_str()) {
            assert!(
                form.as_str().contains("method=\"post\""),
                "request forms need a safe native POST method"
            );
            assert!(
                form.as_str()
                    .contains(&format!("action=\"{}\"", &action[1])),
                "native action must match the enhancement"
            );
        }
    }
    let csrf = app.csrf_token_from("/quma/").await;
    let response = app
        .post_form(
            &format!("/quma/api/requests/{id}/resolve"),
            &format!("csrf_token={csrf}&action=approve&comment=native-decision"),
        )
        .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let location = response
        .headers()
        .get("Location")
        .unwrap()
        .to_str()
        .unwrap();
    assert!(
        location == "/quma/mods?tab=requests&request_status=pending",
        "native navigation must have a clean same-origin destination"
    );
    assert_eq!(app.db.lock().get_request_status_log(id).unwrap().len(), 1);
    let response = app.get("/quma/mods").await;
    let page = String::from_utf8(read_body(response).await.to_vec()).unwrap();
    assert!(page.contains("<html") && page.contains("awaiting installation"));
    assert!(app
        .post_form(
            &format!("/quma/api/requests/{id}/resolve"),
            &format!("csrf_token={csrf}&action=approve")
        )
        .await
        .status()
        .is_client_error());
    assert_eq!(app.db.lock().get_request_status_log(id).unwrap().len(), 1);
}

#[test]
fn fix1_f6_combined_rejection_has_explicit_single_scope() {
    queue_inspection::inspected(
        "fix1_f6_combined_rejection_has_explicit_single_scope",
        || {
            actix_web::rt::System::new().block_on(async {
                for case in ["queue_only", "zero", "single", "multiple", "changed"] {
                    let mut app = fixture(200).await;
                    let id = request(&app);
                    approve(&mut app, id).await;
                    let row = app.db.lock().list_pending_ops().unwrap()[0].id;
                    if case == "multiple" {
                        let second = request(&app);
                        approve(&mut app, second).await;
                    }
                    if case == "zero" {
                        let db = app.db.lock();
                        db.conn()
                            .execute("DELETE FROM request_queue_links WHERE request_id=?1", [id])
                            .unwrap();
                        db.update_pending_op_metadata(
                            row,
                            &format!(r#"{{"version":"1.0","dependencies":[],"request_id":{id}}}"#),
                        )
                        .unwrap();
                    }
                    if case != "queue_only" {
                        let db = app.db.lock();
                        let actor = db.get_user_by_username("manager").unwrap().unwrap().id;
                        db.create_role(
                            "both",
                            "Both",
                            &[Permission::QueueManage, Permission::RequestsResolve],
                        )
                        .unwrap();
                        db.update_user_role(actor, "both").unwrap();
                    }
                    app.login_as("manager", "pass").await;
                    let response = app.get("/quma/api/queue/content").await;
                    let html = String::from_utf8(read_body(response).await.to_vec()).unwrap();
                    assert_eq!(
                        html.contains("/cancel-reject"),
                        matches!(case, "single" | "changed"),
                        "{case}: use actual eligible recipients and both permissions"
                    );
                    assert!(
                        html.contains(&format!("/quma/queue/{row}/cancel\"")),
                        "ordinary manager unstage remains available"
                    );
                    if case == "changed" {
                        // Another eligible requester joins after the single-recipient confirmation was rendered.
                        let second = request(&app);
                        approve(&mut app, second).await;
                        app.login_as("manager", "pass").await;
                    }
                    let intended = id;
                    let csrf = app.csrf_token_from("/quma/").await;
                    let response = app
                        .post_form(
                            &format!("/quma/queue/{row}/cancel-reject"),
                            &format!("csrf_token={csrf}&request_id={intended}"),
                        )
                        .await;
                    if case == "single" {
                        assert_eq!(response.status(), StatusCode::SEE_OTHER);
                        assert_eq!(
                            app.db.lock().get_mod_request(id).unwrap().unwrap().status,
                            "rejected"
                        );
                    } else {
                        assert!(
                            response.status().is_client_error(),
                            "{case}: scope mismatch must not mutate"
                        );
                        assert_eq!(
                            app.db.lock().get_mod_request(id).unwrap().unwrap().status,
                            "queued"
                        );
                        assert_eq!(app.db.lock().list_pending_ops().unwrap()[0].id, row);
                        if case == "multiple" {
                            {
                                let db = app.db.lock();
                                db.update_user_role(
                                    db.get_user_by_username("manager").unwrap().unwrap().id,
                                    "manager",
                                )
                                .unwrap();
                            }
                            app.login_as("manager", "pass").await;
                            let csrf = app.csrf_token_from("/quma/").await;
                            assert_eq!(
                                app.post_form(
                                    &format!("/quma/queue/{row}/cancel"),
                                    &format!("csrf_token={csrf}")
                                )
                                .await
                                .status(),
                                StatusCode::SEE_OTHER
                            );
                            let db = app.db.lock();
                            assert!(db
                                .list_mod_requests(
                                    None,
                                    db.get_user_by_username("player").unwrap().unwrap().id
                                )
                                .unwrap()
                                .iter()
                                .all(|r| r.request.status == "pending"));
                        }
                    }
                }
            });
        },
    );
}

#[actix_web::test]
async fn fix1_f7_named_disclosure_and_f8_immediate_feedback() {
    let mut app = fixture(200).await;
    let id = request(&app);
    app.login_as("resolver", "pass").await;
    let response = app.get("/quma/api/mods/requests").await;
    let html = String::from_utf8(read_body(response).await.to_vec()).unwrap();
    assert!(
        html.contains(&format!("id=\"request-toggle-{id}\""))
            && html.contains("aria-expanded=\"false\"")
    );
    assert!(html.contains(&format!("aria-controls=\"detail-{id}\"")));
    assert!(!html.contains("class=\"request-row\" onclick="));
    let csrf = app.csrf_token_from("/quma/").await;
    let response = app
        .post_form_hx(
            &format!("/quma/api/requests/{id}/resolve"),
            &format!("csrf_token={csrf}&action=approve"),
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let html = String::from_utf8(read_body(response).await.to_vec()).unwrap();
    assert!(html.contains("Pending (0)") && html.contains("Awaiting installation (1)"));
    assert!(html.contains("1.0") && html.contains("420") && html.contains("awaiting installation"));
    assert!(
        !html.contains(&format!("<tbody id=\"request-{id}\"")),
        "approved row must leave Pending immediately"
    );
    assert!(!html.contains("View batch"));
}

#[actix_web::test]
async fn fix1_f8_exact_installed_does_not_download_unused_archive() {
    let mut app = fixture(503).await;
    let id = request(&app);
    app.db
        .lock()
        .insert_mod(
            Some(42),
            Some(420),
            "Exact target",
            None,
            "1.0",
            "forge",
            None,
            None,
        )
        .unwrap();
    approve(&mut app, id).await;
    assert_eq!(
        app.db.lock().get_mod_request(id).unwrap().unwrap().status,
        "installed"
    );
    assert!(app
        ._mock_server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .all(|r| r.url.path() != "/archive"));
}

#[actix_web::test]
async fn fix1_f8_wrong_installed_target_has_actionable_feedback() {
    let mut app = fixture(200).await;
    let id = request(&app);
    app.db
        .lock()
        .insert_mod(
            Some(42),
            Some(419),
            "Old target",
            None,
            "old",
            "forge",
            None,
            None,
        )
        .unwrap();
    let html = approve(&mut app, id).await;
    assert!(
        html.contains("explicit update"),
        "an identical retry cannot fix a wrong installed target"
    );
    app.login_as("player", "pass").await;
    let response = app.get("/quma/api/requests/tab?status=pending").await;
    let html = String::from_utf8(read_body(response).await.to_vec()).unwrap();
    assert!(html.contains("explicit update") && !html.contains("View batch"));
}

#[actix_web::test]
async fn fix1_f8_reused_target_conflict_has_actionable_feedback() {
    use spt_quartermaster::db::users::QueueAction;
    let mut app = graph_fixture(200, true, false).await;
    library_stage(&app, 20).await;
    let id = request(&app);
    {
        let db = app.db.lock();
        let dependency = db
            .get_pending_op_by_forge_id(20, QueueAction::Install)
            .unwrap()
            .unwrap();
        let mut metadata: serde_json::Value =
            serde_json::from_str(dependency.metadata.as_deref().unwrap()).unwrap();
        metadata["version"] = serde_json::json!("different-label");
        db.update_pending_op_metadata(dependency.id, &metadata.to_string())
            .unwrap();
    }
    let html = approve(&mut app, id).await;
    assert!(
        html.contains("conflicting work") && html.contains("queue manager"),
        "existing queued target mismatches require resolving that work, not retrying a download"
    );
    let record = app.db.lock().get_mod_request(id).unwrap().unwrap();
    assert_eq!(record.status, "pending");
    assert_eq!(record.stage_failure_kind.as_deref(), Some("conflict"));
    assert!(record.resolved_by.is_none());
    assert!(!html.contains("artifact_sha256") && !html.contains(".zip"));
    app.login_as("player", "pass").await;
    let response = app.get("/quma/api/requests/tab?status=pending").await;
    let html = String::from_utf8(read_body(response).await.to_vec()).unwrap();
    assert!(html.contains("conflicting work") && !html.contains("View batch"));
}

#[actix_web::test]
async fn fix3_request_controls_have_stable_identity_and_hidden_disclosures() {
    let mut app = fixture(200).await;
    let ids = [
        seed_state_request(&app, 42, false),
        seed_state_request(&app, 43, false),
        seed_state_request(&app, 46, false),
    ];
    app.login_as("resolver", "pass").await;
    let response = app.get("/quma/api/mods/requests").await;
    assert_eq!(response.status(), StatusCode::OK);
    let html = String::from_utf8(read_body(response).await.to_vec()).unwrap();
    for id in ids {
        assert!(html.contains(&format!(
            "id=\"request-requester-link-{id}\" href=\"/quma/profiles/player\""
        )));
        assert!(html.contains(&format!("id=\"detail-{id}\" hidden")));
        assert!(html.contains(&format!("id=\"vote-comment-{id}\" hidden")));
        for control in [
            "request-vote-comment-toggle",
            "request-history-toggle",
            "request-approve",
            "request-reject",
        ] {
            assert_eq!(html.matches(&format!("id=\"{control}-{id}\"")).count(), 1);
        }
    }
}

#[actix_web::test]
async fn workbench_request_phase_is_a_native_deep_link() {
    use spt_quartermaster::db::requests::RequestStatus;
    let mut app = fixture(200).await;
    seed_state_request(&app, 44, false);
    let history = seed_state_request(&app, 45, false);
    app.db
        .lock()
        .transition_request_status(
            history,
            &[RequestStatus::Pending],
            RequestStatus::Rejected,
            None,
            None,
        )
        .unwrap();
    app.login_as("player", "pass").await;

    let selected = app
        .get("/quma/mods?tab=requests&request_status=completed&q=kept+query&status=updates")
        .await;
    assert_eq!(selected.status(), StatusCode::OK);
    let html = String::from_utf8(read_body(selected).await.to_vec()).unwrap();
    assert!(html.contains("data-request-status=\"completed\"") && html.contains("Fixture 45"));
    assert!(!html.contains("Fixture 44"));
    let link = html
        .split("id=\"request-tab-pending\"")
        .nth(1)
        .unwrap()
        .split('>')
        .next()
        .unwrap()
        .replace("&#38;", "&")
        .replace("&amp;", "&");
    assert!(
        link.contains(
            "href=\"/quma/mods?tab=requests&request_status=pending&q=kept+query&status=updates\""
        ),
        "both request phase and separate library filter should survive native navigation"
    );

    let fallback = app
        .get("/quma/mods?tab=requests&request_status=other")
        .await;
    assert_eq!(fallback.status(), StatusCode::OK);
    let html = String::from_utf8(read_body(fallback).await.to_vec()).unwrap();
    assert!(html.contains("data-request-status=\"pending\"") && html.contains("Fixture 44"));
}

#[actix_web::test]
async fn workbench_vote_actions_have_names_and_state() {
    let mut app = fixture(200).await;
    let id = seed_state_request(&app, 44, false);
    app.login_as("player", "pass").await;
    let response = app.get("/quma/mods?tab=requests").await;
    assert_eq!(response.status(), StatusCode::OK);
    let html = String::from_utf8(read_body(response).await.to_vec()).unwrap();
    for (action, name) in [
        ("upvote", "Upvote"),
        ("downvote", "Downvote"),
        ("vote-comment-toggle", "Add a vote comment"),
    ] {
        let marker = format!("id=\"request-{action}-{id}\"");
        let attrs = html
            .split(&marker)
            .nth(1)
            .unwrap()
            .split('>')
            .next()
            .unwrap();
        assert!(
            attrs.contains(&format!("aria-label=\"{name}\"")),
            "{action} needs a meaningful name"
        );
        if action == "vote-comment-toggle" {
            assert!(attrs.contains("aria-expanded=\"false\""));
            assert!(attrs.contains(&format!("aria-controls=\"vote-comment-{id}\"")));
        } else {
            assert!(attrs.contains("aria-pressed=\"false\""));
        }
    }
}

#[actix_web::test]
async fn workbench_two_htmx_votes_keep_sidebar_logout_usable() {
    let mut app = fixture(200).await;
    let ids = [
        seed_state_request(&app, 44, false),
        seed_state_request(&app, 45, false),
    ];
    app.login_as("player", "pass").await;
    let response = app.get("/quma/mods?tab=requests").await;
    let html = String::from_utf8(read_body(response).await.to_vec()).unwrap();
    let original =
        common::extract_csrf_token(html.split("action=\"/quma/logout\"").nth(1).unwrap()).unwrap();
    let mut sidebar = original.clone();
    let mut csrf = original;
    for id in ids {
        let response = app
            .post_form_hx(
                &format!("/quma/api/requests/{id}/vote"),
                &format!("csrf_token={csrf}&upvote=true"),
            )
            .await;
        assert_eq!(response.status(), StatusCode::OK);
        let fragment = String::from_utf8(read_body(response).await.to_vec()).unwrap();
        if let Some(token) = fragment.split("id=\"sidebar-logout-csrf\"").nth(1) {
            assert!(token
                .split('>')
                .next()
                .unwrap()
                .contains("hx-swap-oob=\"outerHTML\""));
            sidebar = common::extract_csrf_token(token).unwrap();
        }
        csrf = common::extract_csrf_token(&fragment).unwrap();
    }
    let logout = app
        .post_form("/quma/logout", &format!("csrf_token={sidebar}"))
        .await;
    assert_eq!(
        logout.status(),
        StatusCode::SEE_OTHER,
        "sidebar must still be usable without another GET"
    );
    let private = app.get("/quma/mods?tab=requests").await;
    assert_eq!(private.status(), StatusCode::SEE_OTHER);
    assert_eq!(private.headers().get("location").unwrap(), "/quma/login");
}

#[actix_web::test]
async fn fix2_n3_retained_create_token_follows_two_bulk_posts() {
    let mut app = fixture(200).await;
    seed_state_request(&app, 44, true);
    app.login_as("resolver", "pass").await;
    let response = app.get("/quma/api/mods/requests").await;
    let html = String::from_utf8(read_body(response).await.to_vec()).unwrap();
    let token_from = |html: &str| {
        html.split("name=\"csrf_token\" value=\"")
            .nth(1)
            .unwrap()
            .split('"')
            .next()
            .unwrap()
            .to_owned()
    };
    let mut retained = token_from(html.split("id=\"request-create-form\"").nth(1).unwrap());
    let mut action_token = retained.clone();
    for _ in 0..2 {
        let response = app
            .post_form_hx(
                "/quma/api/requests/install-all",
                &format!("csrf_token={action_token}"),
            )
            .await;
        assert_eq!(response.status(), StatusCode::OK);
        let html = String::from_utf8(read_body(response).await.to_vec()).unwrap();
        // Model only the response's explicit OOB hidden-input update; never GET a fresh token.
        if let Some(oob) = html.split("id=\"request-create-csrf\"").nth(1) {
            assert!(oob
                .split('>')
                .next()
                .unwrap()
                .contains("hx-swap-oob=\"outerHTML\""));
            retained = token_from(oob);
        }
        action_token = token_from(&html);
        assert!(
            !html.contains("id=\"request-create-form\""),
            "bulk must keep the live form and its draft"
        );
    }
    let response = app
        .post_form_hx(
            "/quma/api/requests",
            &format!("csrf_token={retained}&forge_mod_id=42&reason=retained+draft"),
        )
        .await;
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "retained create token must survive two accepted bulk rotations"
    );
    let db = app.db.lock();
    assert!(db
        .list_mod_requests(None, 1)
        .unwrap()
        .iter()
        .any(|r| r.request.forge_mod_id == 42
            && r.request.reason.as_deref() == Some("retained draft")));
}

#[actix_web::test]
async fn fix2_f8_early_failures_have_visible_ids_hx() {
    check_early_bulk_results(true).await;
}

#[actix_web::test]
async fn fix2_f8_early_failures_have_visible_ids_native() {
    check_early_bulk_results(false).await;
}

async fn check_early_bulk_results(enhanced: bool) {
    let mut app = fixture(200).await;
    let fetch = seed_state_request(&app, 44, true);
    let unavailable = seed_state_request(&app, 45, true);
    let gone = seed_state_request(&app, 46, true);
    assert_eq!(
        app.db.lock().list_approved_request_ids().unwrap(),
        [fetch, unavailable, gone]
    );
    let db_path = app.dirs().db_path();
    Mock::given(method("GET"))
        .and(path("/mod/44/versions"))
        .respond_with(move |_: &wiremock::Request| {
            spt_quartermaster::db::Database::open(&db_path)
                .unwrap()
                .conn()
                .execute("DELETE FROM mod_requests WHERE id=?1", [gone])
                .unwrap();
            ResponseTemplate::new(503)
        })
        .mount(&app._mock_server)
        .await;
    Mock::given(method("GET"))
        .and(path("/mod/45/versions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"data":[]})))
        .mount(&app._mock_server)
        .await;
    app.login_as("resolver", "pass").await;
    let csrf = app.csrf_token_from("/quma/").await;
    let form = format!("csrf_token={csrf}");
    let response = if enhanced {
        app.post_form_hx("/quma/api/requests/install-all", &form)
            .await
    } else {
        app.post_form("/quma/api/requests/install-all", &form).await
    };
    assert_eq!(response.status(), StatusCode::OK);
    let html = String::from_utf8(read_body(response).await.to_vec()).unwrap();
    let visible = regex::Regex::new(r"<[^>]+>")
        .unwrap()
        .replace_all(&html, "");
    for id in [fetch, unavailable, gone] {
        assert!(
            visible.contains(&format!("Request #{id}:")),
            "every early outcome needs visible identity, not an HTML attribute"
        );
    }
    assert!(
        visible.contains("Could not fetch")
            && visible.contains("No compatible pinned target")
            && visible.contains("Request disappeared")
    );
    assert!(
        !visible.contains("version 420")
            && !visible.contains("queued-")
            && !visible.contains("artifact_sha256")
    );
    assert_eq!(html.contains("<!DOCTYPE html>"), !enhanced);
    assert!(app.db.lock().list_pending_ops().unwrap().is_empty());
}

#[actix_web::test]
async fn fix1_f8_bulk_returns_each_outcome() {
    for enhanced in [true, false] {
        check_bulk_outcomes(enhanced).await;
    }
}

async fn check_bulk_outcomes(enhanced: bool) {
    use spt_quartermaster::db::requests::RequestStatus;
    let mut app = graph_fixture(200, true, false).await;
    let good = request(&app);
    let bad = {
        let db = app.db.lock();
        let user = db.get_user_by_username("player").unwrap().unwrap().id;
        let bad = db
            .create_mod_request(user, 43, "Unavailable Q", None, None, "unknown", None)
            .unwrap();
        for id in [good, bad] {
            db.transition_request_status(
                id,
                &[RequestStatus::Pending],
                RequestStatus::Approved,
                None,
                None,
            )
            .unwrap();
        }
        bad
    };
    Mock::given(method("GET"))
        .and(path("/archive/43"))
        .respond_with(ResponseTemplate::new(503))
        .with_priority(1)
        .mount(&app._mock_server)
        .await;
    app.login_as("resolver", "pass").await;
    let csrf = app.csrf_token_from("/quma/").await;
    let body = format!("csrf_token={csrf}");
    let response = if enhanced {
        app.post_form_hx("/quma/api/requests/install-all", &body)
            .await
    } else {
        app.post_form("/quma/api/requests/install-all", &body).await
    };
    assert_eq!(response.status(), StatusCode::OK);
    let html = String::from_utf8(read_body(response).await.to_vec()).unwrap();
    assert_eq!(html.contains("<!DOCTYPE html>"), !enhanced);
    assert!(
        html.contains(&format!("data-request-result=\"{good}\""))
            && html.contains(&format!("data-request-result=\"{bad}\"")),
        "bulk result must identify each eligible request"
    );
    assert!(html.contains("Unavailable Q") && html.contains("failed") && html.contains("1.0"));
    assert!(html.contains("Needs staging (1)") && html.contains("Awaiting installation (1)"));
    assert!(
        !html.contains("View batch")
            && !html.contains("queued-")
            && !html.contains("artifact_sha256")
    );
}

#[test]
fn workbench_request_fulfilled_history() {
    queue_inspection::inspected("workbench_request_fulfilled_history", || {
        actix_web::rt::System::new().block_on(assert_fulfilled_request_history());
    });
}

async fn assert_fulfilled_request_history() {
    let mut app = fixture(200).await;
    let id = request(&app);
    let mod_id = app
        .db
        .lock()
        .insert_mod(
            Some(42),
            Some(420),
            "Requested mod",
            None,
            "1.0",
            "forge",
            None,
            None,
        )
        .unwrap();
    approve(&mut app, id).await;
    assert_eq!(
        app.db.lock().get_mod_request(id).unwrap().unwrap().status,
        "installed"
    );
    let config = app.app_state.config_cloned();
    let guard = spt_quartermaster::server_transition::acquire(app.dirs())
        .await
        .unwrap();
    let prepared = spt_quartermaster::server_transition::prepare_update(
        guard,
        &config,
        app.dirs(),
        app.app_state.container_mgr.as_deref(),
        None,
    )
    .await
    .unwrap();
    spt_quartermaster::ops::remove_mod_by_id(
        &prepared,
        &app.db.lock(),
        app.dirs(),
        &config,
        mod_id,
    )
    .unwrap();
    assert_eq!(
        app.db.lock().get_mod_request(id).unwrap().unwrap().status,
        "installed"
    );
    assert!(!app.db.lock().has_active_request_for_mod(42).unwrap());
    {
        use spt_quartermaster::db::requests::RequestStatus;
        let db = app.db.lock();
        let user = db.get_user_by_username("player").unwrap().unwrap();
        let rejected = db
            .create_mod_request(
                user.id,
                599,
                "Rejected fixture",
                None,
                None,
                "unknown",
                None,
            )
            .unwrap();
        assert!(db
            .transition_request_status(
                rejected,
                &[RequestStatus::Pending],
                RequestStatus::Rejected,
                None,
                None,
            )
            .unwrap());
    }
    app.login_as("player", "pass").await;
    let response = app.get("/quma/api/requests/tab?status=completed").await;
    assert_eq!(response.status(), StatusCode::OK);
    let html = String::from_utf8(read_body(response).await.to_vec()).unwrap();
    assert!(html.contains("data-request-status=\"completed\"") && html.contains("History (2)"));
    let outcomes: Vec<_> = html
        .split("<td class=\"request-outcome\">")
        .skip(1)
        .map(|cell| cell.split_once("</td>").unwrap().0)
        .collect();
    assert_eq!(outcomes.len(), 2);
    assert!(outcomes
        .iter()
        .any(|cell| cell.contains("Previously fulfilled") && cell.contains("no longer installed")));
    assert!(outcomes.iter().any(|cell| cell.contains("Rejected")));
    assert_eq!(html.matches("colspan=\"5\"").count(), 2);
    assert!(!html.contains("View batch") && !html.contains("Approve &amp; stage"));
}
