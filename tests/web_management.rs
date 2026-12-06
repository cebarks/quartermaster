mod common;

use actix_web::{http::StatusCode, test::read_body};
use common::TestAppBuilder;
use spt_quartermaster::db::rbac::Permission;

#[actix_web::test]
async fn workbench_management_destinations() {
    // Losing a single-capability destination, or sharing its siblings' authority,
    // must fail at the rendered navigation and at the direct route boundary.
    for (permission, route, section, forbidden) in [
        (
            Permission::ServerLogs,
            "/quma/logs",
            "Server",
            "/quma/settings",
        ),
        (
            Permission::ServerMetrics,
            "/quma/metrics",
            "Server",
            "/quma/admin/backups",
        ),
        (
            Permission::ItemsGive,
            "/quma/give-items",
            "Users &#38; invites",
            "/quma/admin",
        ),
        (
            Permission::UsersManage,
            "/quma/admin",
            "Users &#38; invites",
            "/quma/give-items",
        ),
        (
            Permission::SettingsManage,
            "/quma/settings",
            "Settings",
            "/quma/logs",
        ),
    ] {
        let mut app = TestAppBuilder::new()
            .with_user("operator", "pass", "player")
            .with_fika_installed()
            .build()
            .await;
        {
            let db = app.db.lock();
            db.create_role("one-capability", "One capability", &[permission])
                .unwrap();
            let user = db.get_user_by_username("operator").unwrap().unwrap();
            db.update_user_role(user.id, "one-capability").unwrap();
        }
        app.login_as("operator", "pass").await;
        let response = app.get(route).await;
        assert_eq!(response.status(), StatusCode::OK, "{route}");
        let html = String::from_utf8(read_body(response).await.to_vec()).unwrap();
        assert!(
            html.contains(&format!("aria-label=\"{section} navigation\"")),
            "missing local navigation at {route}"
        );
        assert!(html.contains(&format!("href=\"{route}\" aria-current=\"page\"")));
        assert!(
            !html.contains(&format!("href=\"{forbidden}\"")),
            "forbidden link at {route}"
        );
        assert_eq!(app.get(forbidden).await.status(), StatusCode::FORBIDDEN);
    }
}

#[actix_web::test]
async fn workbench_management_destinations_config_reader() {
    let mut app = TestAppBuilder::new()
        .with_user("reader", "pass", "player")
        .with_mod(981, "Reader", "1")
        .build()
        .await;
    let path = app
        .dirs()
        .server_mods_dir()
        .unwrap()
        .join("Reader/config/settings.json");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, "{}").unwrap();
    app.login_as("reader", "pass").await;
    let response = app.get("/quma/configs").await;
    assert_eq!(response.status(), StatusCode::OK);
    let html = String::from_utf8(read_body(response).await.to_vec()).unwrap();
    assert!(html.contains("href=\"/quma/configs\">Configuration</a>"));
    assert!(html.contains("aria-label=\"Configuration navigation\""));
    assert!(!html.contains("href=\"/quma/settings\""));
    assert_eq!(
        app.get("/quma/settings").await.status(),
        StatusCode::FORBIDDEN
    );
}

#[actix_web::test]
async fn workbench_optional_integration_links() {
    for fika in [false, true] {
        let builder = TestAppBuilder::new().with_user("host", "pass", "admin");
        let mut app = if fika {
            builder.with_fika_installed()
        } else {
            builder
        }
        .build()
        .await;
        app.login_as("host", "pass").await;
        let response = app.get("/quma/settings").await;
        assert_eq!(response.status(), StatusCode::OK);
        let html = String::from_utf8(read_body(response).await.to_vec()).unwrap();
        for absent in ["/quma/svm", "/quma/convoy", "/quma/headless"] {
            assert!(
                !html.contains(&format!("href=\"{absent}\"")),
                "absent integration advertised: {absent}; fika={fika}"
            );
        }
        for present in [
            "/quma/logs",
            "/quma/admin/backups",
            "/quma/admin",
            "/quma/settings",
        ] {
            assert!(
                html.contains(&format!("href=\"{present}\"")),
                "unrelated destination disappeared: {present}"
            );
        }
        assert_eq!(html.contains("href=\"/quma/settings/fika\""), fika);
        assert_eq!(html.contains("href=\"/quma/give-items\""), fika);
    }
}

fn enable_integrations(app: &common::TestApp) {
    use spt_quartermaster::{
        config::{ConvoyConfig, HeadlessConfig},
        svm::SvmManager,
    };
    let fika = app.dirs().fika_config().unwrap();
    std::fs::create_dir_all(fika.parent().unwrap()).unwrap();
    std::fs::write(fika, include_str!("fixtures/fika-2.4.2.jsonc")).unwrap();
    let svm = app.dirs().server_mods_dir().unwrap().join("SVM");
    std::fs::create_dir_all(svm.join("Loader")).unwrap();
    std::fs::write(
        svm.join("Loader/loader.json"),
        r#"{"CurrentlySelectedPreset":"null"}"#,
    )
    .unwrap();
    std::fs::write(svm.join("ServerValueModifier.dll"), b"fixture").unwrap();
    let mut manager = SvmManager::detect_dirs(app.dirs()).unwrap();
    manager.create_preset("Fixture").unwrap();
    manager.set_active_preset("Fixture").unwrap();
    *app.app_state.svm.write() = Some(manager);
    assert!(app.app_state.is_svm_installed());
    let mut config = app.app_state.config.write();
    config.headless = Some(HeadlessConfig::default());
    config.convoy = Some(ConvoyConfig {
        enabled: true,
        ..ConvoyConfig::default()
    });
    std::fs::write(
        &app.app_state.config_path,
        toml::to_string(&*config).unwrap(),
    )
    .unwrap();
}

#[actix_web::test]
async fn workbench_optional_integration_links_follow_read_permissions() {
    let mut app = TestAppBuilder::new()
        .with_fika_installed()
        .with_user("host", "pass", "admin")
        .with_user("reader", "pass", "player")
        .build()
        .await;
    enable_integrations(&app);
    app.login_as("host", "pass").await;
    let response = app.get("/quma/").await;
    let html = String::from_utf8(read_body(response).await.to_vec()).unwrap();
    for route in [
        "/quma/headless",
        "/quma/svm",
        "/quma/convoy",
        "/quma/settings/fika",
    ] {
        assert!(
            html.contains(&format!("href=\"{route}\"")),
            "missing installed integration {route}"
        );
        assert_eq!(app.get(route).await.status(), StatusCode::OK, "{route}");
    }
    app.login_as("reader", "pass").await;
    let response = app.get("/quma/svm/view").await;
    assert_eq!(response.status(), StatusCode::OK);
    let html = String::from_utf8(read_body(response).await.to_vec()).unwrap();
    assert!(html.contains("href=\"/quma/svm/view\" aria-current=\"page\""));
    for route in ["/quma/headless", "/quma/convoy", "/quma/settings/fika"] {
        assert!(!html.contains(&format!("href=\"{route}\"")));
        assert_eq!(app.get(route).await.status(), StatusCode::FORBIDDEN);
    }
    // Installed without an active preset has no readable view yet.
    let loader = app
        .dirs()
        .server_mods_dir()
        .unwrap()
        .join("SVM/Loader/loader.json");
    std::fs::write(loader, r#"{"CurrentlySelectedPreset":"null"}"#).unwrap();
    *app.app_state.svm.write() = spt_quartermaster::svm::SvmManager::detect_dirs(app.dirs());
    let response = app.get("/quma/").await;
    let html = String::from_utf8(read_body(response).await.to_vec()).unwrap();
    assert!(!html.contains("href=\"/quma/svm/view\""));
    assert_eq!(
        app.get("/quma/svm/view").await.status(),
        StatusCode::NOT_FOUND
    );
}

#[actix_web::test]
#[ignore = "manual loopback browser fixture; requires private run directory and missing socket"]
async fn workbench_management_browser_fixture() {
    let root = std::path::PathBuf::from(std::env::var("TASK8_FIXTURE_DIR").unwrap())
        .canonicalize()
        .unwrap();
    let socket = root.join("missing-podman.sock");
    assert!(!socket.exists());
    assert_eq!(
        std::env::var("DOCKER_HOST").unwrap(),
        format!("unix://{}", socket.display())
    );
    assert!(!root.join("stop").exists());
    let first_path = std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .next()
        .unwrap();
    assert_eq!(
        first_path,
        root.join("bin"),
        "Podman log routes use the CLI, not DOCKER_HOST"
    );
    assert!(first_path.join("podman").is_file());
    let app = TestAppBuilder::new()
        .with_mock_fika()
        .with_managed_container("task8-private-unavailable")
        .with_external_url("https://fixture.invalid")
        .with_invite("task8-invite", None)
        .with_user("host", "fixture-only", "admin")
        .with_user("player", "fixture-only", "player")
        .with_user("logs", "fixture-only", "player")
        .with_user("giver", "fixture-only", "player")
        .with_user("config-reader", "fixture-only", "player")
        .with_mod(981, "Field Equipment", "1.2.0")
        .build()
        .await;
    enable_integrations(&app);
    let config_path = app
        .dirs()
        .server_mods_dir()
        .unwrap()
        .join("Field Equipment/config/settings.json");
    std::fs::create_dir_all(config_path.parent().unwrap()).unwrap();
    std::fs::write(config_path, r#"{"enabled":true}"#).unwrap();
    {
        let db = app.db.lock();
        for (name, permission) in [
            ("logs", Permission::ServerLogs),
            ("giver", Permission::ItemsGive),
        ] {
            db.create_role(name, name, &[permission]).unwrap();
            let user = db.get_user_by_username(name).unwrap().unwrap();
            db.update_user_role(user.id, name).unwrap();
        }
        let player = db.get_user_by_username("player").unwrap().unwrap();
        db.create_mod_request(
            player.id,
            982,
            "Requested Equipment",
            None,
            None,
            "unknown",
            None,
        )
        .unwrap();
        let convoy = db
            .insert_mod(Some(2806), None, "Convoy", None, "1", "forge", None, None)
            .unwrap();
        for path in [
            "BepInEx/plugins/Convoy/Convoy.dll",
            "BepInEx/plugins/Convoy/System.IO.Hashing.dll",
        ] {
            db.insert_file(convoy, path, None, None).unwrap();
            let target = app.dirs().spt_server.join(path);
            std::fs::create_dir_all(target.parent().unwrap()).unwrap();
            std::fs::write(target, b"fixture-only DLL").unwrap();
        }
    }
    let (handle, port) = app.serve_loopback().await;
    std::fs::write(
        root.join("ready.json"),
        serde_json::json!({"url":format!("http://127.0.0.1:{port}")}).to_string(),
    )
    .unwrap();
    println!(
        "PRIVATE TASK 8 FIXTURE READY: http://127.0.0.1:{port}; missing socket, not real Podman"
    );
    for _ in 0..1800 {
        if root.join("stop").exists() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    }
    handle.stop(true).await;
    assert!(root.join("stop").exists(), "fixture timed out");
    assert!(app.db.lock().list_pending_ops().unwrap().is_empty());
}

#[actix_web::test]
async fn workbench_public_routes_unchanged() {
    let mut app = TestAppBuilder::new()
        .with_invite("task8-invite", None)
        .build()
        .await;
    for route in ["/quma/login", "/quma/join?code=task8-invite"] {
        let response = app.get(route).await;
        assert_eq!(response.status(), StatusCode::OK);
        let html = String::from_utf8(read_body(response).await.to_vec()).unwrap();
        assert!(!html.contains("id=\"signed-in-sidebar\""));
        assert!(!html.contains("class=\"section-navigation\""));
    }
    for route in [
        "/quma/logs",
        "/quma/settings",
        "/quma/admin",
        "/quma/configs",
    ] {
        assert_eq!(app.get(route).await.status(), StatusCode::SEE_OTHER);
    }
    assert_eq!(
        app.get("/quma/join/bootstrap.sh").await.status(),
        StatusCode::BAD_REQUEST
    );
}
