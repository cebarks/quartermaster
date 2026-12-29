mod common;

use actix_web::http::StatusCode;
use common::TestAppBuilder;

#[actix_web::test]
async fn workbench_management_restore_invalidates_watched_snapshot() {
    use spt_quartermaster::{
        backup::backup_mod,
        db::{
            queue_review::ReviewPolicy,
            users::{InsertPendingOp, QueueAction},
        },
        queue::review::{review, ReviewScope},
    };
    let mut app = TestAppBuilder::new()
        .with_user("admin", "password123", "admin")
        .with_mod(981, "Watched", "1")
        .with_mod(982, "Unrelated", "1")
        .build()
        .await;
    app.login_as("admin", "password123").await;
    let db = app.db.lock();
    let config = app.app_state.config_cloned();
    let mut backups = Vec::new();
    for (forge_id, name) in [(981, "Watched"), (982, "Unrelated")] {
        let m = db.get_mod_by_forge_id(forge_id).unwrap().unwrap();
        let relative = format!("SPT/user/mods/{name}/package.json");
        let path = app.dirs().spt_server.join(&relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"original").unwrap();
        db.insert_file(
            m.id,
            &relative,
            Some(&format!(
                "{:032x}",
                xxhash_rust::xxh3::xxh3_128(b"original")
            )),
            Some(8),
        )
        .unwrap();
        let backup = backup_mod(&db, app.dirs(), &config, m.id, "manual").unwrap();
        std::fs::write(&path, b"changed").unwrap();
        db.delete_files_for_mod(m.id).unwrap();
        db.insert_file(
            m.id,
            &relative,
            Some(&format!("{:032x}", xxhash_rust::xxh3::xxh3_128(b"changed"))),
            Some(7),
        )
        .unwrap();
        backups.push((backup, path));
    }
    let archive = app.dirs().root.join("reviewed-update.zip");
    {
        use std::io::Write;
        let mut zip = zip::ZipWriter::new(std::fs::File::create(&archive).unwrap());
        zip.start_file(
            "SPT/user/mods/Watched/package.json",
            zip::write::SimpleFileOptions::default(),
        )
        .unwrap();
        zip.write_all(b"target version 2").unwrap();
        zip.finish().unwrap();
    }
    db.insert_pending_op(&InsertPendingOp {
        action: QueueAction::Update,
        forge_mod_id: Some(981),
        forge_version_id: Some(2),
        mod_name: "Watched",
        metadata: Some(r#"{"version":"2","dependencies":[]}"#),
        queued_by: None,
        item_type: "mod",
        forge_addon_id: None,
        archive_path: archive.to_str(),
        source: "forge",
        source_url: None,
        origin: "web",
        review_policy: ReviewPolicy::ReviewRequired,
    })
    .unwrap();
    let before = review(&db, ReviewScope::Protected).unwrap();
    assert!(before.has_executable_items());
    drop(db);
    let csrf = app.csrf_token_from("/quma/admin/backups").await;
    let response = app
        .post_form(
            &format!("/quma/backups/{}/restore", backups[1].0),
            &format!("csrf_token={}", urlencoding::encode(&csrf)),
        )
        .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        review(&app.db.lock(), ReviewScope::Protected)
            .unwrap()
            .digest,
        before.digest,
        "unrelated restore must not invalidate watched targets"
    );
    assert_eq!(std::fs::read(&backups[0].1).unwrap(), b"changed");
    let csrf = app.csrf_token_from("/quma/admin/backups").await;
    let response = app
        .post_form(
            &format!("/quma/backups/{}/restore", backups[0].0),
            &format!("csrf_token={}", urlencoding::encode(&csrf)),
        )
        .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(std::fs::read(&backups[0].1).unwrap(), b"original");
    assert_eq!(
        app.db
            .lock()
            .get_mod_by_forge_id(981)
            .unwrap()
            .unwrap()
            .version,
        "1"
    );
    assert_ne!(
        review(&app.db.lock(), ReviewScope::Protected)
            .unwrap()
            .digest,
        before.digest,
        "same-version restore changed watched installed file records"
    );
    assert_eq!(app.db.lock().list_pending_ops().unwrap().len(), 1);
}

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
