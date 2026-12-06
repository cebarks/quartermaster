mod common;

use actix_web::http::StatusCode;
use common::TestAppBuilder;
use spt_quartermaster::config::ConvoyConfig;
use spt_quartermaster::db::rbac::Permission;
use std::collections::HashSet;

#[actix_web::test]
async fn request_approval_requires_install_before_any_side_effect() {
    for (install_permission, action, install_flag, expected) in [
        (false, "approve", "", StatusCode::FORBIDDEN),
        (false, "approve", "&install=true", StatusCode::FORBIDDEN),
        (false, "reject", "", StatusCode::OK),
        (true, "approve", "", StatusCode::OK),
    ] {
        let forge = wiremock::MockServer::start().await;
        if install_permission {
            for (route, body) in [
                (
                    "/mod/42",
                    serde_json::json!({"data":{"id":42,"name":"existing fixture"}}),
                ),
                (
                    "/mod/42/versions",
                    serde_json::json!({"data":[{"id":1,"version":"1","link":format!("{}/archive",forge.uri())}]}),
                ),
                (
                    "/mods/dependencies",
                    serde_json::json!({"data":{"42:1":[]}}),
                ),
            ] {
                wiremock::Mock::given(wiremock::matchers::method("GET"))
                    .and(wiremock::matchers::path(route))
                    .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(body))
                    .mount(&forge)
                    .await;
            }
            wiremock::Mock::given(wiremock::matchers::path("/archive"))
                .respond_with(
                    wiremock::ResponseTemplate::new(200)
                        .set_body_bytes(b"already installed; not extracted"),
                )
                .mount(&forge)
                .await;
        } else {
            wiremock::Mock::given(wiremock::matchers::any())
                .respond_with(wiremock::ResponseTemplate::new(500))
                .expect(0)
                .mount(&forge)
                .await;
        }
        let mut app = TestAppBuilder::new()
            .with_user("resolver", "pass", "player")
            .with_mod(42, "existing fixture", "1")
            .with_mock_server(forge)
            .build()
            .await;
        std::fs::write(
            app.dirs().spt_server.join("SPT/SPT.Server.deps.json"),
            r#"{"libraries":{"SPT.Server/3.10.0":{}}}"#,
        )
        .unwrap();
        let request = {
            let db = app.db.lock();
            let mut permissions = vec![Permission::RequestsResolve];
            if install_permission {
                permissions.push(Permission::ModsInstall);
            }
            db.create_role("resolver", "Resolver", &permissions)
                .unwrap();
            let user = db.get_user_by_username("resolver").unwrap().unwrap();
            db.update_user_role(user.id, "resolver").unwrap();
            db.create_mod_request(user.id, 42, "existing fixture", None, None, "unknown", None)
                .unwrap()
        };
        let sentinel = app
            .dirs()
            .mod_overlay()
            .join("SPT/user/mods/authorization-fixture/payload");
        std::fs::create_dir_all(sentinel.parent().unwrap()).unwrap();
        std::fs::write(&sentinel, b"unchanged").unwrap();
        app.login_as("resolver", "pass").await;
        let csrf = app.csrf_token_from("/quma/").await;
        let controls = app.get("/quma/api/requests/tab?status=pending").await;
        assert_eq!(controls.status(), StatusCode::OK);
        let controls =
            String::from_utf8(actix_web::test::read_body(controls).await.to_vec()).unwrap();
        assert_eq!(controls.contains("value=\"approve\""), install_permission);
        assert!(controls.contains("value=\"reject\""));
        let response = app
            .post_form_hx(
                &format!("/quma/api/requests/{request}/resolve"),
                &format!("csrf_token={csrf}&action={action}&comment=test{install_flag}"),
            )
            .await;
        assert_eq!(response.status(), expected);
        let db = app.db.lock();
        let row = db.get_mod_request(request).unwrap().unwrap();
        if expected == StatusCode::FORBIDDEN {
            assert_eq!(row.status, "pending");
            assert!(
                row.resolved_by.is_none()
                    && row.resolved_at.is_none()
                    && row.resolve_comment.is_none()
            );
            assert!(db.get_request_status_log(request).unwrap().is_empty());
        } else {
            assert_eq!(
                row.status,
                if action == "reject" {
                    "rejected"
                } else {
                    "installed"
                }
            );
        }
        assert!(db.list_pending_ops().unwrap().is_empty());
        assert_eq!(db.get_mod_by_forge_id(42).unwrap().unwrap().version, "1");
        assert_eq!(std::fs::read(&sentinel).unwrap(), b"unchanged");
        drop(db);
        if action == "reject" {
            let reopened = app
                .post_form_hx(
                    &format!("/quma/api/requests/{request}/reopen"),
                    &format!("csrf_token={csrf}"),
                )
                .await;
            assert_eq!(reopened.status(), StatusCode::OK);
            assert_eq!(
                app.db
                    .lock()
                    .get_mod_request(request)
                    .unwrap()
                    .unwrap()
                    .status,
                "pending"
            );
        }
    }
}

/// Validates that all permission strings used in templates via `user.can("...")`
/// correspond to valid Permission enum variants. Catches typos at test time.
#[actix_web::test]
async fn workbench_only_child_is_reachable() {
    let mut giver = TestAppBuilder::new()
        .with_user("giver", "pass", "player")
        .with_fika_installed()
        .build()
        .await;
    {
        let db = giver.db.lock();
        db.create_role("give-only", "Give only", &[Permission::ItemsGive])
            .unwrap();
        let user = db.get_user_by_username("giver").unwrap().unwrap();
        db.update_user_role(user.id, "give-only").unwrap();
    }
    giver.login_as("giver", "pass").await;
    let giver_response = giver.get("/quma/").await;
    assert_eq!(giver_response.status(), StatusCode::OK);
    let giver_html =
        String::from_utf8(actix_web::test::read_body(giver_response).await.to_vec()).unwrap();
    assert!(
        giver_html.contains("/quma/give-items") && !giver_html.contains("href=\"/quma/admin\"")
    );
    assert!(giver_html.contains("href=\"/quma/give-items\">Users &#38; invites"));

    let mut convoy = TestAppBuilder::new()
        .with_user("convoy", "pass", "player")
        .build()
        .await;
    {
        let db = convoy.db.lock();
        db.create_role("convoy-only", "Convoy only", &[Permission::ConvoyManage])
            .unwrap();
        let user = db.get_user_by_username("convoy").unwrap().unwrap();
        db.update_user_role(user.id, "convoy-only").unwrap();
    }
    convoy.set_convoy_config(Some(ConvoyConfig {
        enabled: true,
        ..ConvoyConfig::default()
    }));
    convoy.login_as("convoy", "pass").await;
    let convoy_response = convoy.get("/quma/").await;
    assert_eq!(convoy_response.status(), StatusCode::OK);
    let convoy_html =
        String::from_utf8(actix_web::test::read_body(convoy_response).await.to_vec()).unwrap();
    assert!(convoy_html.contains("href=\"/quma/convoy\">Configuration"));

    let mut settings = TestAppBuilder::new()
        .with_user("settings", "pass", "player")
        .with_fika_installed()
        .build()
        .await;
    {
        let db = settings.db.lock();
        db.create_role(
            "settings-only",
            "Settings only",
            &[Permission::SettingsManage],
        )
        .unwrap();
        let user = db.get_user_by_username("settings").unwrap().unwrap();
        db.update_user_role(user.id, "settings-only").unwrap();
    }
    settings.login_as("settings", "pass").await;
    let settings_response = settings.get("/quma/").await;
    assert_eq!(settings_response.status(), StatusCode::OK);
    let settings_html =
        String::from_utf8(actix_web::test::read_body(settings_response).await.to_vec()).unwrap();
    assert!(!settings_html.contains("href=\"/quma/headless\">Headless</a>"));
    assert!(settings_html.contains("href=\"/quma/admin/backups\""));
}

#[actix_web::test]
async fn config_reader_navigation_matches_read_access() {
    let mut reader = TestAppBuilder::new()
        .with_user("config-reader", "pass", "player")
        .with_mod(981, "Config Reader", "1")
        .build()
        .await;
    let config_path = reader
        .dirs()
        .spt_server
        .join("SPT/user/mods/Config Reader/config/settings.json");
    std::fs::create_dir_all(config_path.parent().unwrap()).unwrap();
    std::fs::write(&config_path, "{}").unwrap();
    reader.login_as("config-reader", "pass").await;

    let dashboard = reader.get("/quma/").await;
    assert_eq!(dashboard.status(), StatusCode::OK);
    let dashboard_html =
        String::from_utf8(actix_web::test::read_body(dashboard).await.to_vec()).unwrap();
    assert!(dashboard_html.contains("href=\"/quma/configs\""));

    let configs = reader.get("/quma/configs").await;
    assert_eq!(configs.status(), StatusCode::OK);
    let configs_html =
        String::from_utf8(actix_web::test::read_body(configs).await.to_vec()).unwrap();
    assert!(configs_html.contains("Config Reader"));

    let mut no_configs = TestAppBuilder::new()
        .with_user("no-configs", "pass", "player")
        .build()
        .await;
    no_configs.login_as("no-configs", "pass").await;
    let dashboard = no_configs.get("/quma/").await;
    assert_eq!(dashboard.status(), StatusCode::OK);
    let dashboard_html =
        String::from_utf8(actix_web::test::read_body(dashboard).await.to_vec()).unwrap();
    assert!(!dashboard_html.contains("href=\"/quma/configs\""));
}

#[test]
fn template_permission_strings_are_valid() {
    let valid_slugs: HashSet<&str> = Permission::ALL.iter().map(|p| p.as_str()).collect();

    let template_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("templates");
    let mut errors = Vec::new();

    for entry in walkdir::WalkDir::new(&template_dir)
        .into_iter()
        .filter_map(|e| e.ok())
        .filter(|e| e.path().extension().map_or(false, |ext| ext == "html"))
    {
        let content = std::fs::read_to_string(entry.path()).unwrap();
        // Match user.can("...") patterns
        for cap in regex::Regex::new(r#"user\.can\("([^"]+)"\)"#)
            .unwrap()
            .captures_iter(&content)
        {
            let slug = cap.get(1).unwrap().as_str();
            if !valid_slugs.contains(slug) {
                errors.push(format!(
                    "{}:  unknown permission slug \"{}\"",
                    entry.path().strip_prefix(&template_dir).unwrap().display(),
                    slug
                ));
            }
        }
    }

    assert!(
        errors.is_empty(),
        "Template permission string typos found:\n{}",
        errors.join("\n")
    );
}
