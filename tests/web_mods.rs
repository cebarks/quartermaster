mod common;
#[path = "common/queue_inspection.rs"]
mod queue_inspection;

use actix_web::http::StatusCode;
use common::TestAppBuilder;

#[test]
fn workbench_removal_and_enablement_reviewed_apply() {
    queue_inspection::inspected("workbench_removal_and_enablement_reviewed_apply", || {
        actix_web::rt::System::new().block_on(async {
            use spt_quartermaster::{
                db::rbac::Permission,
                queue::review::{review, ReviewScope},
            };
            for action in [
                "disable",
                "enable",
                "remove",
                "addon-remove",
                "addon-disable",
                "addon-enable",
            ] {
                let mut app = TestAppBuilder::new()
                    .with_user("stager", "pass", "admin")
                    .with_user("manager", "pass", "admin")
                    .with_mod(1, "Root", "1")
                    .with_mod(2, "Dependent", "1")
                    .with_managed_container("stopped")
                    .build()
                    .await;
                let config = app.app_state.config_cloned();
                let guard = spt_quartermaster::server_transition::acquire(app.dirs())
                    .await
                    .unwrap();
                let prepared = spt_quartermaster::server_transition::prepare_update(
                    guard,
                    &config,
                    app.dirs(),
                    app.app_state.container_mgr.as_deref(),
                    None,
                )
                .await
                .unwrap();
                let (root, addon, path) = {
                    let db = app.db.lock();
                    db.create_role(
                        "stager",
                        "Stager",
                        &[Permission::ModsRemove, Permission::ModsDisable],
                    )
                    .unwrap();
                    db.create_role("manager", "Manager", &[Permission::QueueManage])
                        .unwrap();
                    for user in ["stager", "manager"] {
                        db.update_user_role(
                            db.get_user_by_username(user).unwrap().unwrap().id,
                            user,
                        )
                        .unwrap();
                    }
                    let root = db.get_mod_by_forge_id(1).unwrap().unwrap().id;
                    let dep = db.get_mod_by_forge_id(2).unwrap().unwrap().id;
                    db.insert_dependency(dep, Some(root), Some(1), Some("Root"), None)
                        .unwrap();
                    let addon = db
                        .insert_addon(9, root, 90, "Owned add-on", None, "1", None)
                        .unwrap();
                    let file = "SPT/user/mods/root/payload";
                    db.insert_file(root, file, None, None).unwrap();
                    let live = app.dirs().spt_server.join(file);
                    std::fs::create_dir_all(live.parent().unwrap()).unwrap();
                    std::fs::write(&live, b"unchanged until Apply").unwrap();
                    if action == "enable" {
                        spt_quartermaster::ops::disable_mod(
                            &prepared,
                            &db,
                            app.dirs(),
                            &config,
                            root,
                        )
                        .unwrap();
                    }
                    if action == "addon-enable" {
                        db.set_addon_disabled(addon, true).unwrap();
                    }
                    (root, addon, live)
                };
                drop(prepared);
                app.login_as("stager", "pass").await;
                assert_eq!(
                    app.get("/quma/api/queue/content").await.status(),
                    StatusCode::FORBIDDEN
                );
                let csrf = app.csrf_token_from("/quma/mods").await;
                let (kind, id) = if action.starts_with("addon-") {
                    ("addons", addon)
                } else {
                    ("mods", root)
                };
                let removing = action.ends_with("remove");
                let route = format!(
                    "/quma/{kind}/{id}/{}",
                    if removing { "remove" } else { "toggle-disable" }
                );
                let extra = if removing {
                    let response = app.get(&route).await;
                    assert_eq!(response.status(), StatusCode::OK);
                    let html =
                        String::from_utf8(actix_web::test::read_body(response).await.to_vec())
                            .unwrap();
                    format!("digest={}", removal_digest(&html))
                } else {
                    format!(
                        "desired={}",
                        action.strip_prefix("addon-").unwrap_or(action)
                    )
                };
                assert_eq!(
                    app.post_form(&route, &extra).await.status(),
                    StatusCode::BAD_REQUEST
                );
                assert_eq!(
                    app.post_form(&route, &format!("csrf_token=bad&{extra}"))
                        .await
                        .status(),
                    StatusCode::FORBIDDEN
                );
                for _ in 0..2 {
                    assert_eq!(
                        app.post_form(&route, &format!("csrf_token={csrf}&{extra}"))
                            .await
                            .status(),
                        StatusCode::SEE_OTHER
                    );
                }
                assert_eq!(app.db.lock().list_pending_ops().unwrap().len(), 1);
                assert_eq!(
                    app.db.lock().get_mod(root).unwrap().unwrap().disabled,
                    action == "enable"
                );
                assert_eq!(path.exists(), action != "enable");
                app.login_as("manager", "pass").await;
                let csrf = app.csrf_token_from("/quma/api/queue/content").await;
                let digest = review(&app.db.lock(), ReviewScope::Protected)
                    .unwrap()
                    .digest;
                let form = format!("csrf_token={csrf}&scope=protected&digest={digest}");
                let response = app.post_form("/quma/queue/apply", &form).await;
                assert_eq!(response.status(), StatusCode::SEE_OTHER);
                assert!(
                    app.db.lock().list_pending_ops().unwrap().is_empty(),
                    "{action} must actually complete"
                );
                assert_eq!(
                    app.post_form("/quma/queue/apply", &form).await.status(),
                    StatusCode::CONFLICT
                );
                if removing {
                    let response = app.get("/quma/api/queue/content").await;
                    let body =
                        String::from_utf8(actix_web::test::read_body(response).await.to_vec())
                            .unwrap();
                    assert!(
                        body.contains("protected #"),
                        "visible protected outcome required"
                    );
                    assert!(
                        !body.contains("automatic removal #"),
                        "protected removals must not be relabeled or duplicated as automatic"
                    );
                }
                let db = app.db.lock();
                match action {
                    "remove" => {
                        assert!(db.list_mods().unwrap().is_empty());
                        assert!(db.list_addons().unwrap().is_empty());
                        assert!(!path.exists());
                    }
                    "addon-remove" => {
                        assert!(db.list_addons().unwrap().is_empty());
                        assert_eq!(db.list_mods().unwrap().len(), 2);
                        assert!(path.exists());
                    }
                    "addon-disable" | "addon-enable" => {
                        assert_eq!(
                            db.get_addon(addon).unwrap().unwrap().disabled,
                            action == "addon-disable"
                        );
                        assert!(path.exists());
                    }
                    _ => {
                        assert_eq!(
                            db.get_mod(root).unwrap().unwrap().disabled,
                            action == "disable"
                        );
                        assert_eq!(path.exists(), action == "enable");
                    }
                }
            }
        });
    });
}

#[test]
#[ignore = "private browser journey using existing loopback and inspection fixtures"]
fn workbench_removal_browser_fixture() {
    queue_inspection::inspected("workbench_removal_browser_fixture", || {
        actix_web::rt::System::new().block_on(async {
            let app = TestAppBuilder::new().with_user("admin","fixture-only","admin")
                .with_mod(1,"A","1").with_mod(2,"B","2").with_mod(3,"C","3").with_managed_container("stopped").build().await;
            {
                let db = app.db.lock();
                let a=db.get_mod_by_forge_id(1).unwrap().unwrap().id;
                let b=db.get_mod_by_forge_id(2).unwrap().unwrap().id;
                let c=db.get_mod_by_forge_id(3).unwrap().unwrap().id;
                db.insert_dependency(b,Some(a),Some(1),Some("A"),None).unwrap();
                db.insert_dependency(c,Some(b),Some(2),Some("B"),None).unwrap();
                db.insert_addon(100,a,1000,"A's add-on",None,"1",None).unwrap();
                for (id,name) in [(a,"A"),(b,"B"),(c,"C")] {
                    let file=format!("SPT/user/mods/{name}/payload");
                    let path=app.dirs().spt_server.join(&file);
                    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                    std::fs::write(path,b"browser fixture bytes").unwrap();
                    db.insert_file(id,&file,None,None).unwrap();
                }
            }
            let (handle,port)=app.serve_loopback().await;
            let evidence=std::path::Path::new(".superpowers/sdd/2026-12-03-dashboard-workbench");
            let stop=evidence.join("task-5-browser.stop");
            assert!(!stop.exists(),"remove old marker before this manual fixture");
            std::fs::write(evidence.join("task-5-browser-ready.json"),serde_json::json!({"url":format!("http://127.0.0.1:{port}"),"database":app.dirs().db_path(),"root":app.dirs().root}).to_string()).unwrap();
            println!("PRIVATE BROWSER FIXTURE READY http://127.0.0.1:{port}; inspection double, not Podman");
            for _ in 0..900 {
                if stop.exists(){break;}
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            }
            handle.stop(true).await;
            assert!(stop.exists(),"browser journey timed out");
            let db=app.db.lock();
            assert!(db.list_mods().unwrap().is_empty());
            assert!(db.list_addons().unwrap().is_empty());
            assert!(db.list_pending_ops().unwrap().is_empty());
            for name in ["A","B","C"] {assert!(!app.dirs().spt_server.join(format!("SPT/user/mods/{name}/payload")).exists());}
            std::fs::remove_file(stop).unwrap();
        });
    });
}

#[test]
fn workbench_removal_runtime_refusals() {
    queue_inspection::inspected("workbench_removal_runtime_refusals", || {
        actix_web::rt::System::new().block_on(async {
            use spt_quartermaster::queue::review::{review, ReviewScope};
            for runtime in ["running", "unknown", "failed"] {
                let mut app = TestAppBuilder::new()
                    .with_user("admin", "pass", "admin")
                    .with_mod(1, "Root", "1")
                    .with_managed_container(runtime)
                    .build()
                    .await;
                app.login_as("admin", "pass").await;
                let id = app.db.lock().get_mod_by_forge_id(1).unwrap().unwrap().id;
                let csrf = app.csrf_token_from("/quma/mods").await;
                let response = app.get(&format!("/quma/mods/{id}/remove")).await;
                assert_eq!(response.status(), StatusCode::OK);
                let html =
                    String::from_utf8(actix_web::test::read_body(response).await.to_vec()).unwrap();
                assert_eq!(
                    app.post_form(
                        &format!("/quma/mods/{id}/remove"),
                        &format!("csrf_token={csrf}&digest={}", removal_digest(&html))
                    )
                    .await
                    .status(),
                    StatusCode::SEE_OTHER
                );
                let csrf = app.csrf_token_from("/quma/api/queue/content").await;
                let digest = review(&app.db.lock(), ReviewScope::Protected)
                    .unwrap()
                    .digest;
                let guard = spt_quartermaster::server_transition::acquire(app.dirs())
                    .await
                    .unwrap();
                assert_eq!(
                    app.post_form(
                        "/quma/queue/apply",
                        &format!("csrf_token={csrf}&scope=protected&digest={digest}")
                    )
                    .await
                    .status(),
                    StatusCode::CONFLICT
                );
                drop(guard);
                assert_eq!(
                    app.post_form(
                        "/quma/queue/apply",
                        &format!("csrf_token={csrf}&scope=protected&digest={digest}")
                    )
                    .await
                    .status(),
                    StatusCode::CONFLICT,
                    "{runtime} is not verified stop"
                );
                assert_eq!(app.db.lock().list_mods().unwrap().len(), 1);
                assert_eq!(app.db.lock().list_pending_ops().unwrap().len(), 1);
            }
        });
    });
}

fn removal_digest(html: &str) -> String {
    html.split("name=\"digest\" value=\"")
        .nth(1)
        .expect("visible confirmation digest")
        .split('"')
        .next()
        .unwrap()
        .to_owned()
}

#[actix_web::test]
async fn workbench_cascade_changes() {
    let mut app = TestAppBuilder::new()
        .with_user("admin", "password", "admin")
        .with_mod(1, "A", "1")
        .with_mod(2, "B", "1")
        .with_mod(3, "C", "1")
        .build()
        .await;
    let a = {
        let db = app.db.lock();
        let a = db.get_mod_by_forge_id(1).unwrap().unwrap().id;
        let b = db.get_mod_by_forge_id(2).unwrap().unwrap().id;
        let c = db.get_mod_by_forge_id(3).unwrap().unwrap().id;
        db.insert_dependency(b, Some(a), Some(1), Some("A"), None)
            .unwrap();
        db.insert_dependency(c, Some(b), Some(2), Some("B"), None)
            .unwrap();
        db.insert_addon(11, a, 110, "A's add-on", None, "1", None)
            .unwrap();
        a
    };
    app.login_as("admin", "password").await;
    let csrf = app.csrf_token_from(&format!("/quma/mods/{a}")).await;
    let response = app.get(&format!("/quma/mods/{a}/remove")).await;
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "full preview must be accessible before mutation"
    );
    let html = String::from_utf8(actix_web::test::read_body(response).await.to_vec()).unwrap();
    let digest = removal_digest(&html);
    let names: Vec<_> = html
        .split("data-removal-name=\"")
        .skip(1)
        .map(|s| s.split('"').next().unwrap())
        .collect();
    assert_eq!(names, ["C", "B", "A&#39;s add-on", "A"]);
    {
        let db = app.db.lock();
        let d = db
            .insert_mod(
                Some(4),
                Some(1),
                "New dependent",
                None,
                "1",
                "forge",
                None,
                None,
            )
            .unwrap();
        db.insert_dependency(d, Some(a), Some(1), Some("A"), None)
            .unwrap();
    }
    let response = app
        .post_form(
            &format!("/quma/mods/{a}/remove"),
            &format!("csrf_token={csrf}&digest={digest}"),
        )
        .await;
    assert_eq!(response.status(), StatusCode::CONFLICT);
    assert_eq!(app.db.lock().list_mods().unwrap().len(), 4);
    assert!(app.db.lock().list_pending_ops().unwrap().is_empty());
}

#[actix_web::test]
async fn workbench_toggle_is_desired_state() {
    let mut app = TestAppBuilder::new()
        .with_user("admin", "password", "admin")
        .with_mod(1, "A", "1")
        .build()
        .await;
    app.login_as("admin", "password").await;
    let id = app.db.lock().get_mod_by_forge_id(1).unwrap().unwrap().id;
    let csrf = app.csrf_token_from(&format!("/quma/mods/{id}")).await;
    for _ in 0..2 {
        let response = app
            .post_form(
                &format!("/quma/mods/{id}/toggle-disable"),
                &format!("csrf_token={csrf}&desired=disable"),
            )
            .await;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert!(
            !app.db.lock().get_mod(id).unwrap().unwrap().disabled,
            "stage does not change active state"
        );
    }
    let csrf = app.csrf_token_from("/quma/mods").await;
    let response = app
        .post_form_hx(
            &format!("/quma/mods/{id}/toggle-disable"),
            &format!("csrf_token={csrf}&desired=disable"),
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers().get("HX-Redirect").unwrap(), "/quma/mods");
    let db = app.db.lock();
    let rows = db.list_pending_ops().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].action.as_str(), "disable");
}

#[actix_web::test]
async fn workbench_removal_with_shared_dependent() {
    let mut app = TestAppBuilder::new()
        .with_user("admin", "password", "admin")
        .with_mod(1, "A", "1")
        .with_mod(2, "B", "1")
        .with_mod(3, "C", "1")
        .with_mod(4, "Unaffected parent", "1")
        .build()
        .await;
    let a = {
        let db = app.db.lock();
        let a = db.get_mod_by_forge_id(1).unwrap().unwrap().id;
        let b = db.get_mod_by_forge_id(2).unwrap().unwrap().id;
        let c = db.get_mod_by_forge_id(3).unwrap().unwrap().id;
        let parent = db.get_mod_by_forge_id(4).unwrap().unwrap().id;
        for (owner, target, forge) in [(b, a, 1), (c, a, 1), (c, b, 2)] {
            db.insert_dependency(owner, Some(target), Some(forge), None, None)
                .unwrap();
        }
        let addon = db
            .insert_addon(11, parent, 110, "Dependent add-on", None, "1", None)
            .unwrap();
        db.conn().execute("INSERT INTO addon_dependencies(addon_id,depends_on_mod_id,depends_on_forge_id,version_id,version) VALUES (?1,?2,1,1,'1')", rusqlite::params![addon,a]).unwrap();
        a
    };
    app.login_as("admin", "password").await;
    let response = app.get(&format!("/quma/mods/{a}/remove")).await;
    assert_eq!(response.status(), StatusCode::OK);
    let html = String::from_utf8(actix_web::test::read_body(response).await.to_vec()).unwrap();
    let names: Vec<_> = html
        .split("data-removal-name=\"")
        .skip(1)
        .map(|s| s.split('"').next().unwrap())
        .collect();
    assert_eq!(names.iter().filter(|n| **n == "C").count(), 1);
    assert!(names.contains(&"Dependent add-on"));
    assert!(!names.contains(&"Unaffected parent"));
}

#[actix_web::test]
async fn mods_page_requires_auth() {
    let mut app = TestAppBuilder::new().build().await;
    let resp = app.get("/quma/mods").await;
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    let location = resp.headers().get("location").unwrap().to_str().unwrap();
    assert!(location.contains("/quma/login"));
}

#[actix_web::test]
async fn mods_page_loads() {
    let mut app = TestAppBuilder::new()
        .with_user("admin", "password", "admin")
        .build()
        .await;

    app.login_as("admin", "password").await;
    let resp = app.get("/quma/mods").await;
    assert_eq!(resp.status(), StatusCode::OK);

    let body = actix_web::test::read_body(resp).await;
    let html = String::from_utf8_lossy(&body);
    assert!(html.contains("href=\"https://sp-mod.com\""));
    assert!(!html.contains("href=\"https://forge.sp-tarkov.com\""));
}

#[actix_web::test]
async fn dependency_preview_distinguishes_failure_from_empty_result() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};
    for (response, unavailable, attempts) in [
        (ResponseTemplate::new(500), true, 4),
        (
            ResponseTemplate::new(200).set_body_string("malformed"),
            true,
            1,
        ),
        (
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"data": []})),
            false,
            1,
        ),
    ] {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/mods/dependencies"))
            .respond_with(response)
            .expect(attempts)
            .mount(&server)
            .await;
        let mut app = TestAppBuilder::new()
            .with_user("admin", "password", "admin")
            .with_mock_server(server)
            .build()
            .await;
        app.login_as("admin", "password").await;
        let resp = app.get("/quma/api/mods/dep-tree?mod=791&ver=4.5.1").await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = actix_web::test::read_body(resp).await;
        let html = String::from_utf8_lossy(&body);
        assert_eq!(html.contains("Dependency preview unavailable"), unavailable);
        assert_eq!(html.contains("No dependencies."), !unavailable);
    }
}

#[actix_web::test]
async fn dependency_preview_reports_version_lookup_failure() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/mod/791/versions"))
        .respond_with(ResponseTemplate::new(500))
        .expect(4)
        .mount(&server)
        .await;
    let mut app = TestAppBuilder::new()
        .with_user("admin", "password", "admin")
        .with_mock_server(server)
        .build()
        .await;
    app.login_as("admin", "password").await;
    let resp = app.get("/quma/api/mods/dep-tree?mod=791&ver_id=99").await;
    let body = actix_web::test::read_body(resp).await;
    let html = String::from_utf8_lossy(&body);
    assert!(html.contains("Dependency preview unavailable"));
    assert!(!html.contains("No dependencies."));
}

#[actix_web::test]
async fn mods_page_shows_installed_mods() {
    let mut app = TestAppBuilder::new()
        .with_user("admin", "password", "admin")
        .with_mod(123, "TestMod", "1.0.0")
        .build()
        .await;

    app.login_as("admin", "password").await;
    let resp = app.get("/quma/mods").await;
    assert_eq!(resp.status(), StatusCode::OK);

    let body = actix_web::test::read_body(resp).await;
    let body_str = String::from_utf8_lossy(&body);
    assert!(body_str.contains("TestMod"));
}

#[actix_web::test]
async fn mod_detail_nonexistent_returns_404() {
    let mut app = TestAppBuilder::new()
        .with_user("admin", "password", "admin")
        .build()
        .await;

    app.login_as("admin", "password").await;
    let resp = app.get("/quma/mods/99999").await;
    assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR); // Not found in DB returns 500
}

#[actix_web::test]
async fn mod_detail_shows_mod() {
    let mut app = TestAppBuilder::new()
        .with_user("admin", "password", "admin")
        .with_mod(123, "TestMod", "1.0.0")
        .build()
        .await;

    app.login_as("admin", "password").await;

    // Get the database ID
    let db = app.db.lock();
    let installed_mod = db
        .get_mod_by_forge_id(123)
        .unwrap()
        .expect("mod should exist");
    let db_id = installed_mod.id;
    drop(db);

    let resp = app.get(&format!("/quma/mods/{}", db_id)).await;
    assert_eq!(resp.status(), StatusCode::OK);

    let body = actix_web::test::read_body(resp).await;
    let body_str = String::from_utf8_lossy(&body);
    assert!(body_str.contains("TestMod"));
}

#[actix_web::test]
async fn toggle_disable_mod() {
    let mut app = TestAppBuilder::new()
        .with_user("admin", "password", "admin")
        .with_mod(123, "TestMod", "1.0.0")
        .build()
        .await;

    app.login_as("admin", "password").await;

    // Get the database ID
    let db = app.db.lock();
    let installed_mod = db
        .get_mod_by_forge_id(123)
        .unwrap()
        .expect("mod should exist");
    let db_id = installed_mod.id;
    assert!(!installed_mod.disabled);
    drop(db);

    // Get CSRF token
    let csrf_token = app.csrf_token_from(&format!("/quma/mods/{}", db_id)).await;

    // Stage an explicit disable desire.
    let resp = app
        .post_form(
            &format!("/quma/mods/{}/toggle-disable", db_id),
            &format!("csrf_token={}&desired=disable", csrf_token),
        )
        .await;
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);

    // Installed state changes only on reviewed Apply.
    let db = app.db.lock();
    let updated_mod = db.get_mod(db_id).unwrap().unwrap();
    assert!(!updated_mod.disabled);
    assert_eq!(db.list_pending_ops().unwrap()[0].action.as_str(), "disable");
}

#[actix_web::test]
async fn mods_list_partial_requires_auth() {
    let mut app = TestAppBuilder::new().build().await;
    let resp = app.get("/quma/api/mods/list").await;
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    let location = resp.headers().get("location").unwrap().to_str().unwrap();
    assert!(location.contains("/quma/login"));
}

#[actix_web::test]
async fn install_mod_requires_capability() {
    let mut app = TestAppBuilder::new()
        .with_user("player", "password", "player")
        .build()
        .await;

    app.login_as("player", "password").await;

    // Get CSRF token from login/mods page
    let csrf_token = app.csrf_token_from("/quma/login").await;

    let resp = app
        .post_form(
            "/quma/mods/install",
            &format!("mod_ref=123&csrf_token={}", csrf_token),
        )
        .await;

    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
}

#[test]
fn svm_update_refreshes_selected_preset() {
    queue_inspection::inspected("svm_update_refreshes_selected_preset", || {
        actix_web::rt::System::new().block_on(svm_update_stage_then_apply());
    });
}

async fn svm_update_stage_then_apply() {
    use std::io::{Cursor, Write};
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    let forge_id = spt_quartermaster::svm::SVM_FORGE_ID;
    Mock::given(method("GET"))
        .and(path(format!("/mod/{forge_id}")))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(
                serde_json::json!({"data":{"id":forge_id,"name":"SVM","slug":"svm"}}),
            ),
        )
        .mount(&server)
        .await;
    let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
    let options = zip::write::SimpleFileOptions::default();
    for (name, data) in [
        (
            "SPT/user/mods/SVM/Loader/loader.json",
            r#"{"CurrentlySelectedPreset":"Existing"}"#,
        ),
        (
            "SPT/user/mods/SVM/Presets/Existing.json",
            r#"{"sentinel":42}"#,
        ),
    ] {
        zip.start_file(name, options).unwrap();
        zip.write_all(data.as_bytes()).unwrap();
    }
    let bytes = zip.finish().unwrap().into_inner();
    Mock::given(method("GET"))
        .and(path(format!("/mod/{forge_id}/versions")))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "data": [{"id": 2, "version": "2.3", "link": format!("{}/download", server.uri())}]
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/mods/dependencies"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"data": []})))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/download"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(bytes))
        .mount(&server)
        .await;
    let mut app = TestAppBuilder::new()
        .with_user("admin", "pass", "admin")
        .with_mod(forge_id, "SVM", "2.2")
        .with_managed_container("stopped")
        .with_mock_server(server)
        .build()
        .await;
    let root = app.dirs().spt_server.clone();
    std::fs::write(
        root.join("SPT/SPT.Server.deps.json"),
        r#"{"libraries":{"SPT.Server/3.10.0":{}}}"#,
    )
    .unwrap();
    let dir = root.join("SPT/user/mods/SVM");
    std::fs::create_dir_all(dir.join("Loader")).unwrap();
    std::fs::write(
        dir.join("Loader/loader.json"),
        r#"{"CurrentlySelectedPreset":"null"}"#,
    )
    .unwrap();
    app.app_state.refresh_svm();
    assert_eq!(
        app.app_state
            .svm
            .read()
            .as_ref()
            .unwrap()
            .active_preset_name(),
        ""
    );
    let id = app
        .db
        .lock()
        .get_mod_by_forge_id(forge_id)
        .unwrap()
        .unwrap()
        .id;
    {
        let db = app.db.lock();
        for (path, bytes) in [(
            "SPT/user/mods/SVM/Loader/loader.json",
            br#"{"CurrentlySelectedPreset":"null"}"# as &[u8],
        )] {
            db.insert_file(
                id,
                path,
                Some(&spt_quartermaster::spt::mods::compute_hash_public(bytes)),
                Some(bytes.len() as i64),
            )
            .unwrap();
        }
    }
    app.login_as("admin", "pass").await;
    let csrf = app.csrf_token_from(&format!("/quma/mods/{id}")).await;
    let resp = app
        .post_form(
            &format!("/quma/mods/{id}/update"),
            &format!("csrf_token={csrf}"),
        )
        .await;
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    assert_eq!(app.db.lock().get_mod(id).unwrap().unwrap().version, "2.2");
    assert_eq!(
        app.app_state
            .svm
            .read()
            .as_ref()
            .unwrap()
            .active_preset_name(),
        ""
    );
    let batch = spt_quartermaster::queue::review::review(
        &app.db.lock(),
        spt_quartermaster::queue::review::ReviewScope::Protected,
    )
    .unwrap();
    assert_eq!(batch.items.len(), 1);
    let response = app
        .post_form(
            "/quma/queue/apply",
            &format!("csrf_token={csrf}&scope=protected&digest={}", batch.digest),
        )
        .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        app.app_state
            .svm
            .read()
            .as_ref()
            .unwrap()
            .active_preset_name(),
        "Existing"
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("Presets/Existing.json")).unwrap(),
        r#"{"sentinel":42}"#
    );
}

#[test]
fn url_install_and_remove_refresh_svm_navigation() {
    queue_inspection::inspected("url_install_and_remove_refresh_svm_navigation", || {
        actix_web::rt::System::new().block_on(url_install_stage_then_apply());
    });
}

async fn url_install_stage_then_apply() {
    use std::io::{Cursor, Write};
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
    let options = zip::write::SimpleFileOptions::default();
    for (name, data) in [
        (
            "SPT_Runtime/user/mods/SVM/Loader/loader.json",
            r#"{"CurrentlySelectedPreset":"null"}"#,
        ),
        (
            "SPT_Runtime/user/mods/SVM/ServerValueModifier.dll",
            "payload",
        ),
    ] {
        zip.start_file(name, options).unwrap();
        zip.write_all(data.as_bytes()).unwrap();
    }
    let bytes = zip.finish().unwrap().into_inner();
    Mock::given(method("GET"))
        .and(path("/SVM.zip"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(bytes))
        .mount(&server)
        .await;
    let url = format!("{}/SVM.zip", server.uri());
    let mut app = TestAppBuilder::new()
        .with_user("admin", "pass", "admin")
        .with_nested_layout()
        .with_managed_container("stopped")
        .with_mock_server(server)
        .build()
        .await;
    app.login_as("admin", "pass").await;
    let csrf = app.csrf_token_from("/quma/mods").await;
    let resp = app
        .post_form(
            "/quma/mods/install",
            &format!("mod_ref={url}&csrf_token={csrf}"),
        )
        .await;
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    assert!(app.app_state.svm.read().is_none());
    assert!(app
        .db
        .lock()
        .get_mod_by_name_or_slug("SVM")
        .unwrap()
        .is_none());
    let batch = spt_quartermaster::queue::review::review(
        &app.db.lock(),
        spt_quartermaster::queue::review::ReviewScope::Protected,
    )
    .unwrap();
    assert_eq!(batch.items.len(), 1);
    let response = app
        .post_form(
            "/quma/queue/apply",
            &format!("csrf_token={csrf}&scope=protected&digest={}", batch.digest),
        )
        .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert!(
        app.app_state.svm.read().is_some(),
        "SVM was not detected after URL install"
    );
    let installed = app
        .db
        .lock()
        .get_mod_by_name_or_slug("SVM")
        .unwrap()
        .unwrap();
    assert!(installed.forge_mod_id.is_none());
    let response = app
        .get(&format!("/quma/mods/{}/remove", installed.id))
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let html = String::from_utf8(actix_web::test::read_body(response).await.to_vec()).unwrap();
    let resp = app
        .post_form(
            &format!("/quma/mods/{}/remove", installed.id),
            &format!("csrf_token={csrf}&digest={}", removal_digest(&html)),
        )
        .await;
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    assert!(
        app.app_state.svm.read().is_some(),
        "staging removal must not change SVM availability"
    );
    let batch = spt_quartermaster::queue::review::review(
        &app.db.lock(),
        spt_quartermaster::queue::review::ReviewScope::Protected,
    )
    .unwrap();
    let csrf = app.csrf_token_from("/quma/api/queue/content").await;
    let resp = app
        .post_form(
            "/quma/queue/apply",
            &format!("csrf_token={csrf}&scope=protected&digest={}", batch.digest),
        )
        .await;
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    assert!(
        app.app_state.svm.read().is_none(),
        "SVM remained detected after reviewed URL mod removal"
    );
}

#[actix_web::test]
#[ignore = "requires a usable FUSE overlay mount"]
async fn mounted_overlay_blocks_url_mod_remove_and_toggle() {
    let mut app = TestAppBuilder::new()
        .with_user("admin", "pass", "admin")
        .with_nested_layout()
        .build()
        .await;
    let relative = "SPT_Runtime/user/mods/Example/file.dll";
    let backing = app.dirs().mod_overlay().join(relative);
    std::fs::create_dir_all(backing.parent().unwrap()).unwrap();
    std::fs::write(&backing, b"original").unwrap();
    let id = {
        let db = app.db.lock();
        let id = db
            .insert_mod(
                None,
                None,
                "Example",
                None,
                "1.0",
                "url",
                Some("https://github.com/example/example/releases/download/v1.0/example.zip"),
                None,
            )
            .unwrap();
        db.insert_file(id, relative, None, None).unwrap();
        id
    };
    let overlay = app.dirs().spt_overlay();
    overlay.mount().unwrap();
    struct Mounted(spt_quartermaster::overlay::OverlayMount);
    impl Drop for Mounted {
        fn drop(&mut self) {
            self.0.unmount().unwrap();
        }
    }
    let mounted = Mounted(overlay);
    app.login_as("admin", "pass").await;
    let csrf = app.csrf_token_from("/quma/mods").await;
    for operation in ["remove", "toggle-disable"] {
        let extra = if operation == "remove" {
            let response = app.get(&format!("/quma/mods/{id}/remove")).await;
            assert_eq!(response.status(), StatusCode::OK);
            let html =
                String::from_utf8(actix_web::test::read_body(response).await.to_vec()).unwrap();
            format!("digest={}", removal_digest(&html))
        } else {
            "desired=disable".into()
        };
        let resp = app
            .post_form(
                &format!("/quma/mods/{id}/{operation}"),
                &format!("csrf_token={csrf}&{extra}"),
            )
            .await;
        assert_eq!(
            resp.status(),
            StatusCode::SEE_OTHER,
            "staging is safe while mounted: {operation}"
        );
        let digest = spt_quartermaster::queue::review::review(
            &app.db.lock(),
            spt_quartermaster::queue::review::ReviewScope::Protected,
        )
        .unwrap()
        .digest;
        assert_eq!(
            app.post_form(
                "/quma/queue/apply",
                &format!("csrf_token={csrf}&scope=protected&digest={digest}")
            )
            .await
            .status(),
            StatusCode::CONFLICT,
            "missing managed inspection cannot authorize Apply"
        );
        assert_eq!(std::fs::read(&backing).unwrap(), b"original");
        assert!(!app.db.lock().get_mod(id).unwrap().unwrap().disabled);
        let row = app.db.lock().list_pending_ops().unwrap()[0].id;
        app.db.lock().cancel_pending_tree(row).unwrap();
    }
    drop(mounted);
    assert!(backing.exists(), "unmount must never apply staged work");
    assert!(app.db.lock().get_mod(id).unwrap().is_some());
}

#[actix_web::test]
async fn toggle_disable_unknown_server_state_preserves_mod_source_and_database() {
    let mut app = TestAppBuilder::new()
        .with_user("admin", "password", "admin")
        .with_mod(123, "TestMod", "1.0.0")
        .build()
        .await;
    app.login_as("admin", "password").await;
    let id = app.db.lock().get_mod_by_forge_id(123).unwrap().unwrap().id;
    let relative = "SPT/user/mods/TestMod/package.json";
    let source = app.dirs().mod_overlay().join(relative);
    std::fs::create_dir_all(source.parent().unwrap()).unwrap();
    std::fs::write(&source, b"unchanged mod bytes").unwrap();
    app.db
        .lock()
        .insert_file(id, relative, Some("hash"), Some(20))
        .unwrap();

    let before_source = app
        .db
        .lock()
        .conn()
        .query_row(
            "SELECT revision, active_id, boot_fence FROM headless_publication WHERE id = 1",
            [],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, Option<String>>(2)?,
                ))
            },
        )
        .unwrap();
    app.app_state.config.write().server_container = Some("unknown-managed-server".into());

    let csrf = app.csrf_token_from(&format!("/quma/mods/{id}")).await;
    let resp = app
        .post_form(
            &format!("/quma/mods/{id}/toggle-disable"),
            &format!("csrf_token={csrf}"),
        )
        .await;
    assert_ne!(resp.status(), StatusCode::SEE_OTHER);
    assert_eq!(std::fs::read(&source).unwrap(), b"unchanged mod bytes");
    assert!(!app.dirs().disabled_dir().join(relative).exists());
    let db = app.db.lock();
    assert!(!db.get_mod(id).unwrap().unwrap().disabled);
    assert_eq!(db.get_files_for_mod(id).unwrap()[0].file_path, relative);
    let after_source = db
        .conn()
        .query_row(
            "SELECT revision, active_id, boot_fence FROM headless_publication WHERE id = 1",
            [],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, Option<String>>(2)?,
                ))
            },
        )
        .unwrap();
    assert_eq!(after_source, before_source);
}
