use super::*;
use actix_web::{http::StatusCode, test::read_body};

#[test]
#[ignore = "isolated manual browser: private per-run cwd, native/HX stage and confirmed Apply"]
fn workbench_browser_fix1_feedback() {
    queue_inspection::inspected("feedback::workbench_browser_fix1_feedback", || {
        actix_web::rt::System::new().block_on(async {
        assert!(std::env::current_dir().unwrap().file_name().unwrap().to_string_lossy().starts_with("task-4-fix1-browser-run-"));
        let app=updates_app_inner(true).await;
        let relative="SPT/user/mods/mod-42/payload";
        let live=app.dirs().mod_overlay().join(relative);
        std::fs::create_dir_all(live.parent().unwrap()).unwrap();
        std::fs::write(&live,b"old local payload").unwrap();
        let hash=format!("{:032x}",xxhash_rust::xxh3::xxh3_128(b"old local payload"));
        app.db.lock().insert_file(1,relative,Some(&hash),Some(17)).unwrap();
        let (server,port)=app.serve_loopback().await;
        let ready=serde_json::json!({"url":format!("http://127.0.0.1:{port}"),"database":app.dirs().db_path()});
        std::fs::write("task-4-fix1-browser-ready.json",ready.to_string()).unwrap();
        let stop=std::path::Path::new("task-4-fix1-browser.stop");
        let deadline=tokio::time::Instant::now()+std::time::Duration::from_secs(900);
        while !stop.exists() && tokio::time::Instant::now()<deadline {tokio::time::sleep(std::time::Duration::from_millis(200)).await;}
        server.stop(true).await;
        assert!(stop.exists(),"browser fixture timed out");
        let phase=std::fs::read_to_string(stop).unwrap();
        let db=app.db.lock();let local=db.get_mod(1).unwrap().unwrap();let pending=db.list_pending_ops().unwrap();
        let result=serde_json::json!({"phase":phase.trim(),"installed_version":local.version,"installed_pin":local.forge_version_id,"pending_pins":pending.iter().map(|p|p.forge_version_id).collect::<Vec<_>>(),"disabled_version":db.get_mod(2).unwrap().unwrap().version});
        std::fs::write("task-4-fix1-browser-result.json",result.to_string()).unwrap();
        assert_eq!(db.get_mod(2).unwrap().unwrap().version,"1.0");
        if phase.trim()=="green" {
            assert_eq!(local.forge_version_id,Some(420));assert_eq!(local.version,"2.0");assert!(pending.is_empty());
            assert_eq!(std::fs::read(live).unwrap(),b"payload 42");
        } else {
            assert_eq!(phase.trim(),"red");assert_eq!(local.version,"1.0");assert_eq!(pending.len(),1);assert_eq!(pending[0].forge_version_id,Some(420));
            assert_eq!(std::fs::read(live).unwrap(),b"old local payload");
        }
    })
    });
}

fn recommendation(id: i64) -> serde_json::Value {
    serde_json::json!({"current_version":{"id":1,"mod_id":id,"name":"Provider supplied name","version":"1.0"},"recommended_version":{"id":id*10,"version":"2.0"},"update_reason":"recommended"})
}
fn offered(id: i64, version_id: i64, version: &str) -> String {
    serde_json::json!({"local_id":id,"version_id":version_id,"version":version}).to_string()
}
async fn updates_app() -> TestApp {
    updates_app_inner(false).await
}
async fn updates_app_inner(managed: bool) -> TestApp {
    let server = provider(serde_json::json!([])).await;
    Mock::given(method("GET")).and(path("/mod/42/versions")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"data":[{"id":420,"version":"2.0","link":format!("{}/archive/42",server.uri())},{"id":421,"version":"3.0","link":format!("{}/archive/42",server.uri())}]}))).with_priority(1).mount(&server).await;
    Mock::given(method("GET")).and(path("/mods/updates")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"data":{"spt_version":"3.10.0","updates":[recommendation(42),recommendation(42),recommendation(43)],"blocked_updates":[],"up_to_date":[],"incompatible_with_spt":[]}}))).mount(&server).await;
    let builder = TestAppBuilder::new()
        .with_user("admin", "password", "admin")
        .with_mod(42, "Local FortyTwo", "1.0")
        .with_mod(43, "Disabled local", "1.0")
        .with_mock_server(server);
    let builder = if managed {
        builder.with_managed_container("stopped")
    } else {
        builder
    };
    let mut app = builder.build().await;
    version_file(&app);
    app.db.lock().set_mod_disabled(2, true).unwrap();
    app.app_state.config.write().update_disabled_mods = false;
    app.db
        .lock()
        .insert_mod(
            None,
            None,
            "Unsupported local",
            None,
            "1.0",
            "file",
            None,
            None,
        )
        .unwrap();
    app.login_as("admin", "password").await;
    app
}

#[actix_web::test]
async fn workbench_update_fix1_f11_offered_pin() {
    let mut app = updates_app().await;
    let html = String::from_utf8(
        read_body(app.get("/quma/api/mods/updates-carousel").await)
            .await
            .to_vec(),
    )
    .unwrap();
    assert!(html.contains("2.0"));
    let csrf = app.csrf_token_from("/quma/mods").await;
    let response = app
        .post_form(
            "/quma/mods/1/update",
            &format!(
                "csrf_token={csrf}&target={}",
                urlencoding::encode(&offered(1, 420, "2.0"))
            ),
        )
        .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let rows = app.db.lock().list_pending_ops().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(
        rows[0].forge_version_id,
        Some(420),
        "F11 the offered recommendation must not turn into the highest compatible id"
    );
    assert!(
        html.contains("name=\"target\""),
        "the actual carousel must carry the offered pin"
    );
}
#[actix_web::test]
async fn workbench_update_fix1_f11_disabled_during_preparation() {
    let mut app = updates_app().await;
    let db = app.db.clone();
    Mock::given(method("GET"))
        .and(path("/mod/42"))
        .respond_with(move |_: &wiremock::Request| {
            db.lock().set_mod_disabled(1, true).unwrap();
            ResponseTemplate::new(200).set_body_json(
                serde_json::json!({"data":{"id":42,"name":"Mod 42","slug":"mod-42"}}),
            )
        })
        .with_priority(1)
        .mount(&app._mock_server)
        .await;
    let csrf = app.csrf_token_from("/quma/mods").await;
    app.post_form(
        "/quma/mods/1/update",
        &format!(
            "csrf_token={csrf}&target={}",
            urlencoding::encode(&offered(1, 420, "2.0"))
        ),
    )
    .await;
    assert!(app.db.lock().get_mod(1).unwrap().unwrap().disabled);
    assert!(app.db.lock().list_pending_ops().unwrap().is_empty(),"F11 eligibility must survive preparation, not be recaptured after the root became disabled");
}

#[actix_web::test]
async fn workbench_update_fix1_f11_disabled_explicitly_enabled() {
    for bound in [false, true] {
        let mut app = updates_app().await;
        app.app_state.config.write().update_disabled_mods = true;
        let csrf = app.csrf_token_from("/quma/mods").await;
        let target = if bound {
            format!("&target={}", urlencoding::encode(&offered(2, 430, "2.0")))
        } else {
            String::new()
        };
        app.post_form("/quma/mods/2/update", &format!("csrf_token={csrf}{target}"))
            .await;
        let rows = app.db.lock().list_pending_ops().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].forge_version_id, Some(430));
        assert!(app.db.lock().get_mod(2).unwrap().unwrap().disabled);
    }
}

#[actix_web::test]
async fn workbench_update_fix1_f11_stale_pin() {
    let mut app = updates_app().await;
    let csrf = app.csrf_token_from("/quma/mods").await;
    app.post_form(
        "/quma/mods/1/update",
        &format!(
            "csrf_token={csrf}&target={}",
            urlencoding::encode(&offered(1, 419, "old recommendation"))
        ),
    )
    .await;
    assert!(
        app.db.lock().list_pending_ops().unwrap().is_empty(),
        "F11 stale/unverified input must request refreshed selection, not substitute a target"
    );
    let html = String::from_utf8(read_body(app.get("/quma/mods/1").await).await.to_vec()).unwrap();
    assert!(html.to_lowercase().contains("refresh"));
}
#[actix_web::test]
async fn workbench_update_fix1_f11_disabled_pin() {
    let mut app = updates_app().await;
    let csrf = app.csrf_token_from("/quma/mods").await;
    app.post_form(
        "/quma/mods/2/update",
        &format!(
            "csrf_token={csrf}&target={}",
            urlencoding::encode(&offered(2, 430, "2.0"))
        ),
    )
    .await;
    assert!(
        app.db.lock().list_pending_ops().unwrap().is_empty(),
        "F11 an input pin cannot authorize an excluded disabled mod"
    );
}
#[actix_web::test]
async fn workbench_update_fix1_f11_bulk_eligible_identity() {
    for hx in [false, true] {
        let mut app = updates_app().await;
        let csrf = app.csrf_token_from("/quma/mods").await;
        let body = format!("csrf_token={csrf}");
        let response = if hx {
            app.post_form_hx("/quma/mods/update-all", &body).await
        } else {
            app.post_form("/quma/mods/update-all", &body).await
        };
        assert_eq!(response.status(), StatusCode::OK);
        let html = String::from_utf8(read_body(response).await.to_vec()).unwrap();
        let rows = app.db.lock().list_pending_ops().unwrap();
        assert_eq!(
            rows.len(),
            1,
            "F11 unexpected disabled provider entries must not be staged"
        );
        assert_eq!(rows[0].mod_name, "Local FortyTwo");
        assert_eq!(rows[0].forge_version_id, Some(420));
        assert_eq!(
            html.matches("Local FortyTwo:").count(),
            1,
            "one authoritative outcome per intended root"
        );
        assert!(!html.contains("Provider supplied name"));
        assert!(!html.contains("Unsupported local"));
        assert!(!html.contains("Disabled local"));
    }
}

#[actix_web::test]
async fn workbench_update_fix1_f11_current_source_is_not_failed() {
    let mut app = updates_app().await;
    app.db
        .lock()
        .insert_mod(
            None,
            None,
            "Current Github",
            None,
            "2.0",
            "url",
            Some("https://github.com/fixture/current/releases/download/v2.0/current.zip"),
            None,
        )
        .unwrap();
    Mock::given(method("GET")).and(path("/repos/fixture/current/releases/latest")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"tag_name":"v2.0","assets":[{"name":"current.zip","browser_download_url":format!("{}/archive/42",app._mock_server.uri())}]}))).mount(&app._mock_server).await;
    let csrf = app.csrf_token_from("/quma/mods").await;
    let html = String::from_utf8(
        read_body(
            app.post_form("/quma/mods/update-all", &format!("csrf_token={csrf}"))
                .await,
        )
        .await
        .to_vec(),
    )
    .unwrap();
    assert!(
        !html.contains("Current Github:"),
        "F11 an up-to-date local is not a failed offered update"
    );
}
#[actix_web::test]
async fn workbench_update_fix1_f11_selected_source_error() {
    let mut app = updates_app().await;
    let id = app
        .db
        .lock()
        .insert_mod(
            None,
            None,
            "Selected Github",
            None,
            "1.0",
            "url",
            Some("https://github.com/fixture/failing/releases/download/v1.0/failing.zip"),
            None,
        )
        .unwrap();
    Mock::given(method("GET"))
        .and(path("/repos/fixture/failing/releases/latest"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&app._mock_server)
        .await;
    let targets =
        serde_json::json!([{"local_id":id,"version_id":null,"version":"2.0"}]).to_string();
    let csrf = app.csrf_token_from("/quma/mods").await;
    let html = String::from_utf8(
        read_body(
            app.post_form_hx(
                "/quma/mods/update-all",
                &format!(
                    "csrf_token={csrf}&targets={}",
                    urlencoding::encode(&targets)
                ),
            )
            .await,
        )
        .await
        .to_vec(),
    )
    .unwrap();
    assert!(html.contains("Selected Github:"));
    assert!(
        html.contains("GitHub returned an error"),
        "F11 selected resolution failure must not be reported as no newer release"
    );
    assert!(app.db.lock().list_pending_ops().unwrap().is_empty());
}

#[actix_web::test]
async fn workbench_install_fix1_f12_addon_selected_feedback() {
    let mut app = updates_app().await;
    Mock::given(method("GET"))
        .and(path("/addon/7"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(
                serde_json::json!({"data":{"id":7,"name":"Named Addon","mod_id":42}}),
            ),
        )
        .mount(&app._mock_server)
        .await;
    Mock::given(method("GET")).and(path("/addon/7/versions")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"data":[{"id":70,"version":"2.0","link":format!("{}/archive/7",app._mock_server.uri())}]}))).mount(&app._mock_server).await;
    Mock::given(method("GET"))
        .and(path("/addons/dependencies"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"data":{"7:2.0":[]}})),
        )
        .mount(&app._mock_server)
        .await;
    Mock::given(method("GET"))
        .and(path("/archive/7"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(archive(7)))
        .mount(&app._mock_server)
        .await;
    for duplicate in [false, true] {
        let csrf = app.csrf_token_from("/quma/mods").await;
        assert_eq!(
            app.post_form(
                "/quma/mods/1/install-addon",
                &format!("csrf_token={csrf}&addon_id=7")
            )
            .await
            .status(),
            StatusCode::SEE_OTHER
        );
        let html =
            String::from_utf8(read_body(app.get("/quma/mods/1").await).await.to_vec()).unwrap();
        assert!(html.contains(if duplicate {
            "already staged install to version 2.0 (ID 70)"
        } else {
            "staged install to version 2.0 (ID 70)"
        }));
        let rows = app.db.lock().list_pending_ops().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].forge_addon_id, Some(7));
        assert_eq!(rows[0].forge_version_id, Some(70));
    }
}

#[actix_web::test]
async fn workbench_install_fix1_f12_receipt_race() {
    use spt_quartermaster::db::rbac::Permission;
    let server = provider(serde_json::json!({"42:2.0":[]})).await;
    let mut app = TestAppBuilder::new()
        .with_user("admin", "password", "admin")
        .with_user("installer", "password", "player")
        .with_mock_server(server)
        .build()
        .await;
    version_file(&app);
    {
        let db = app.db.lock();
        db.create_role("installer", "Installer", &[Permission::ModsInstall])
            .unwrap();
        let id = db.get_user_by_username("installer").unwrap().unwrap().id;
        assert_eq!(db.update_user_role(id, "installer").unwrap(), 1);
    }
    let db = app.db.clone();
    Mock::given(method("GET"))
        .and(path("/archive/42"))
        .respond_with(move |_: &wiremock::Request| {
            db.lock()
                .insert_mod(
                    Some(42),
                    Some(420),
                    "Mod 42",
                    None,
                    "2.0",
                    "forge",
                    None,
                    None,
                )
                .unwrap();
            ResponseTemplate::new(200).set_body_bytes(archive(42))
        })
        .with_priority(1)
        .mount(&app._mock_server)
        .await;
    app.login_as("installer", "password").await;
    let csrf = app.csrf_token_from("/quma/mods").await;
    assert_eq!(
        app.post_form(
            "/quma/mods/install",
            &format!("csrf_token={csrf}&mod_ref=42&version_id=420")
        )
        .await
        .status(),
        StatusCode::SEE_OTHER
    );
    let html = String::from_utf8(read_body(app.get("/quma/mods").await).await.to_vec()).unwrap();
    assert!(app.db.lock().list_pending_ops().unwrap().is_empty());
    assert!(
        html.to_lowercase().contains("already installed"),
        "F12 successful racing completion is not a queued install"
    );
    assert!(html.contains("2.0") && html.contains("420"));
    assert!(!html.contains("awaiting reviewed Apply"));
    assert!(!html.contains("data-review-digest"));
    assert!(!html.contains("href=\"/quma/mods#queue\""));
}
#[actix_web::test]
async fn workbench_install_fix1_f12_selected_feedback() {
    let server = provider(serde_json::json!({"42:2.0":[]})).await;
    let mut app = TestAppBuilder::new()
        .with_user("admin", "password", "admin")
        .with_mock_server(server)
        .build()
        .await;
    version_file(&app);
    app.login_as("admin", "password").await;
    for duplicate in [false, true] {
        let csrf = app.csrf_token_from("/quma/mods").await;
        app.post_form(
            "/quma/mods/install",
            &format!("csrf_token={csrf}&mod_ref=42&version_id=420"),
        )
        .await;
        let html =
            String::from_utf8(read_body(app.get("/quma/mods").await).await.to_vec()).unwrap();
        assert!(html.contains(if duplicate {
            "already staged install"
        } else {
            "staged install"
        }));
        let start = html.find("Mod 42:").unwrap();
        let message = &html[start
            ..html[start..]
                .find('<')
                .map(|n| start + n)
                .unwrap_or(html.len())];
        assert!(message.contains("2.0") && message.contains("420"),"F12 success feedback must name selected label and pin without relying on batch contents");
    }
}
