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
async fn workbench_desktop_library_first() {
    let mut app = TestAppBuilder::new()
        .with_user("admin", "pass", "admin")
        .with_user("player", "pass", "player")
        .with_mod(42, "Library Mod", "1.2")
        .build()
        .await;
    for (user, can_install) in [("admin", true), ("player", false)] {
        app.login_as(user, "pass").await;
        let body = html(&mut app, "/quma/mods").await;
        let table = body.find("id=\"mod-list-table\"").unwrap();
        assert!(
            body.find("id=\"filter-q\"").unwrap() < table
                && table < body.find("id=\"updates-carousel-inner\"").unwrap(),
            "the installed mod filters and rows must precede runtime and update extras"
        );
        assert!(table < body.find("id=\"library-environment\"").unwrap());
        assert_eq!(body.contains("id=\"open-mod-discovery\""), can_install);
        let dialog = body.split_once("<dialog id=\"mod-discovery\"");
        assert_eq!(dialog.is_some(), can_install);
        if let Some((_, dialog)) = dialog {
            let (attrs, panel) = dialog.split_once('>').unwrap();
            let panel = panel.split_once("</dialog>").unwrap().0;
            assert!(!attrs.split_whitespace().any(|attr| attr == "open"));
            assert!(panel.contains("id=\"install-search\"") && panel.contains("autofocus"));
            assert!(
                panel.contains("action=\"/quma/mods/install\"")
                    && panel.contains("method=\"dialog\"")
            );
        } else {
            assert!(!body.contains("id=\"install-form\""));
        }
    }

    let mut empty = TestAppBuilder::new()
        .with_user("admin", "pass", "admin")
        .build()
        .await;
    empty.login_as("admin", "pass").await;
    let body = html(&mut empty, "/quma/mods").await;
    assert!(body.contains("No mods installed.") && body.contains("id=\"open-mod-discovery\""));
}

async fn discovery_fixture() -> common::TestApp {
    use serde_json::json;
    use wiremock::{
        matchers::{method, path, query_param},
        Mock, MockServer, ResponseTemplate,
    };

    let forge = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/mods"))
        .and(query_param("query", "no-match"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": []})))
        .mount(&forge)
        .await;
    for unavailable in ["/mod/45", "/mod/45/versions"] {
        Mock::given(method("GET"))
            .and(path(unavailable))
            .respond_with(ResponseTemplate::new(503))
            .mount(&forge)
            .await;
    }
    for (id, name) in [
        (43, "Current fixture"),
        (46, "Recovered fixture"),
        (48, "Delayed fixture"),
    ] {
        let mut response = ResponseTemplate::new(200).set_body_json(json!({"data": {
            "id": id, "name": name, "slug": "search-fixture", "fika_compatibility": true
        }}));
        if id == 48 {
            response = response.set_delay(std::time::Duration::from_secs(3));
        }
        Mock::given(method("GET"))
            .and(path(format!("/mod/{id}")))
            .respond_with(response)
            .mount(&forge)
            .await;
    }
    for endpoint in ["/mod/46", "/mod/46/versions"] {
        Mock::given(method("GET"))
            .and(path(endpoint))
            .respond_with(ResponseTemplate::new(503))
            .up_to_n_times(4)
            .with_priority(1)
            .mount(&forge)
            .await;
    }
    Mock::given(method("GET"))
        .and(path("/mod/46/versions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": [
            {"id":460, "version":"1.0.0", "spt_version":"3.10.0"}
        ]})))
        .mount(&forge)
        .await;
    Mock::given(method("GET"))
        .and(path("/mod/47/versions"))
        .respond_with(|req: &wiremock::Request| {
            if req
                .url
                .query_pairs()
                .any(|(key, _)| key == "filter[spt_version]")
            {
                return ResponseTemplate::new(503);
            }
            ResponseTemplate::new(200).set_body_json(json!({"data": [
                {"id": 470, "version": "1.0.0", "spt_version": "3.10.0"}
            ]}))
        })
        .mount(&forge)
        .await;
    Mock::given(method("GET"))
        .and(path("/mod/42"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": {
            "id": 42, "name": "Keyboard fixture", "slug": "keyboard-fixture",
            "fika_compatibility": true
        }})))
        .mount(&forge)
        .await;
    Mock::given(method("GET"))
        .and(path("/mod/42/versions"))
        .respond_with(|req: &wiremock::Request| {
            let mut versions = vec![
                json!({"id":421, "version":"1.4.0", "spt_version":"3.10.0"}),
                json!({"id":420, "version":"1.3.0", "spt_version":"3.10.0"}),
            ];
            if !req
                .url
                .query_pairs()
                .any(|(key, _)| key == "filter[spt_version]")
            {
                versions.insert(
                    0,
                    json!({"id":422, "version":"2.0.0", "spt_version":"4.0.0"}),
                );
            }
            ResponseTemplate::new(200).set_body_json(json!({"data": versions}))
        })
        .mount(&forge)
        .await;
    TestAppBuilder::new()
        .with_mock_server(forge)
        .with_user("admin", "fixture-only", "admin")
        .with_user("player", "fixture-only", "player")
        .with_mod(44, "Installed fixture", "1.0")
        .build()
        .await
}

fn has_choice_button(body: &str, value: &str) -> bool {
    body.split("<button")
        .skip(1)
        .filter_map(|button| button.split_once('>').map(|(attrs, _)| attrs))
        .any(|attrs| attrs.contains("type=\"button\"") && attrs.contains(value))
}

#[actix_web::test]
async fn workbench_discovery_keyboard_options() {
    let mut app = discovery_fixture().await;
    app.login_as("admin", "fixture-only").await;
    let results = html(&mut app, "/quma/api/mods/search?q=42").await;
    assert!(results.contains("Keyboard fixture"));
    assert!(
        has_choice_button(&results, "data-mod-id=\"42\""),
        "Forge results must be keyboard-operable without submitting the install form"
    );
    assert!(
        !results.contains("/compat-check"),
        "do not query every result's versions on load"
    );
    let versions = html(&mut app, "/quma/api/mods/42/versions?all=true").await;
    assert!(!versions.contains("version-card selected"));
    for id in [420, 421, 422] {
        assert!(has_choice_button(
            &versions,
            &format!("data-version-id=\"{id}\"")
        ));
    }
    assert_eq!(versions.matches("aria-pressed=\"false\"").count(), 3);
    let installed = html(&mut app, "/quma/mods").await;
    assert!(installed.contains("id=\"install-target-version\""));
    assert!(installed.contains("Latest compatible version"));
    app.login_as("player", "fixture-only").await;
    assert_eq!(app.get("/quma/api/mods/search?q=42").await.status(), 403);
    assert_eq!(app.get("/quma/api/mods/42/versions").await.status(), 403);
}

#[actix_web::test]
async fn workbench_request_search_keyboard_options() {
    let mut app = discovery_fixture().await;
    {
        let db = app.db.lock();
        let requester = db.get_user_by_username("player").unwrap().unwrap().id;
        db.create_mod_request(
            requester,
            99,
            "Fika fixture",
            None,
            None,
            "compatible",
            None,
        )
        .unwrap();
    }
    app.login_as("player", "fixture-only").await;
    let results = html(&mut app, "/quma/api/requests/search?q=42").await;
    assert!(results.contains("Keyboard fixture"));
    assert!(has_choice_button(&results, "data-mod-id=\"42\""));
    let requests = html(&mut app, "/quma/mods?tab=requests").await;
    assert!(requests.contains("for=\"mod-search-input\""));
    assert!(requests.contains(">Compatible</span>"));
}

#[actix_web::test]
async fn workbench_forge_quiet_and_no_matches_are_distinct() {
    let mut app = discovery_fixture().await;
    app.login_as("admin", "fixture-only").await;
    for area in ["mods", "requests"] {
        let route = format!("/quma/api/{area}/search");
        let untouched = html(&mut app, &route).await;
        let too_short = html(&mut app, &format!("{route}?q=x")).await;
        assert!(untouched.trim().is_empty() && too_short.trim().is_empty());
        let empty = html(&mut app, &format!("{route}?q=no-match")).await;
        assert!(
            empty.contains("No matching mods found"),
            "{area}: empty result needs a status"
        );
    }
}

#[actix_web::test]
async fn workbench_forge_service_failure_is_not_a_missing_mod() {
    let mut app = discovery_fixture().await;
    app.login_as("admin", "fixture-only").await;
    for area in ["mods", "requests"] {
        let route = format!("/quma/api/{area}/search");
        let missing = html(&mut app, &format!("{route}?q=41")).await;
        assert!(missing.contains("ID 41 not found") && !missing.contains("data-retry-search"));
        let failed = html(&mut app, &format!("{route}?q=45")).await;
        assert!(
            failed.contains("Could not reach SPT Forge")
                && failed.contains("data-retry-search")
                && !failed.contains("not found"),
            "{area}: provider failure must be distinguishable and retryable"
        );
    }
}

#[actix_web::test]
async fn workbench_version_lookup_distinguishes_failure_and_unknown() {
    let mut app = discovery_fixture().await;
    app.login_as("admin", "fixture-only").await;
    let failed = html(&mut app, "/quma/api/mods/45/versions").await;
    assert!(failed.contains("Could not load versions") && failed.contains("data-retry-versions"));
    assert!(!failed.contains("No versions available"));
    let unknown = html(&mut app, "/quma/api/mods/47/versions?all=true").await;
    assert!(has_choice_button(&unknown, "data-version-id=\"470\""));
    assert!(
        unknown.contains("SPT compatibility unknown") && !unknown.contains(">Incompatible</span>")
    );
}

#[actix_web::test]
async fn workbench_invalid_pin_never_falls_back_to_latest() {
    let mut app = discovery_fixture().await;
    app.login_as("admin", "fixture-only").await;
    let csrf = app.csrf_token_from("/quma/mods").await;
    let response = app
        .post_form(
            "/quma/mods/install",
            &format!("mod_ref=42&version_id=wrong&csrf_token={csrf}"),
        )
        .await;
    assert_eq!(
        response.status(),
        400,
        "an invalid explicit pin must be rejected"
    );
    let requests = app._mock_server.received_requests().await.unwrap();
    assert!(!requests
        .iter()
        .any(|req| req.url.path() == "/mod/42/versions"));
    let db = app.db.lock();
    assert!(db.list_pending_ops().unwrap().is_empty());
    assert!(db.get_mod_by_forge_id(42).unwrap().is_none());
}

#[actix_web::test]
#[ignore = "private loopback Forge keyboard fixture; explicit ready and stop directory"]
async fn workbench_discovery_keyboard_fixture() {
    let evidence =
        std::path::PathBuf::from(std::env::var_os("QUMA_KEYBOARD_EVIDENCE_DIR").unwrap());
    let app = discovery_fixture().await;
    let (handle, port) = app.serve_loopback().await;
    let stop = evidence.join("stop");
    assert!(!stop.exists());
    let tmp = evidence.join("ready.tmp");
    std::fs::write(&tmp, port.to_string()).unwrap();
    std::fs::rename(tmp, evidence.join("ready")).unwrap();
    for _ in 0..240 {
        if stop.exists() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    }
    handle.stop(true).await;
    assert!(stop.exists(), "fixture timed out");
    let db = app.db.lock();
    assert!(db.list_pending_ops().unwrap().is_empty());
    for id in [42, 43, 46, 48] {
        assert!(!db.has_active_request_for_mod(id).unwrap());
        assert!(db.get_mod_by_forge_id(id).unwrap().is_none());
    }
    std::fs::remove_file(evidence.join("ready")).unwrap();
    std::fs::remove_file(stop).unwrap();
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
    assert!(installed.contains("href=\"/quma/mods\" aria-current=\"page\">Mods"));
    assert!(installed.contains("tab=requests") && installed.contains("q=Library"));
    let staged = html(&mut app, "/quma/mods?tab=staged&q=Library").await;
    assert!(staged.contains("data-review-scope=\"protected\""));
    assert!(staged.contains("href=\"/quma/mods?tab=staged\" aria-current=\"page\">Staged changes"));
    assert!(!staged.contains("href=\"/quma/mods\" aria-current=\"page\">Mods"));
    assert!(!staged.contains("id=\"install-form\""));
    let requests = html(&mut app, "/quma/mods?tab=requests").await;
    assert!(requests.contains("id=\"request-workbench\""));
    assert!(requests.contains("href=\"/quma/mods\" aria-current=\"page\">Mods"));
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
