#[allow(dead_code)]
mod common;
#[path = "common/queue_inspection.rs"]
mod queue_inspection;

use common::{TestApp, TestAppBuilder};
use serde_json::{json, Value};
use spt_quartermaster::{db::rbac::Permission, web::sse::ServerEvent};
use std::sync::{
    atomic::{AtomicU8, Ordering},
    Arc,
};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn forge_offer_response(
    origin: &str,
    current_id: i64,
    version: &str,
    target: Option<(i64, &str)>,
) -> ResponseTemplate {
    let updates: Vec<_> = target.into_iter().map(|(id, next)| json!({
        "current_version": {"id": current_id, "mod_id": 42, "name": "Fixture mod", "version": version},
        "recommended_version": {"id": id, "version": next, "link": format!("{origin}/fixture-archive")},
        "update_reason": "newer"
    })).collect();
    ResponseTemplate::new(200).set_body_json(json!({"data": {
        "spt_version": "3.10.0", "updates": updates, "blocked_updates": [],
        "up_to_date": [], "incompatible_with_spt": []
    }}))
}

async fn offer_app() -> (TestApp, Arc<AtomicU8>) {
    let server = MockServer::start().await;
    let origin = server.uri();
    let revision = Arc::new(AtomicU8::new(0));
    let revision_for_mock = revision.clone();
    Mock::given(method("GET"))
        .and(path("/mods/updates"))
        .respond_with(
            move |_: &wiremock::Request| match revision_for_mock.load(Ordering::SeqCst) {
                0 => forge_offer_response(&origin, 1, "1.0", Some((420, "2.0"))),
                1 => forge_offer_response(&origin, 2, "1.0", None),
                2 => forge_offer_response(&origin, 3, "2.0", Some((430, "3.0"))),
                _ => unreachable!(),
            },
        )
        .mount(&server)
        .await;
    let app = TestAppBuilder::new()
        .with_user("manager", "fixture-only", "admin")
        .with_user("reader", "fixture-only", "player")
        .with_mod(42, "Fixture mod", "1.0")
        .with_mock_server(server)
        .build()
        .await;
    (app, revision)
}

async fn installed_html(app: &mut TestApp, url: &str) -> String {
    let response = app.get(url).await;
    assert_eq!(response.status(), 200);
    String::from_utf8(actix_web::test::read_body(response).await.to_vec()).unwrap()
}

fn offer_key(html: &str) -> &str {
    html.split_once(r#"data-update-row=""#)
        .expect("installed table supplies exact row identity for manager")
        .1
        .split_once('"')
        .unwrap()
        .0
}

#[actix_web::test]
async fn installed_status_supplies_inert_exact_offer_for_current_row_only() {
    let (mut app, revision) = offer_app().await;
    app.login_as("manager", "fixture-only").await;
    let page = installed_html(&mut app, "/quma/mods?tab=installed").await;
    let table = installed_html(&mut app, "/quma/api/mods/list?q=Fixture").await;
    assert!(
        app._mock_server
            .received_requests()
            .await
            .unwrap()
            .is_empty(),
        "installed table and filters must not await offer providers"
    );
    let key = offer_key(&table);
    assert_eq!(offer_key(&page), key);
    let local_id = app.db.lock().get_mod_by_forge_id(42).unwrap().unwrap().id;
    assert!(table.contains(&format!(r#"id="mod-version-{local_id}">1.0</span>"#)));
    assert!(table.contains(&format!(
        r#"id="installed-mod-{local_id}" data-installed-link"#
    )));
    assert!(table.contains(&format!(
        r#"method="post" action="/quma/mods/{local_id}/update""#
    )));
    assert!(table.contains(r#"name="csrf_token""#));

    let response = app.get("/quma/api/mods/update-status").await;
    assert_eq!(response.status(), 200);
    assert_eq!(response.headers().get("cache-control").unwrap(), "no-store");
    assert!(response.headers().get("set-cookie").is_none());
    let body: Value = actix_web::test::read_body_json(response).await;
    let status = &body[key];
    assert_eq!(status["status"], "available");
    assert_eq!(status["version"], "2.0");
    let target: Value = serde_json::from_str(status["target"].as_str().unwrap()).unwrap();
    assert_eq!(
        (target["local_id"].as_i64(), target["version_id"].as_i64()),
        (Some(local_id), Some(420))
    );
    assert!(!body.to_string().contains("csrf_token"));
    assert!(!body.to_string().contains("hx-swap"));

    app.db.lock().update_mod(local_id, 2, "1.0").unwrap();
    revision.store(1, Ordering::SeqCst);
    let changed = installed_html(&mut app, "/quma/api/mods/list").await;
    assert_ne!(
        offer_key(&changed),
        key,
        "same displayed version, different Forge version identity"
    );
    assert!(changed.contains(&format!(r#"id="mod-version-{local_id}">1.0</span>"#)));

    let refreshed = app.get("/quma/api/mods/update-status").await;
    let refreshed: Value = actix_web::test::read_body_json(refreshed).await;
    assert!(refreshed.get(key).is_none());
    assert_eq!(
        refreshed[offer_key(&changed)]["status"],
        "none",
        "old Forge result cannot be relabeled with a new installed identity"
    );

    app.login_as("reader", "fixture-only").await;
    let reader = installed_html(&mut app, "/quma/mods?tab=installed").await;
    let reader_table = installed_html(&mut app, "/quma/api/mods/list").await;
    for html in [reader, reader_table] {
        assert!(!html.contains("data-update-row") && !html.contains("stage-update-"));
        assert!(!html.contains("/quma/api/mods/update-status"));
    }
    assert_eq!(app.get("/quma/api/mods/update-status").await.status(), 403);
    assert_eq!(app._mock_server.received_requests().await.unwrap().len(), 2);
}

#[actix_web::test]
async fn installed_github_update_remains_a_hint_not_a_new_row_action() {
    let server = MockServer::start().await;
    let asset = format!("{}/fixture.zip", server.uri());
    Mock::given(method("GET"))
        .and(path("/repos/fixture/project/releases/latest"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "tag_name": "v2.0", "assets": [{"name": "mod.zip", "browser_download_url": asset}]
        })))
        .mount(&server)
        .await;
    let mut app = TestAppBuilder::new()
        .with_user("manager", "fixture-only", "admin")
        .with_mock_server(server)
        .build()
        .await;
    let id = app
        .db
        .lock()
        .insert_mod(
            None,
            None,
            "GitHub fixture",
            None,
            "1.0",
            "url",
            Some("https://github.com/fixture/project/releases/download/v1.0/mod.zip"),
            None,
        )
        .unwrap();
    app.login_as("manager", "fixture-only").await;
    let table = installed_html(&mut app, "/quma/api/mods/list").await;
    let key = offer_key(&table);
    assert!(table.contains(&format!(r#"id="mod-version-{id}">1.0</span>"#)));
    assert!(table.contains("data-update-hint"));
    assert!(!table.contains("data-update-submit"));
    let response = app.get("/quma/api/mods/update-status").await;
    let status: Value = actix_web::test::read_body_json(response).await;
    assert_eq!(status[key]["status"], "available");
    assert_eq!(status[key]["version"], "2.0");
}

#[actix_web::test]
#[ignore = "private Installed offer browser fixture; loopback Actix and WireMock only"]
async fn installed_offer_browser_fixture() {
    use std::{path::PathBuf, time::Duration};
    let evidence = PathBuf::from(std::env::var_os("QUMA_TEST_INSTALLED_OFFER_EVIDENCE").unwrap());
    let command = evidence.join("command");
    let ready = evidence.join("ready");
    assert!(evidence.is_absolute() && evidence.is_dir() && !command.exists() && !ready.exists());
    let (app, revision) = offer_app().await;
    let id = app.db.lock().get_mod_by_forge_id(42).unwrap().unwrap().id;
    let (server, port) = app.serve_loopback().await;
    std::fs::write(&ready, format!("http://127.0.0.1:{port}\n")).unwrap();
    let mut ticks = tokio::time::interval(Duration::from_millis(50));
    let mut stopped = false;
    for _ in 0..7200 {
        ticks.tick().await;
        let Ok(action) = std::fs::read_to_string(&command) else {
            continue;
        };
        std::fs::remove_file(&command).unwrap();
        match action.trim() {
            "refresh" => {}
            "reinstall" => {
                app.db.lock().update_mod(id, 2, "1.0").unwrap();
                revision.store(1, Ordering::SeqCst);
            }
            "offer" => {
                app.db.lock().update_mod(id, 3, "2.0").unwrap();
                revision.store(2, Ordering::SeqCst);
            }
            "stop" => {
                stopped = true;
                break;
            }
            _ => panic!("unknown private Installed fixture command"),
        }
        // Do not manually invalidate: the old cached result belongs to a different installed snapshot.
        let _ = app.app_state.events.send(ServerEvent::ModsChanged);
    }
    server.stop(true).await;
    std::fs::remove_file(&ready).unwrap();
    assert!(stopped, "private Installed fixture timed out");
    let db = app.db.lock();
    assert!(db.list_pending_ops().unwrap().is_empty());
    let installed = db.get_mod(id).unwrap().unwrap();
    assert_eq!(
        (installed.forge_version_id, installed.version.as_str()),
        (Some(3), "2.0")
    );
    assert_eq!(db.list_mods().unwrap().len(), 1);
    std::fs::write(
        evidence.join("verified"),
        "one fixture row; no staged operations\n",
    )
    .unwrap();
}

#[test]
#[ignore = "private real-HTMX race/consent fixture; uses inspection double and evidence-file controls"]
fn workbench_library_refresh_browser_fixture() {
    queue_inspection::inspected("workbench_library_refresh_browser_fixture", || {
        actix_web::rt::System::new().block_on(refresh_fixture());
    });
}

async fn refresh_fixture() {
    let mut app = TestAppBuilder::new()
        .with_user("manager", "fixture-only", "admin")
        .with_user("stager", "fixture-only", "player")
        .with_mod(41, "Alpha", "1.0")
        .with_mod(42, "Beta", "2.0")
        .with_mod(43, "Gamma", "3.0")
        .with_managed_container("stopped")
        .build()
        .await;
    let ids = {
        let db = app.db.lock();
        db.create_role("disable-only", "Disable only", &[Permission::ModsDisable])
            .unwrap();
        let actor = db.get_user_by_username("stager").unwrap().unwrap().id;
        assert_eq!(db.update_user_role(actor, "disable-only").unwrap(), 1);
        let ids: Vec<i64> = [41, 42, 43]
            .iter()
            .map(|id| db.get_mod_by_forge_id(*id).unwrap().unwrap().id)
            .collect();
        db.set_mod_disabled(ids[1], true).unwrap();
        db.save_groups_atomic(&[(
            "Alpha group".into(),
            "alpha".into(),
            "required".into(),
            false,
            vec![ids[0]],
        )])
        .unwrap();
        for (id, name) in ids.iter().zip(["Alpha", "Beta", "Gamma"]) {
            let file = format!("SPT/user/mods/{name}/payload");
            let path = app.dirs().spt_server.join(&file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, b"private fixture payload").unwrap();
            db.insert_file(*id, &file, None, None).unwrap();
        }
        ids
    };
    app.login_as("stager", "fixture-only").await;
    let csrf = app.csrf_token_from("/quma/mods").await;
    let response = app
        .post_form(
            &format!("/quma/mods/{}/toggle-disable", ids[0]),
            &format!("csrf_token={csrf}&desired=disable"),
        )
        .await;
    assert_eq!(response.status(), 303);
    let (server, port) = app.serve_loopback().await;
    let evidence = std::path::Path::new(".superpowers/sdd/2026-12-03-dashboard-workbench");
    let command = evidence.join("task-6-fix1-browser.command");
    let ready = evidence.join("task-6-fix1-browser-ready.json");
    assert!(
        !command.exists(),
        "stale fixture command must not be replayed"
    );
    std::fs::write(
        ready,
        serde_json::json!({"url":format!("http://127.0.0.1:{port}")}).to_string(),
    )
    .unwrap();
    println!(
        "PRIVATE REFRESH FIXTURE READY http://127.0.0.1:{port}; inspection double, no real Podman"
    );
    let mut stopped = false;
    let mut interval = tokio::time::interval(std::time::Duration::from_millis(100));
    for _ in 0..18000 {
        interval.tick().await;
        let Ok(action) = std::fs::read_to_string(&command) else {
            continue;
        };
        std::fs::remove_file(&command).unwrap();
        match action.trim() {
            "stage" | "enable" => {
                let (id, desired) = if action.trim() == "stage" {
                    (ids[2], "disable")
                } else {
                    (ids[0], "enable")
                };
                let response = app
                    .post_form(
                        &format!("/quma/mods/{id}/toggle-disable"),
                        &format!("csrf_token={csrf}&desired={desired}"),
                    )
                    .await;
                assert_eq!(response.status(), 303);
                let _ = app.app_state.events.send(ServerEvent::ModsChanged);
            }
            "refresh" => {
                let _ = app.app_state.events.send(ServerEvent::ModsChanged);
            }
            "clear" => {
                let db = app.db.lock();
                for row in db.list_pending_ops().unwrap() {
                    db.cancel_pending_tree(row.id).unwrap();
                }
                let _ = app.app_state.events.send(ServerEvent::ModsChanged);
            }
            "check" => {}
            "stop" => {
                stopped = true;
            }
            _ => panic!("unknown private fixture command"),
        }
        let db = app.db.lock();
        let installed: Vec<_> = ids.iter().map(|id| {
            let item = db.get_mod(*id).unwrap().unwrap();
            serde_json::json!({"name":item.name,"version":item.version,"disabled":item.disabled})
        }).collect();
        std::fs::write(evidence.join("task-6-fix1-browser-state.json"), serde_json::json!({"action":action.trim(),"pending":db.list_pending_ops().unwrap().len(),"installed":installed}).to_string()).unwrap();
        if stopped {
            break;
        }
    }
    server.stop(true).await;
    assert!(stopped, "private fixture timed out");
    for (id, version) in ids.iter().zip(["1.0", "2.0", "3.0"]) {
        assert_eq!(
            app.db.lock().get_mod(*id).unwrap().unwrap().version,
            version
        );
    }
}
