mod common;

use actix_web::http::StatusCode;
use common::TestAppBuilder;

#[actix_web::test]
async fn mod_backups_partial_requires_auth() {
    let mut app = TestAppBuilder::new().build().await;
    let resp = app.get("/quma/mods/1/backups").await;
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
}

#[actix_web::test]
async fn admin_backups_requires_auth() {
    let mut app = TestAppBuilder::new().build().await;
    let resp = app.get("/quma/admin/backups").await;
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
}

#[actix_web::test]
async fn admin_backups_requires_settings_manage() {
    let mut app = TestAppBuilder::new()
        .with_user("player", "password123", "player")
        .build()
        .await;
    app.login_as("player", "password123").await;
    let resp = app.get("/quma/admin/backups").await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
}

#[actix_web::test]
async fn full_backup_restore_endpoint_restores_real_backup_output() {
    let mut app = TestAppBuilder::new()
        .with_user("admin", "password123", "admin")
        .build()
        .await;
    app.login_as("admin", "password123").await;

    let path = "SPT/user/mods/EndpointMod/package.json";
    let target = app.dirs().mod_overlay().join(path);
    std::fs::create_dir_all(target.parent().unwrap()).unwrap();
    std::fs::write(&target, b"before").unwrap();
    let mod_id = app
        .db
        .lock()
        .insert_mod(
            Some(700),
            Some(701),
            "EndpointMod",
            None,
            "1.0",
            "forge",
            None,
            None,
        )
        .unwrap();
    app.db
        .lock()
        .insert_file(mod_id, path, Some("before"), Some(6))
        .unwrap();
    let backup_id = spt_quartermaster::backup::backup_full(
        &app.db.lock(),
        app.dirs(),
        &spt_quartermaster::config::Config::default(),
    )
    .unwrap();
    std::fs::write(&target, b"after").unwrap();

    let csrf = app.csrf_token_from("/quma/admin/backups").await;
    let response = app
        .post_form(
            &format!("/quma/backups/{backup_id}/restore"),
            &format!("csrf_token={}", urlencoding::encode(&csrf)),
        )
        .await;

    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(std::fs::read(&target).unwrap(), b"before");
    assert!(app
        .db
        .lock()
        .get_backup(backup_id)
        .unwrap()
        .unwrap()
        .restored_at
        .is_some());
}

#[actix_web::test]
async fn mod_backup_refuses_replaced_app_database_without_effects() {
    let mut app = TestAppBuilder::new()
        .with_user("admin", "password123", "admin")
        .with_mod(700, "EndpointMod", "1.0")
        .build()
        .await;
    app.login_as("admin", "password123").await;

    let mod_id = app.db.lock().get_mod_by_forge_id(700).unwrap().unwrap().id;
    let csrf = app.csrf_token_from(&format!("/quma/mods/{mod_id}")).await;

    let db_path = app.dirs().db_path();
    let replacement_path = db_path.with_file_name("replacement.db");
    {
        let replacement = spt_quartermaster::db::Database::open(&replacement_path).unwrap();
        replacement
            .insert_mod(
                Some(700),
                Some(1),
                "EndpointMod",
                None,
                "1.0",
                "forge",
                None,
                None,
            )
            .unwrap();
    }
    let displaced_path = db_path.with_file_name("displaced.db");
    std::fs::rename(&db_path, &displaced_path).unwrap();
    std::fs::rename(&replacement_path, &db_path).unwrap();

    let response = app
        .post_form(
            &format!("/quma/mods/{mod_id}/backup"),
            &format!("csrf_token={}", urlencoding::encode(&csrf)),
        )
        .await;

    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(db_path.is_file(), "the replacement must not be removed");
    assert!(
        displaced_path.is_file(),
        "the original DB must remain available"
    );
    assert!(
        !app.dirs().backup_dir("backups").exists(),
        "the refused worker must not create backup output"
    );
}

#[actix_web::test]
async fn manual_web_backups_capture_real_files_for_mod_and_full() {
    let mut app = TestAppBuilder::new()
        .with_user("admin", "password123", "admin")
        .with_mod(700, "EndpointMod", "1.0")
        .build()
        .await;
    app.login_as("admin", "password123").await;

    let mod_id = app.db.lock().get_mod_by_forge_id(700).unwrap().unwrap().id;
    let relative = "SPT/user/mods/EndpointMod/package.json";
    let source = app.dirs().mod_overlay().join(relative);
    std::fs::create_dir_all(source.parent().unwrap()).unwrap();
    std::fs::write(&source, b"captured-by-web").unwrap();
    app.db
        .lock()
        .insert_file(mod_id, relative, Some("captured"), Some(15))
        .unwrap();

    let csrf = app.csrf_token_from(&format!("/quma/mods/{mod_id}")).await;
    let response = app
        .post_form(
            &format!("/quma/mods/{mod_id}/backup"),
            &format!("csrf_token={}", urlencoding::encode(&csrf)),
        )
        .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let mod_backup = app
        .db
        .lock()
        .list_backups_for_mod(700)
        .unwrap()
        .pop()
        .unwrap();
    assert_eq!(
        std::fs::read(app.dirs().root.join(mod_backup.backup_path).join(relative)).unwrap(),
        b"captured-by-web"
    );

    let csrf = app.csrf_token_from("/quma/admin/backups").await;
    let response = app
        .post_form(
            "/quma/admin/backups/full",
            &format!("csrf_token={}", urlencoding::encode(&csrf)),
        )
        .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let full_backup = app
        .db
        .lock()
        .list_all_backups()
        .unwrap()
        .into_iter()
        .find(|backup| backup.backup_type == "full")
        .unwrap();
    assert_eq!(
        std::fs::read(
            app.dirs()
                .root
                .join(full_backup.backup_path)
                .join("mods")
                .join(relative),
        )
        .unwrap(),
        b"captured-by-web"
    );
}

#[actix_web::test]
async fn manual_web_backup_refuses_busy_transition_without_effects() {
    let mut app = TestAppBuilder::new()
        .with_user("admin", "password123", "admin")
        .with_mod(700, "EndpointMod", "1.0")
        .build()
        .await;
    app.login_as("admin", "password123").await;
    let mod_id = app.db.lock().get_mod_by_forge_id(700).unwrap().unwrap().id;
    let csrf = app.csrf_token_from(&format!("/quma/mods/{mod_id}")).await;
    let _guard =
        spt_quartermaster::server_transition::TransitionGuard::try_acquire(app.dirs()).unwrap();

    let response = app
        .post_form(
            &format!("/quma/mods/{mod_id}/backup"),
            &format!("csrf_token={}", urlencoding::encode(&csrf)),
        )
        .await;

    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(app.db.lock().list_all_backups().unwrap().is_empty());
    assert!(!app.dirs().backup_dir("backups").exists());
}

#[actix_web::test]
async fn manual_web_backup_refuses_pending_write_without_effects() {
    let mut app = TestAppBuilder::new()
        .with_user("admin", "password123", "admin")
        .with_mod(700, "EndpointMod", "1.0")
        .build()
        .await;
    app.login_as("admin", "password123").await;
    let mod_id = app.db.lock().get_mod_by_forge_id(700).unwrap().unwrap().id;
    app.db
        .lock()
        .insert_pending_update(mod_id, 701, "2.0", "[]", "[]")
        .unwrap();
    let csrf = app.csrf_token_from(&format!("/quma/mods/{mod_id}")).await;

    let response = app
        .post_form(
            &format!("/quma/mods/{mod_id}/backup"),
            &format!("csrf_token={}", urlencoding::encode(&csrf)),
        )
        .await;

    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(app.db.lock().list_all_backups().unwrap().is_empty());
    assert!(!app.dirs().backup_dir("backups").exists());
}

#[actix_web::test]
async fn admin_backups_loads_for_admin() {
    let mut app = TestAppBuilder::new()
        .with_user("admin", "password123", "admin")
        .build()
        .await;
    app.login_as("admin", "password123").await;
    let resp = app.get("/quma/admin/backups").await;
    assert_eq!(resp.status(), StatusCode::OK);
}
