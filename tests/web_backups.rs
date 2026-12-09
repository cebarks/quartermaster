mod common;

use actix_web::http::StatusCode;
use common::TestAppBuilder;

#[actix_web::test]
async fn workbench_management_restore_invalidates_watched_snapshot() {
    use spt_quartermaster::{
        backup::{backup_mod, restore_mod_backup},
        db::{
            queue_review::ReviewPolicy,
            users::{InsertPendingOp, QueueAction},
        },
        queue::review::{review, ReviewScope},
    };
    let app = TestAppBuilder::new()
        .with_mod(981, "Watched", "1")
        .with_mod(982, "Unrelated", "1")
        .build()
        .await;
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
    restore_mod_backup(
        &db,
        app.dirs(),
        &config,
        backups[1].0,
        &spt_quartermaster::server_transition::TransitionGuard::try_acquire(app.dirs()).unwrap(),
    )
    .unwrap();
    assert_eq!(
        review(&db, ReviewScope::Protected).unwrap().digest,
        before.digest,
        "unrelated restore must not invalidate watched targets"
    );
    assert_eq!(std::fs::read(&backups[0].1).unwrap(), b"changed");
    restore_mod_backup(
        &db,
        app.dirs(),
        &config,
        backups[0].0,
        &spt_quartermaster::server_transition::TransitionGuard::try_acquire(app.dirs()).unwrap(),
    )
    .unwrap();
    assert_eq!(std::fs::read(&backups[0].1).unwrap(), b"original");
    assert_eq!(db.get_mod_by_forge_id(981).unwrap().unwrap().version, "1");
    assert_ne!(
        review(&db, ReviewScope::Protected).unwrap().digest,
        before.digest,
        "same-version restore changed watched installed file records"
    );
    assert_eq!(db.list_pending_ops().unwrap().len(), 1);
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
async fn admin_backups_loads_for_admin() {
    let mut app = TestAppBuilder::new()
        .with_user("admin", "password123", "admin")
        .build()
        .await;
    app.login_as("admin", "password123").await;
    let resp = app.get("/quma/admin/backups").await;
    assert_eq!(resp.status(), StatusCode::OK);
}
