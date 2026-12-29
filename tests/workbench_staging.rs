#[allow(dead_code)]
mod common;
#[path = "common/queue_inspection.rs"]
mod queue_inspection;

use actix_web::http::StatusCode;
use common::TestAppBuilder;
use spt_quartermaster::queue::review::{review, ReviewScope};
use std::io::Write;
use wiremock::{
    matchers::{method, path},
    Mock, MockServer, ResponseTemplate,
};

fn archive(id: i64, bytes: &[u8]) -> Vec<u8> {
    let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    zip.start_file(
        format!("SPT/user/mods/mod-{id}/payload"),
        zip::write::SimpleFileOptions::default(),
    )
    .unwrap();
    zip.write_all(bytes).unwrap();
    zip.finish().unwrap().into_inner()
}

async fn forge_fixture() -> MockServer {
    let server = MockServer::start().await;
    for (id, version) in [(42, 420), (20, 200)] {
        Mock::given(method("GET")).and(path(format!("/mod/{id}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"data":{"id":id,"name":format!("Mod {id}"),"slug":format!("mod-{id}")}}))).mount(&server).await;
        Mock::given(method("GET")).and(path(format!("/mod/{id}/versions")))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"data":[{"id":version,"version":"2.0","link":format!("{}/archive/{id}",server.uri())}]}))).mount(&server).await;
        Mock::given(method("GET"))
            .and(path(format!("/archive/{id}")))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_bytes(archive(id, format!("reviewed {id}").as_bytes())),
            )
            .mount(&server)
            .await;
    }
    Mock::given(method("GET")).and(path("/mods/dependencies"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"data":[{"id":42,"name":"Mod 42","latest_compatible_version":{"id":420,"version":"2.0"},"conflict":false,"dependencies":[{"id":20,"name":"Mod 20","latest_compatible_version":{"id":200,"version":"2.0"},"conflict":false,"dependencies":[]}]}]}))).mount(&server).await;
    server
}

#[actix_web::test]
async fn workbench_library_actor_feedback() {
    use spt_quartermaster::db::rbac::Permission;
    for source in ["forge", "url"] {
        for manager in [false, true] {
            let server = forge_fixture().await;
            let url = format!("{}/archive/42", server.uri());
            let mut app = TestAppBuilder::new()
                .with_user("actor", "pass", if manager { "admin" } else { "player" })
                .with_mock_server(server)
                .build()
                .await;
            if !manager {
                let db = app.db.lock();
                db.create_role("stager", "Stager", &[Permission::ModsInstall])
                    .unwrap();
                let id = db.get_user_by_username("actor").unwrap().unwrap().id;
                assert_eq!(db.update_user_role(id, "stager").unwrap(), 1);
            }
            std::fs::write(
                app.dirs().spt_server.join("SPT/SPT.Server.deps.json"),
                r#"{"libraries":{"SPT.Server/3.10.0":{}}}"#,
            )
            .unwrap();
            app.login_as("actor", "pass").await;
            let csrf = app.csrf_token_from("/quma/mods").await;
            let mod_ref = if source == "forge" {
                "42".into()
            } else {
                urlencoding::encode(&url).into_owned()
            };
            let response = app
                .post_form(
                    "/quma/mods/install",
                    &format!("csrf_token={csrf}&mod_ref={mod_ref}&queued_by=spoofed"),
                )
                .await;
            assert_eq!(response.status(), StatusCode::SEE_OTHER);
            let rows = app.db.lock().list_pending_ops().unwrap();
            assert!(!rows.is_empty());
            assert!(
                rows.iter()
                    .all(|row| row.queued_by.as_deref() == Some("actor")),
                "authenticated provenance, including dependencies"
            );
            let response = app.get("/quma/mods").await;
            let body =
                String::from_utf8(actix_web::test::read_body(response).await.to_vec()).unwrap();
            assert!(body.to_lowercase().contains("staged"));
            assert_eq!(body.contains("View batch"), manager);
            assert!(!body.contains("data-review-digest"));
            assert!(app.db.lock().list_mods().unwrap().is_empty());
        }
    }
}

#[actix_web::test]
async fn workbench_install_permission_fika_and_duplicate_evidence() {
    use spt_quartermaster::db::rbac::Permission;
    let server = forge_fixture().await;
    Mock::given(method("GET")).and(path("/mod/42/versions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"data":[{"id":420,"version":"2.0","fika_compatibility":"incompatible","link":format!("{}/archive/42",server.uri())}]}))).with_priority(1).mount(&server).await;
    let mut app = TestAppBuilder::new()
        .with_user("installer", "password", "player")
        .with_mod(
            spt_quartermaster::config::FIKA_CLIENT_FORGE_ID,
            "Fika",
            "1.0",
        )
        .with_mock_server(server)
        .build()
        .await;
    {
        let db = app.db.lock();
        db.create_role("installer", "Installer", &[Permission::ModsInstall])
            .unwrap();
        let id = db.get_user_by_username("installer").unwrap().unwrap().id;
        assert_eq!(db.update_user_role(id, "installer").unwrap(), 1);
    }
    std::fs::write(
        app.dirs().spt_server.join("SPT/SPT.Server.deps.json"),
        r#"{"libraries":{"SPT.Server/3.10.0":{}}}"#,
    )
    .unwrap();
    app.login_as("installer", "password").await;
    let csrf = app.csrf_token_from("/quma/mods").await;
    for duplicate in [false, true] {
        let response = app
            .post_form(
                "/quma/mods/install",
                &format!("mod_ref=42&version_id=420&csrf_token={csrf}"),
            )
            .await;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        let response = app.get("/quma/mods").await;
        let bytes = actix_web::test::read_body(response).await;
        let html = String::from_utf8_lossy(&bytes);
        assert!(html.contains("Mod 42 v2.0 is Fika INCOMPATIBLE"));
        assert!(html.contains(if duplicate {
            "already staged install"
        } else {
            "staged install"
        }));
        assert!(html.contains("Stage install"));
        assert!(!html.contains("data-review-digest"));
        assert!(!html.contains("href=\"/quma/mods#queue\""));
        assert_eq!(app.db.lock().list_pending_ops().unwrap().len(), 2);
    }
    let root = app
        .db
        .lock()
        .list_pending_ops()
        .unwrap()
        .into_iter()
        .find(|op| op.forge_mod_id == Some(42))
        .unwrap();
    let retained = root.archive_path.unwrap();
    let original = std::fs::read(&retained).unwrap();
    Mock::given(method("GET"))
        .and(path("/archive/42"))
        .respond_with(
            ResponseTemplate::new(200).set_body_bytes(archive(42, b"changed upstream bytes")),
        )
        .with_priority(1)
        .mount(&app._mock_server)
        .await;
    let csrf = app.csrf_token_from("/quma/mods").await;
    let response = app
        .post_form(
            "/quma/mods/install",
            &format!("mod_ref=42&version_id=420&csrf_token={csrf}"),
        )
        .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let response = app.get("/quma/mods").await;
    let bytes = actix_web::test::read_body(response).await;
    let html = String::from_utf8_lossy(&bytes);
    assert!(html.contains("Mod 42: failed"));
    assert_eq!(std::fs::read(retained).unwrap(), original);
    assert_eq!(app.db.lock().list_pending_ops().unwrap().len(), 2);
}

#[test]
fn workbench_update_all_results() {
    queue_inspection::inspected("workbench_update_all_results", || {
        actix_web::rt::System::new().block_on(async {
            for running in [false, true] {
                for queue_changes in [false, true] {
                    bulk_results(running, queue_changes).await;
                }
            }
        });
    });
}

async fn bulk_results(running: bool, queue_changes: bool) {
    let server = forge_fixture().await;
    let updates: Vec<_> = [(42,420), (99,990)].into_iter().map(|(id,version)| serde_json::json!({
        "current_version":{"id":1,"mod_id":id,"name":format!("Mod {id}"),"version":"1.0"},
        "recommended_version":{"id":version,"version":"2.0","link":format!("{}/archive/{id}",server.uri())},
        "update_reason":"newer"
    })).collect();
    Mock::given(method("GET")).and(path("/mods/updates"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"data":{"spt_version":"3.10.0","updates":updates,"blocked_updates":[],"up_to_date":[],"incompatible_with_spt":[]}}))).mount(&server).await;
    let mut app = TestAppBuilder::new()
        .with_user("admin", "password", "admin")
        .with_mod(42, "Mod 42", "1.0")
        .with_mod(99, "Mod 99", "1.0")
        .with_managed_container(if running { "running" } else { "stopped" })
        .with_mock_server(server)
        .build()
        .await;
    app.app_state.config.write().queue_changes = queue_changes;
    std::fs::write(
        app.dirs().spt_server.join("SPT/SPT.Server.deps.json"),
        r#"{"libraries":{"SPT.Server/3.10.0":{}}}"#,
    )
    .unwrap();
    app.login_as("admin", "password").await;
    let csrf = app.csrf_token_from("/quma/mods").await;
    let available = app.get("/quma/api/mods/update-status").await;
    let status: serde_json::Value = actix_web::test::read_body_json(available).await;
    let available = status
        .as_object()
        .unwrap()
        .values()
        .filter(|v| v["status"] == "available")
        .count();
    assert_eq!(
        available, 2,
        "offers do not depend on applying or staging the targets"
    );
    let response = if running {
        app.post_form_hx("/quma/mods/update-all", &format!("csrf_token={csrf}"))
            .await
    } else {
        app.post_form("/quma/mods/update-all", &format!("csrf_token={csrf}"))
            .await
    };
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = actix_web::test::read_body(response).await;
    let html = String::from_utf8_lossy(&bytes);
    assert!(
        html.contains("Mod 42: staged"),
        "success must be attributable"
    );
    assert!(
        html.contains("Mod 99: failed"),
        "failure before version resolution must be attributable"
    );
    assert_eq!(app.db.lock().list_pending_ops().unwrap().len(), 2);
    assert_eq!(
        app.db
            .lock()
            .get_mod_by_forge_id(42)
            .unwrap()
            .unwrap()
            .version,
        "1.0"
    );
    assert_eq!(
        app.db
            .lock()
            .get_mod_by_forge_id(99)
            .unwrap()
            .unwrap()
            .version,
        "1.0"
    );
}

#[actix_web::test]
async fn workbench_mixed_policy_conflict() {
    use spt_quartermaster::db::{
        queue_review::ReviewPolicy,
        users::{InsertPendingOp, QueueAction},
    };
    let mut app = TestAppBuilder::new()
        .with_user("admin", "password", "admin")
        .with_mock_server(forge_fixture().await)
        .build()
        .await;
    std::fs::write(
        app.dirs().spt_server.join("SPT/SPT.Server.deps.json"),
        r#"{"libraries":{"SPT.Server/3.10.0":{}}}"#,
    )
    .unwrap();
    let path = app.dirs().root.join("automatic.zip");
    let original = archive(20, b"automatic original");
    std::fs::write(&path, &original).unwrap();
    app.db
        .lock()
        .insert_pending_op(&InsertPendingOp {
            action: QueueAction::Install,
            forge_mod_id: Some(20),
            forge_version_id: Some(200),
            mod_name: "CLI prerequisite",
            metadata: Some(r#"{"version":"2.0","dependencies":[]}"#),
            queued_by: None,
            item_type: "mod",
            forge_addon_id: None,
            archive_path: path.to_str(),
            source: "forge",
            source_url: None,
            origin: "cli",
            review_policy: ReviewPolicy::CliAutomatic,
        })
        .unwrap();
    app.login_as("admin", "password").await;
    let csrf = app.csrf_token_from("/quma/mods").await;
    let response = app
        .post_form(
            "/quma/mods/install",
            &format!("mod_ref=42&csrf_token={csrf}"),
        )
        .await;
    assert_eq!(
        response.status(),
        StatusCode::SEE_OTHER,
        "failure should return attributable staging feedback"
    );
    let response = app.get("/quma/mods").await;
    let bytes = actix_web::test::read_body(response).await;
    let html = String::from_utf8_lossy(&bytes);
    assert!(html.contains("Mod 42: failed"));
    assert_eq!(app.db.lock().list_pending_ops().unwrap().len(), 1);
    assert_eq!(std::fs::read(path).unwrap(), original);
    assert!(app.db.lock().get_mod_by_forge_id(42).unwrap().is_none());
}

#[actix_web::test]
async fn workbench_mixed_legacy_url_conflict() {
    use spt_quartermaster::db::{
        queue_review::ReviewPolicy,
        users::{InsertPendingOp, QueueAction},
    };
    let server = forge_fixture().await;
    let url = format!("{}/archive/42", server.uri());
    let mut app = TestAppBuilder::new()
        .with_user("admin", "password", "admin")
        .with_mock_server(server)
        .build()
        .await;
    let original = archive(42, b"legacy retained");
    let path = app.dirs().root.join("legacy.zip");
    std::fs::write(&path, &original).unwrap();
    app.db
        .lock()
        .insert_pending_op(&InsertPendingOp {
            action: QueueAction::Install,
            forge_mod_id: None,
            forge_version_id: None,
            mod_name: "42",
            metadata: None,
            queued_by: None,
            item_type: "mod",
            forge_addon_id: None,
            archive_path: path.to_str(),
            source: "url",
            source_url: Some(&url),
            origin: "legacy",
            review_policy: ReviewPolicy::ReviewRequired,
        })
        .unwrap();
    app.login_as("admin", "password").await;
    let csrf = app.csrf_token_from("/quma/mods").await;
    app.post_form(
        "/quma/mods/install",
        &format!("mod_ref={}&csrf_token={csrf}", urlencoding::encode(&url)),
    )
    .await;
    assert_eq!(
        app.db.lock().list_pending_ops().unwrap().len(),
        1,
        "unknown legacy identity must be reconciled, not staged alongside a new alias"
    );
    assert_eq!(std::fs::read(path).unwrap(), original);
}

#[actix_web::test]
async fn workbench_mixed_direct_install_exclusion() {
    use spt_quartermaster::{
        db::{
            queue_review::ReviewPolicy,
            users::{InsertPendingOp, QueueAction},
        },
        ops::{InstallRequest, ModSource},
    };
    let app = TestAppBuilder::new().build().await;
    let pinned = app.dirs().root.join("pinned.zip");
    std::fs::write(&pinned, archive(42, b"root")).unwrap();
    app.db
        .lock()
        .insert_pending_op(&InsertPendingOp {
            action: QueueAction::Install,
            forge_mod_id: Some(42),
            forge_version_id: Some(420),
            mod_name: "Protected root",
            metadata: Some(
                r#"{"version":"2.0","dependencies":[{"forge_mod_id":20,"version_id":200}]}"#,
            ),
            queued_by: None,
            item_type: "mod",
            forge_addon_id: None,
            archive_path: pinned.to_str(),
            source: "forge",
            source_url: None,
            origin: "web",
            review_policy: ReviewPolicy::ReviewRequired,
        })
        .unwrap();
    let direct = app.dirs().root.join("direct.zip");
    std::fs::write(&direct, archive(20, b"unreviewed")).unwrap();
    let config = app.app_state.config.read().clone();
    let guard = spt_quartermaster::server_transition::acquire(app.dirs())
        .await
        .unwrap();
    let prepared = spt_quartermaster::server_transition::prepare_update(
        guard,
        &config,
        app.dirs(),
        None,
        None,
    )
    .await
    .unwrap();
    let db = app.db.lock();
    let result = spt_quartermaster::ops::install_mod_from_archive_prepared(
        &prepared,
        &InstallRequest {
            db: &db,
            dirs: app.dirs(),
            config: &config,
            forge_mod_id: Some(20),
            version_id: Some(200),
            name: "Direct dependency",
            slug: None,
            version: "2.0",
            archive_path: &direct,
            source: ModSource::Forge,
            source_url: None,
            guid: None,
        },
    );
    assert!(
        result.is_err(),
        "direct mutation of an indirect protected subject must fail"
    );
    assert!(db.get_mod_by_forge_id(20).unwrap().is_none());
    assert!(!app
        .dirs()
        .mod_overlay()
        .join("SPT/user/mods/mod-20/payload")
        .exists());
}

#[test]
fn workbench_install_sources_stage() {
    queue_inspection::inspected("workbench_install_sources_stage", || {
        actix_web::rt::System::new().block_on(install_sources_stage());
    });
}

async fn install_sources_stage() {
    for running in [false, true] {
        for queue_changes in [false, true] {
            for source in ["forge", "url", "addon"] {
                let server = forge_fixture().await;
                let url = format!("{}/archive/42", server.uri());
                for endpoint in ["/addon/7", "/addon/7/versions"] {
                    let versions = serde_json::json!([{"id":70,"version":"2.0","link":url,"mod_version_constraint":"^1.0"}]);
                    let data = if endpoint.ends_with("versions") {
                        versions
                    } else {
                        serde_json::json!({"id":7,"name":"Addon 7","mod_id":9,"slug":"addon-7","versions":versions})
                    };
                    Mock::given(method("GET"))
                        .and(path(endpoint))
                        .respond_with(
                            ResponseTemplate::new(200)
                                .set_body_json(serde_json::json!({"data":data})),
                        )
                        .mount(&server)
                        .await;
                }
                Mock::given(method("GET"))
                    .and(path("/addons/dependencies"))
                    .and(wiremock::matchers::query_param("addons", "7:2.0"))
                    .respond_with(
                        ResponseTemplate::new(200)
                            .set_body_json(serde_json::json!({"data":{"7:2.0":[]}})),
                    )
                    .mount(&server)
                    .await;
                let mut app = TestAppBuilder::new()
                    .with_user("admin", "password", "admin")
                    .with_mod(9, "Parent", "1.0")
                    .with_managed_container(if running { "running" } else { "stopped" })
                    .with_mock_server(server)
                    .build()
                    .await;
                app.app_state.config.write().queue_changes = queue_changes;
                std::fs::write(
                    app.dirs().spt_server.join("SPT/SPT.Server.deps.json"),
                    r#"{"libraries":{"SPT.Server/3.10.0":{}}}"#,
                )
                .unwrap();
                app.login_as("admin", "password").await;
                let csrf = app.csrf_token_from("/quma/mods").await;
                let parent = app.db.lock().get_mod_by_forge_id(9).unwrap().unwrap().id;
                let (route, body) = match source {
                    "forge" => (
                        "/quma/mods/install".to_owned(),
                        format!("mod_ref=42&version_id=420&csrf_token={csrf}"),
                    ),
                    "url" => (
                        "/quma/mods/install".to_owned(),
                        format!("mod_ref={}&csrf_token={csrf}", urlencoding::encode(&url)),
                    ),
                    _ => (
                        format!("/quma/mods/{parent}/install-addon"),
                        format!("addon_id=7&csrf_token={csrf}"),
                    ),
                };
                let response = if running {
                    app.post_form_hx(&route, &body).await
                } else {
                    app.post_form(&route, &body).await
                };
                assert_eq!(response.status(), StatusCode::SEE_OTHER, "{source}");
                let batch = review(&app.db.lock(), ReviewScope::Protected).unwrap();
                assert_eq!(
                    batch.items.len(),
                    if source == "forge" { 2 } else { 1 },
                    "{source}"
                );
                assert!(
                    batch.items.iter().all(|item| item.blocked_reason.is_none()),
                    "{source}: {batch:?}"
                );
                assert!(app.db.lock().get_mod_by_forge_id(42).unwrap().is_none());
                assert!(app.db.lock().get_addon_by_forge_id(7).unwrap().is_none());
                assert!(!app
                    .dirs()
                    .mod_overlay()
                    .join("SPT/user/mods/mod-42/payload")
                    .exists());
                app.app_state.config.write().server_container = Some("stopped".into());
                let response = app
                    .post_form(
                        "/quma/queue/apply",
                        &format!("csrf_token={csrf}&scope=protected&digest={}", batch.digest),
                    )
                    .await;
                assert_eq!(response.status(), StatusCode::SEE_OTHER);
                assert_eq!(
                    std::fs::read(
                        app.dirs()
                            .mod_overlay()
                            .join("SPT/user/mods/mod-42/payload")
                    )
                    .unwrap(),
                    b"reviewed 42"
                );
                assert!(
                    app.db.lock().list_pending_ops().unwrap().is_empty(),
                    "{source}"
                );
                match source {
                    "forge" => assert_eq!(
                        app.db
                            .lock()
                            .get_mod_by_forge_id(42)
                            .unwrap()
                            .unwrap()
                            .forge_version_id,
                        Some(420)
                    ),
                    "addon" => assert_eq!(
                        app.db
                            .lock()
                            .get_addon_by_forge_id(7)
                            .unwrap()
                            .unwrap()
                            .forge_version_id,
                        70
                    ),
                    _ => assert!(app
                        .db
                        .lock()
                        .get_mod_by_name_or_slug("42")
                        .unwrap()
                        .unwrap()
                        .forge_mod_id
                        .is_none()),
                }
            }
        }
    }
}

#[test]
fn workbench_update_forge_stage_then_reviewed_apply() {
    queue_inspection::inspected("workbench_update_forge_stage_then_reviewed_apply", || {
        actix_web::rt::System::new().block_on(async {
            for running in [false, true] {
                for queue_changes in [false, true] {
                    let mut app = TestAppBuilder::new()
                        .with_user("admin", "password", "admin")
                        .with_mod(42, "Mod 42", "1.0")
                        .with_managed_container(if running { "running" } else { "stopped" })
                        .with_mock_server(forge_fixture().await).build().await;
                    app.app_state.config.write().queue_changes = queue_changes;
                    std::fs::write(app.dirs().spt_server.join("SPT/SPT.Server.deps.json"), r#"{"libraries":{"SPT.Server/3.10.0":{}}}"#).unwrap();
                    let relative = "SPT/user/mods/mod-42/payload";
                    let live = app.dirs().mod_overlay().join(relative);
                    std::fs::create_dir_all(live.parent().unwrap()).unwrap();
                    let old_bytes = b"old bytes";
                    std::fs::write(&live, old_bytes).unwrap();
                    let installed = {
                        let db = app.db.lock();
                        let installed = db.get_mod_by_forge_id(42).unwrap().unwrap();
                        let hash = spt_quartermaster::spt::mods::compute_hash_public(old_bytes);
                        db.insert_file(installed.id, relative, Some(&hash), Some(old_bytes.len() as i64)).unwrap();
                        installed
                    };
                    app.login_as("admin", "password").await;
                    let csrf = app.csrf_token_from("/quma/mods").await;
                    let body = format!("csrf_token={csrf}");
                    let response = if running {
                        app.post_form_hx(&format!("/quma/mods/{}/update", installed.id), &body).await
                    } else {
                        app.post_form(&format!("/quma/mods/{}/update", installed.id), &body).await
                    };
                    assert_eq!(response.status(), StatusCode::SEE_OTHER);
                    let batch = review(&app.db.lock(), ReviewScope::Protected).unwrap();
                    assert_eq!(batch.items.len(), 2, "one update root plus frozen dependency must stage, running={running}, queue={queue_changes}");
                    assert_eq!(app.db.lock().get_mod(installed.id).unwrap().unwrap().version, "1.0");
                    assert_eq!(std::fs::read(&live).unwrap(), b"old bytes");
                    assert!(app.db.lock().get_mod_by_forge_id(20).unwrap().is_none());
                    assert!(!app.dirs().mod_overlay().join("SPT/user/mods/mod-20/payload").exists());
                    app.app_state.config.write().server_container = Some("stopped".into());
                    let response = app.post_form("/quma/queue/apply", &format!("csrf_token={csrf}&scope=protected&digest={}", batch.digest)).await;
                    assert_eq!(response.status(), StatusCode::SEE_OTHER);
                    let db = app.db.lock();
                    let outcomes = db.recent_queue_outcomes().unwrap();
                    assert!(
                        batch.items.iter().all(|item| outcomes.iter().any(|outcome| {
                            outcome.row_id == item.row_id && outcome.status == "applied"
                        })),
                        "reviewed Apply did not complete (running={running}, queue={queue_changes}): {outcomes:#?}"
                    );
                    assert_eq!(db.get_mod(installed.id).unwrap().unwrap().forge_version_id, Some(420));
                    assert_eq!(std::fs::read(&live).unwrap(), b"reviewed 42");
                    assert_eq!(db.get_mod_by_forge_id(20).unwrap().unwrap().forge_version_id, Some(200));
                    assert!(db.list_pending_ops().unwrap().is_empty());
                }
            }
        });
    });
}
