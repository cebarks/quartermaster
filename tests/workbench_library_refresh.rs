#[allow(dead_code)]
mod common;
#[path = "common/queue_inspection.rs"]
mod queue_inspection;

use common::TestAppBuilder;
use spt_quartermaster::{db::rbac::Permission, web::sse::ServerEvent};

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
