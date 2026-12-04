mod common;

use actix_web::http::StatusCode;
use common::TestAppBuilder;
use spt_quartermaster::config::ConvoyConfig;
use spt_quartermaster::db::rbac::Permission;
use std::collections::HashSet;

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
    assert!(giver_html.contains("href=\"/quma/give-items\">Manage server"));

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
    assert!(convoy_html.contains("href=\"/quma/convoy\">Manage server"));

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
    assert!(settings_html.contains("href=\"/quma/headless\">Headless</a>"));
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
