#[allow(dead_code)]
mod common;
use common::TestAppBuilder;
use spt_quartermaster::db::{
    queue_review::ReviewPolicy,
    users::{InsertPendingOp, QueueAction},
};

fn seed_stage(app: &common::TestApp) {
    app.db
        .lock()
        .insert_pending_op(&InsertPendingOp {
            origin: "web",
            review_policy: ReviewPolicy::ReviewRequired,
            action: QueueAction::Update,
            forge_mod_id: Some(42),
            forge_version_id: Some(43),
            mod_name: "Library Mod",
            metadata: Some("{\"version\":\"1.3\"}"),
            queued_by: Some("host"),
            item_type: "mod",
            forge_addon_id: None,
            archive_path: None,
            source: "forge",
            source_url: None,
        })
        .unwrap();
}
async fn html(app: &mut common::TestApp, path: &str) -> String {
    let response = app.get(path).await;
    assert_eq!(response.status(), 200, "{path}");
    String::from_utf8(actix_web::test::read_body(response).await.to_vec()).unwrap()
}

#[actix_web::test]
async fn workbench_library_deep_links() {
    let mut app = TestAppBuilder::new()
        .with_user("admin", "pass", "admin")
        .with_user("player", "pass", "player")
        .with_mod(42, "Library Mod", "1.2")
        .build()
        .await;
    seed_stage(&app);
    app.login_as("admin", "pass").await;
    let installed = html(&mut app, "/quma/mods?q=Library&sort=version&dir=desc").await;
    assert!(installed.contains("aria-current=\"page\">Installed"));
    assert!(installed.contains("tab=requests") && installed.contains("q=Library"));
    let staged = html(&mut app, "/quma/mods?tab=staged&q=Library").await;
    assert!(staged.contains("data-review-scope=\"protected\""));
    assert!(!staged.contains("id=\"install-form\""));
    let requests = html(&mut app, "/quma/mods?tab=requests").await;
    assert!(requests.contains("id=\"request-workbench\""));
    assert!(!requests.contains("id=\"install-form\""));
    let groups = html(&mut app, "/quma/mods?tab=installed&group=edit").await;
    assert!(groups.contains("id=\"groups-form\""));
    let invalid = html(&mut app, "/quma/mods?tab=invalid").await;
    assert!(invalid.contains("aria-current=\"page\">Installed"));
    app.login_as("player", "pass").await;
    let private = html(&mut app, "/quma/mods?tab=staged").await;
    assert!(!private.contains("data-review-scope") && !private.contains("Staged Changes ·"));
    assert!(!private.contains("1.3") && !private.contains("Recent durable outcomes"));
    assert_eq!(app.get("/quma/api/queue/content").await.status(), 403);
}

#[actix_web::test]
async fn workbench_library_pending_version() {
    let mut app = TestAppBuilder::new()
        .with_user("admin", "pass", "admin")
        .with_mod(42, "Library Mod", "1.2")
        .build()
        .await;
    seed_stage(&app);
    app.login_as("admin", "pass").await;
    for path in ["/quma/mods", "/quma/api/mods/list"] {
        let body = html(&mut app, path).await;
        let row = body
            .split("id=\"mod-version-")
            .nth(1)
            .unwrap()
            .split("</tr>")
            .next()
            .unwrap();
        assert!(
            row.contains("1.2") && row.contains("Staged") && row.contains("1.3"),
            "installed and staged targets must be distinct"
        );
    }
    assert_eq!(
        app.db
            .lock()
            .get_mod_by_forge_id(42)
            .unwrap()
            .unwrap()
            .version,
        "1.2"
    );
    let staged = html(&mut app, "/quma/api/queue/content").await;
    assert!(staged.contains("Staged by: host"));
}

#[actix_web::test]
async fn workbench_library_infrastructure_label() {
    let mut app = TestAppBuilder::new()
        .with_user("admin", "pass", "admin")
        .with_mod(
            spt_quartermaster::config::FIKA_SERVER_FORGE_ID,
            "Fika Server",
            "1.2",
        )
        .build()
        .await;
    app.login_as("admin", "pass").await;
    let body = html(&mut app, "/quma/mods").await;
    assert!(body.contains("Stage update for Fika Server"));
}

#[actix_web::test]
async fn workbench_library_detail_target() {
    let mut app = TestAppBuilder::new()
        .with_user("admin", "pass", "admin")
        .with_user("player", "pass", "player")
        .with_mod(42, "Library Mod", "1.2")
        .build()
        .await;
    seed_stage(&app);
    let id = app.db.lock().get_mod_by_forge_id(42).unwrap().unwrap().id;
    let path = format!("/quma/mods/{id}");
    app.login_as("admin", "pass").await;
    let body = html(&mut app, &path).await;
    assert!(body.contains("Staged update → 1.3"));
    app.login_as("player", "pass").await;
    let body = html(&mut app, &path).await;
    assert!(!body.contains("Staged update") && !body.contains("1.3"));
}

#[actix_web::test]
async fn workbench_queue_settings_copy() {
    let mut app = TestAppBuilder::new()
        .with_user("admin", "pass", "admin")
        .build()
        .await;
    app.login_as("admin", "pass").await;
    let settings = html(&mut app, "/quma/settings?tab=queue").await;
    assert!(settings.contains("CLI automatic eligibility"));
    assert!(settings.contains("protected web staging"));
    assert!(!settings.contains("Changes are applied when the server stops"));
    let queue = html(&mut app, "/quma/api/queue/content").await;
    assert!(queue.contains("Staged Changes") && queue.contains("not installed"));
}

#[actix_web::test]
async fn workbench_library_groups_membership_only() {
    let mut app = TestAppBuilder::new()
        .with_user("admin", "pass", "admin")
        .with_user("player", "pass", "player")
        .with_mod(42, "Library Mod", "1.2")
        .build()
        .await;
    seed_stage(&app);
    let (id, file, before) = {
        let db = app.db.lock();
        let id = db.get_mod_by_forge_id(42).unwrap().unwrap().id;
        db.insert_file(id, "BepInEx/plugins/library.dll", None, None)
            .unwrap();
        let file = app.dirs().spt_server.join("BepInEx/plugins/library.dll");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, b"deployed payload").unwrap();
        (id, file, format!("{:?}", db.list_pending_ops().unwrap()))
    };
    app.login_as("admin", "pass").await;
    let csrf = app.csrf_token_from("/quma/mods").await;
    let mut body = serde_json::json!({"csrf_token":"bad", "groups":[{"name":"Library group","slug":"library-group","tier":"optional","exclude_headless":true,"members":[id]}]});
    assert_eq!(
        app.post_json("/quma/mods/groups", &body).await.status(),
        403
    );
    body["csrf_token"] = csrf.into();
    assert_eq!(
        app.post_json("/quma/mods/groups", &body).await.status(),
        200
    );
    {
        let db = app.db.lock();
        let group = db.get_group_by_slug("library-group").unwrap().unwrap();
        assert_eq!(db.get_mods_in_group(group.id).unwrap()[0].id, id);
        let installed = db.get_mod(id).unwrap().unwrap();
        assert_eq!(installed.version, "1.2");
        assert!(!installed.disabled);
        assert_eq!(format!("{:?}", db.list_pending_ops().unwrap()), before);
        assert_eq!(std::fs::read(&file).unwrap(), b"deployed payload");
        assert_eq!(db.get_files_for_mod(id).unwrap().len(), 1);
    }
    let groups = html(&mut app, "/quma/api/mods/groups").await;
    assert!(groups.contains("Save membership") && groups.contains("does not stage"));
    let selected = html(
        &mut app,
        "/quma/mods?tab=installed&group=library-group&q=Library&sort=version&dir=desc",
    )
    .await;
    assert!(selected.contains("value=\"library-group\" selected"));
    assert!(selected.contains("group=library-group") && selected.contains("Staged update"));
    let missing = html(&mut app, "/quma/api/mods/list?group=missing").await;
    assert!(missing.contains("No mods match your filter."));
    app.login_as("player", "pass").await;
    assert_eq!(
        app.post_json("/quma/mods/groups", &body).await.status(),
        403
    );
}

#[actix_web::test]
async fn workbench_library_removal_journal_controls() {
    let mut app = TestAppBuilder::new()
        .with_user("admin", "pass", "admin")
        .build()
        .await;
    {
        let db = app.db.lock();
        for (row, status, reason) in [
            (900, "applied", "genuine automatic removal"),
            (901, "uncertain", "unresolved legacy reservation"),
        ] {
            db.conn()
                .execute(
                    "INSERT INTO queue_removals(row_id,status,reason) VALUES (?1,?2,?3)",
                    rusqlite::params![row, status, reason],
                )
                .unwrap();
            let id = db.conn().last_insert_rowid();
            db.conn()
                .execute(
                    "INSERT INTO queue_removal_subjects(removal_id,subject_key) VALUES (?1,?2)",
                    rusqlite::params![id, format!("mod:local:{row}")],
                )
                .unwrap();
        }
        assert_eq!(db.recent_queue_outcomes().unwrap().len(), 2);
    }
    app.login_as("admin", "pass").await;
    let body = html(&mut app, "/quma/api/queue/content").await;
    assert!(
        body.contains("genuine automatic removal")
            && body.contains("unresolved legacy reservation")
    );
}

#[actix_web::test]
#[ignore = "private loopback browser fixture; controlled via evidence markers"]
async fn workbench_library_browser_fixture() {
    let app = TestAppBuilder::new()
        .with_user("admin", "fixture-only", "admin")
        .with_user("player", "fixture-only", "player")
        .with_user("stager", "fixture-only", "player")
        .with_mod(42, "Library Mod", "1.2")
        .with_mod(44, "Second Mod", "2.0")
        .build()
        .await;
    seed_stage(&app);
    {
        let db = app.db.lock();
        for forge in [42, 44] {
            let id = db.get_mod_by_forge_id(forge).unwrap().unwrap().id;
            let file = format!("SPT/user/mods/library-{forge}/payload");
            let path = app.dirs().spt_server.join(&file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, b"unchanged deployed payload").unwrap();
            db.insert_file(id, &file, None, None).unwrap();
        }
        db.create_role(
            "stager",
            "Stager",
            &[spt_quartermaster::db::rbac::Permission::ModsDisable],
        )
        .unwrap();
        let id = db.get_user_by_username("stager").unwrap().unwrap().id;
        db.update_user_role(id, "stager").unwrap();
    }
    let (handle, port) = app.serve_loopback().await;
    let evidence = std::path::Path::new(".superpowers/sdd/2026-12-03-dashboard-workbench");
    let stop = evidence.join("task-6-browser.stop");
    let refresh = evidence.join("task-6-browser.refresh");
    assert!(!stop.exists());
    std::fs::write(
        evidence.join("task-6-browser-ready.json"),
        serde_json::json!({"url":format!("http://127.0.0.1:{port}")}).to_string(),
    )
    .unwrap();
    println!("PRIVATE FIXTURE READY http://127.0.0.1:{port}");
    for _ in 0..1800 {
        if stop.exists() {
            break;
        }
        if refresh.exists() {
            std::fs::remove_file(&refresh).unwrap();
            let _ = app
                .app_state
                .events
                .send(spt_quartermaster::web::sse::ServerEvent::ModsChanged);
        }
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    }
    handle.stop(true).await;
    assert!(stop.exists(), "fixture timed out");
    std::fs::remove_file(stop).unwrap();
    for (forge, version) in [(42, "1.2"), (44, "2.0")] {
        let installed = app.db.lock().get_mod_by_forge_id(forge).unwrap().unwrap();
        assert_eq!(installed.version, version);
        assert!(!installed.disabled);
        assert_eq!(
            std::fs::read(
                app.dirs()
                    .spt_server
                    .join(format!("SPT/user/mods/library-{forge}/payload"))
            )
            .unwrap(),
            b"unchanged deployed payload"
        );
    }
}
