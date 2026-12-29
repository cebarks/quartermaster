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

fn fix1_pending(app: &common::TestApp) -> (String, Vec<(String, Vec<u8>)>, i64) {
    let db = app.db.lock();
    let rows = db.list_pending_ops().unwrap();
    let bytes = rows
        .iter()
        .filter_map(|r| r.archive_path.as_ref())
        .map(|p| (p.clone(), std::fs::read(p).unwrap()))
        .collect();
    let history = db
        .conn()
        .query_row("SELECT count(*) FROM request_status_log", [], |r| r.get(0))
        .unwrap();
    (format!("{rows:?}"), bytes, history)
}
async fn fix1_mod(
    app: &common::TestApp,
    id: i64,
    version_id: i64,
    version: &str,
    deps: Vec<serde_json::Value>,
) {
    let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    zip.start_file(
        format!("SPT/user/mods/item-{id}/payload"),
        zip::write::SimpleFileOptions::default(),
    )
    .unwrap();
    write!(zip, "target {id}@{version}").unwrap();
    let server = &app._mock_server;
    Mock::given(method("GET"))
        .and(path(format!("/fix1/{id}.zip")))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(zip.finish().unwrap().into_inner()))
        .mount(server)
        .await;
    Mock::given(method("GET")).and(path(format!("/mod/{id}"))).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"data":{"id":id,"name":format!("Mod {id}"),"slug":format!("item-{id}")}}))).with_priority(1).mount(server).await;
    Mock::given(method("GET")).and(path(format!("/mod/{id}/versions"))).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"data":[{"id":version_id,"version":version,"link":format!("{}/fix1/{id}.zip",server.uri())}]}))).with_priority(1).mount(server).await;
    let key = format!("{id}:{version}");
    Mock::given(method("GET"))
        .and(path("/mods/dependencies"))
        .and(wiremock::matchers::query_param("mods", &key))
        .respond_with(ResponseTemplate::new(200).set_body_json(
            serde_json::json!({"data":std::collections::BTreeMap::from([(key.clone(),deps)])}),
        ))
        .with_priority(1)
        .mount(server)
        .await;
}
async fn fix1_addon_deps(app: &common::TestApp, deps: Vec<serde_json::Value>) {
    Mock::given(method("GET"))
        .and(path("/addons/dependencies"))
        .and(wiremock::matchers::query_param("addons", "7:2.0"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"data":{"7:2.0":deps}})),
        )
        .with_priority(1)
        .mount(&app._mock_server)
        .await;
}
async fn fix1_parent_proof(interrupt: bool) {
    let mut app = addon_fixture().await;
    {
        let db = app.db.lock();
        db.conn()
            .execute(
                "UPDATE installed_mods SET forge_mod_id=90 WHERE forge_mod_id=9",
                [],
            )
            .unwrap();
        db.insert_mod(
            Some(20),
            Some(200),
            "Mod 20",
            None,
            "1.0",
            "forge",
            None,
            None,
        )
        .unwrap();
    }
    Mock::given(method("GET"))
        .and(path("/addon/7"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"data":{"id":7,"name":"Addon","mod_id":90}})),
        )
        .with_priority(1)
        .mount(&app._mock_server)
        .await;
    app.login_as("admin", "password").await;
    let csrf = app.csrf_token_from("/quma/mods").await;
    app.post_form(
        "/quma/mods/1/install-addon",
        &format!("addon_id=7&csrf_token={csrf}"),
    )
    .await;
    let rows = app.db.lock().list_pending_ops().unwrap();
    assert_eq!(rows.len(), 2);
    let root = rows.iter().find(|r| r.item_type == "addon").unwrap().id;
    if interrupt {
        app.db.lock().conn().execute_batch(&format!("CREATE TRIGGER fix1_interrupt BEFORE UPDATE OF status ON queue_claims WHEN NEW.status='applied' AND NEW.row_id={root} BEGIN SELECT RAISE(ABORT,'fixture interruption'); END;")).unwrap();
    }
    let requests = app._mock_server.received_requests().await.unwrap().len();
    apply_addon_batch(&mut app).await;
    let addon = app.db.lock().get_addon_by_forge_id(7).unwrap().unwrap();
    assert_eq!(addon.parent_mod_id, 1);
    if interrupt {
        assert_eq!(app.db.lock().list_pending_ops().unwrap().len(), 1);
        app.db
            .lock()
            .conn()
            .execute_batch("DROP TRIGGER fix1_interrupt")
            .unwrap();
        let db = std::sync::Arc::new(parking_lot::Mutex::new(
            spt_quartermaster::db::Database::open(&app.dirs().db_path()).unwrap(),
        ));
        let config = app.app_state.config_cloned();
        let ctx = spt_quartermaster::queue::review::ApplyContext {
            config: &config,
            dirs: app.dirs(),
            forge: &app.app_state.forge,
            container_mgr: app.app_state.container_mgr.as_deref(),
            svm: Some(&app.app_state.svm),
            db: db.clone(),
        };
        let guard = spt_quartermaster::server_transition::acquire(app.dirs())
            .await
            .unwrap();
        let wrong_parent = db.lock().get_mod_by_forge_id(20).unwrap().unwrap().id;
        db.lock()
            .conn()
            .execute(
                "UPDATE installed_addons SET parent_mod_id=?1 WHERE id=?2",
                rusqlite::params![wrong_parent, addon.id],
            )
            .unwrap();
        assert!(
            spt_quartermaster::queue::review::reconcile_claims(&ctx, guard.clone())
                .await
                .unwrap()
                .applied
                .is_empty(),
            "a genuine parent mismatch must remain uncertain"
        );
        assert_eq!(db.lock().list_pending_ops().unwrap().len(), 1);
        db.lock()
            .conn()
            .execute(
                "UPDATE installed_addons SET parent_mod_id=1 WHERE id=?1",
                [addon.id],
            )
            .unwrap();
        assert_eq!(
            spt_quartermaster::queue::review::reconcile_claims(&ctx, guard.clone())
                .await
                .unwrap()
                .applied
                .len(),
            1,
            "F3 recovery must use the named parent, not map order"
        );
        assert!(
            spt_quartermaster::queue::review::reconcile_claims(&ctx, guard)
                .await
                .unwrap()
                .applied
                .is_empty()
        );
    }
    assert!(
        app.db.lock().list_pending_ops().unwrap().is_empty(),
        "F3 valid install must complete despite lower-numbered installed prerequisite"
    );
    assert_eq!(addon_edges(&app.db.lock(), addon.id), vec![20, 30]);
    assert_eq!(
        app._mock_server.received_requests().await.unwrap().len(),
        requests
    );
}
#[test]
fn workbench_install_fix1_f3_parent() {
    queue_inspection::inspected("workbench_install_fix1_f3_parent", || {
        actix_web::rt::System::new().block_on(fix1_parent_proof(false))
    });
}
#[test]
fn workbench_install_fix1_f3_recovery() {
    queue_inspection::inspected("workbench_install_fix1_f3_recovery", || {
        actix_web::rt::System::new().block_on(fix1_parent_proof(true))
    });
}

#[actix_web::test]
async fn workbench_mixed_fix1_f4_child_unstage() {
    let mut app = addon_fixture().await;
    fix1_addon_deps(&app, vec![dependency(20, vec![])]).await;
    app.login_as("admin", "password").await;
    stage_addon(&mut app, 7).await;
    let rows = app.db.lock().list_pending_ops().unwrap();
    assert_eq!(rows.len(), 2);
    let child = rows.iter().find(|r| r.forge_mod_id == Some(20)).unwrap().id;
    let owner = rows.iter().find(|r| r.item_type == "addon").unwrap().id;
    let before = fix1_pending(&app);
    let csrf = app.csrf_token_from("/quma/mods").await;
    app.post_form(
        &format!("/quma/queue/{child}/cancel"),
        &format!("csrf_token={csrf}"),
    )
    .await;
    assert_eq!(
        fix1_pending(&app),
        before,
        "F4 direct child unstage must preserve owner, child, bytes and history"
    );
    let csrf = app.csrf_token_from("/quma/mods").await;
    app.post_form(
        &format!("/quma/queue/{owner}/cancel"),
        &format!("csrf_token={csrf}"),
    )
    .await;
    assert!(app.db.lock().list_pending_ops().unwrap().is_empty());
}

async fn fix1_same_policy(target: i64, addon_first: bool) {
    let mut app = addon_fixture().await;
    if target == 20 {
        app.db
            .lock()
            .insert_mod(
                Some(20),
                Some(200),
                "Mod 20",
                None,
                "1.0",
                "forge",
                None,
                None,
            )
            .unwrap();
    }
    fix1_addon_deps(
        &app,
        if target == 20 {
            vec![dependency(20, vec![])]
        } else {
            vec![]
        },
    )
    .await;
    fix1_mod(
        &app,
        target,
        if target == 20 { 201 } else { 90 },
        "2.0",
        vec![],
    )
    .await;
    app.login_as("admin", "password").await;
    let id = app
        .db
        .lock()
        .get_mod_by_forge_id(target)
        .unwrap()
        .unwrap()
        .id;
    if addon_first {
        stage_addon(&mut app, 7).await;
    } else {
        let csrf = app.csrf_token_from("/quma/mods").await;
        app.post_form(
            &format!("/quma/mods/{id}/update"),
            &format!("csrf_token={csrf}"),
        )
        .await;
    }
    assert_eq!(app.db.lock().list_pending_ops().unwrap().len(), 1);
    let before = fix1_pending(&app);
    if addon_first {
        let csrf = app.csrf_token_from("/quma/mods").await;
        app.post_form(
            &format!("/quma/mods/{id}/update"),
            &format!("csrf_token={csrf}"),
        )
        .await;
    } else {
        stage_addon(&mut app, 7).await;
    }
    assert_eq!(
        fix1_pending(&app),
        before,
        "F5 newer incompatible writer must be rejected in either order"
    );
    assert_eq!(app.db.lock().get_mod(id).unwrap().unwrap().version, "1.0");
}
#[actix_web::test]
async fn workbench_mixed_fix1_f5_addon_first_parent() {
    fix1_same_policy(9, true).await;
}
#[actix_web::test]
async fn workbench_mixed_fix1_f5_parent_first() {
    fix1_same_policy(9, false).await;
}
#[actix_web::test]
async fn workbench_mixed_fix1_f5_addon_first_pin() {
    fix1_same_policy(20, true).await;
}
#[actix_web::test]
async fn workbench_mixed_fix1_f5_pin_first() {
    fix1_same_policy(20, false).await;
}

async fn fix1_ref_intersection(addon_first: bool, nested: bool) {
    let mut app = addon_fixture().await;
    app.db
        .lock()
        .insert_mod(
            Some(20),
            Some(200),
            "Shared installed mod",
            None,
            "1.0",
            "forge",
            None,
            None,
        )
        .unwrap();
    fix1_addon_deps(&app, vec![dependency(20, vec![])]).await;
    let cli_dependency = if nested {
        app.db
            .lock()
            .insert_mod(
                Some(30),
                Some(300),
                "Installed intermediate",
                None,
                "1.0",
                "forge",
                None,
                None,
            )
            .unwrap();
        dependency(30, vec![dependency(20, vec![])])
    } else {
        dependency(20, vec![])
    };
    fix1_mod(&app, 42, 420, "2.0", vec![cli_dependency]).await;
    app.login_as("admin", "password").await;
    let mut config = app.app_state.config_cloned();
    config.server_container = Some("running".into());
    config.queue_changes = true;
    let ctx = spt_quartermaster::cli::common::CliContext {
        dirs: app.dirs().clone(),
        spt_info: spt_quartermaster::spt::detect::read_spt_version(&app.dirs().spt_server).unwrap(),
        config,
        db: spt_quartermaster::db::Database::open(&app.dirs().db_path()).unwrap(),
        forge: app.app_state.forge.clone(),
        container_mgr: Some(spt_quartermaster::container::ContainerManager::new(10).unwrap()),
    };
    if addon_first {
        stage_addon(&mut app, 7).await;
    } else {
        spt_quartermaster::cli::install::run("42", Some("2.0"), None, false, false, &ctx)
            .await
            .unwrap();
    }
    let rows = app.db.lock().list_pending_ops().unwrap();
    assert_eq!(rows.len(), 1);
    assert!(
        rows.iter().all(|r| r.forge_mod_id != Some(20)),
        "intersection has no subject row of its own"
    );
    let before = fix1_pending(&app);
    let result = if addon_first {
        spt_quartermaster::cli::install::run("42", Some("2.0"), None, false, false, &ctx).await
    } else {
        stage_addon(&mut app, 7).await;
        Ok(())
    };
    assert_eq!(
        fix1_pending(&app),
        before,
        "F8 cross-policy installed reference intersection must reject the newer root"
    );
    if addon_first {
        assert!(result.is_err());
    }
    assert_eq!(
        app.db
            .lock()
            .get_mod_by_forge_id(20)
            .unwrap()
            .unwrap()
            .forge_version_id,
        Some(200)
    );
}
#[test]
fn workbench_mixed_fix1_f8_addon_first() {
    queue_inspection::inspected_with_input("workbench_mixed_fix1_f8_addon_first", "y\n", || {
        actix_web::rt::System::new().block_on(fix1_ref_intersection(true, false))
    });
}
#[test]
fn workbench_mixed_fix1_f8_cli_first() {
    queue_inspection::inspected_with_input("workbench_mixed_fix1_f8_cli_first", "y\n", || {
        actix_web::rt::System::new().block_on(fix1_ref_intersection(false, false))
    });
}

#[test]
fn workbench_mixed_fix1_f8_nested_addon_first() {
    queue_inspection::inspected_with_input(
        "workbench_mixed_fix1_f8_nested_addon_first",
        "y\n",
        || actix_web::rt::System::new().block_on(fix1_ref_intersection(true, true)),
    );
}
#[test]
fn workbench_mixed_fix1_f8_nested_cli_first() {
    queue_inspection::inspected_with_input(
        "workbench_mixed_fix1_f8_nested_cli_first",
        "y\n",
        || actix_web::rt::System::new().block_on(fix1_ref_intersection(false, true)),
    );
}

async fn fix1_unsettled_references(orphan: bool) {
    let mut app = addon_fixture().await;
    app.db
        .lock()
        .insert_mod(
            Some(20),
            Some(200),
            "Pinned",
            None,
            "1.0",
            "forge",
            None,
            None,
        )
        .unwrap();
    app.db
        .lock()
        .insert_mod(
            Some(40),
            Some(400),
            "Independent",
            None,
            "1.0",
            "forge",
            None,
            None,
        )
        .unwrap();
    fix1_addon_deps(&app, vec![dependency(20, vec![])]).await;
    fix1_mod(&app, 20, 201, "2.0", vec![]).await;
    fix1_mod(&app, 40, 401, "2.0", vec![]).await;
    app.login_as("admin", "password").await;
    stage_addon(&mut app, 7).await;
    let root = review(&app.db.lock(), ReviewScope::Protected)
        .unwrap()
        .items
        .into_iter()
        .find(|i| i.item_type == "addon")
        .unwrap();
    let other = spt_quartermaster::db::Database::open(&app.dirs().db_path()).unwrap();
    if orphan {
        let csrf = app.csrf_token_from("/quma/mods").await;
        app.post_form(
            &format!("/quma/queue/{}/cancel", root.row_id),
            &format!("csrf_token={csrf}"),
        )
        .await;
        assert!(other.list_pending_ops().unwrap().is_empty());
        // Model a legacy durable claim whose pending row is absent. Current
        // claim/delete guards do not permit creating this state through the UI.
        other
            .conn()
            .execute(
                "INSERT INTO queue_attempts(scope,digest) VALUES ('protected','fix1-orphan')",
                [],
            )
            .unwrap();
        let attempt = other.conn().last_insert_rowid();
        other.conn().execute("INSERT INTO queue_claims(attempt_id,row_id,ordinal,subject_key,archive_path,frozen,required_rows,status) VALUES (?1,?2,0,?3,?4,?5,'[]','uncertain')",rusqlite::params![attempt,root.row_id,root.subject_key,root.artifact.as_ref().unwrap().path,serde_json::to_string(&root).unwrap()]).unwrap();
    } else {
        other.conn().execute_batch(&format!("CREATE TRIGGER fix1_uncertain BEFORE UPDATE OF status ON queue_claims WHEN NEW.status='applied' AND NEW.row_id={} BEGIN SELECT RAISE(ABORT,'fixture interruption'); END;",root.row_id)).unwrap();
        apply_addon_batch(&mut app).await;
        other
            .conn()
            .execute_batch("DROP TRIGGER fix1_uncertain")
            .unwrap();
        let status: String = other
            .conn()
            .query_row(
                "SELECT status FROM queue_claims WHERE row_id=?1",
                [root.row_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(status, "uncertain");
    }
    let before = fix1_pending(&app);
    let id = other.get_mod_by_forge_id(20).unwrap().unwrap().id;
    let csrf = app.csrf_token_from("/quma/mods").await;
    app.post_form(
        &format!("/quma/mods/{id}/update"),
        &format!("csrf_token={csrf}"),
    )
    .await;
    assert_eq!(
        fix1_pending(&app),
        before,
        "unsettled frozen references protect the pin, even without a pending owner row"
    );
    {
        let _guard =
            spt_quartermaster::server_transition::TransitionGuard::try_acquire(app.dirs()).unwrap();
        assert!(
            other
                .insert_pending_op(&spt_quartermaster::db::users::InsertPendingOp {
                    origin: "web",
                    review_policy:
                        spt_quartermaster::db::queue_review::ReviewPolicy::ReviewRequired,
                    action: spt_quartermaster::db::users::QueueAction::Remove,
                    forge_mod_id: Some(20),
                    forge_version_id: None,
                    mod_name: "Pinned",
                    metadata: None,
                    queued_by: None,
                    item_type: "mod",
                    forge_addon_id: None,
                    archive_path: None,
                    source: "forge",
                    source_url: None
                })
                .is_err(),
            "legacy/raw removal admission must honor incoming requirements too"
        );
    }
    assert_eq!(fix1_pending(&app), before);
    let independent = other.get_mod_by_forge_id(40).unwrap().unwrap().id;
    let csrf = app.csrf_token_from("/quma/mods").await;
    app.post_form(
        &format!("/quma/mods/{independent}/update"),
        &format!("csrf_token={csrf}"),
    )
    .await;
    assert!(
        other
            .list_pending_ops()
            .unwrap()
            .iter()
            .any(|p| p.forge_mod_id == Some(40) && p.forge_version_id == Some(401)),
        "unrelated work must still stage"
    );
    assert_eq!(other.get_mod(id).unwrap().unwrap().version, "1.0");
}
#[test]
fn workbench_mixed_fix1_f5_uncertain() {
    queue_inspection::inspected("workbench_mixed_fix1_f5_uncertain", || {
        actix_web::rt::System::new().block_on(fix1_unsettled_references(false))
    });
}
#[test]
fn workbench_mixed_fix1_f5_orphan_claim() {
    queue_inspection::inspected("workbench_mixed_fix1_f5_orphan_claim", || {
        actix_web::rt::System::new().block_on(fix1_unsettled_references(true))
    });
}

#[test]
fn workbench_update_nonforge_and_addon() {
    queue_inspection::inspected("workbench_update_nonforge_and_addon", || {
        actix_web::rt::System::new().block_on(source_updates());
    });
}

#[test]
fn workbench_install_addon_prerequisite_journey() {
    queue_inspection::inspected("workbench_install_addon_prerequisite_journey", || {
        actix_web::rt::System::new().block_on(addon_prerequisite_journey());
    });
}

fn dependency(id: i64, children: Vec<serde_json::Value>) -> serde_json::Value {
    serde_json::json!({"id":id,"name":format!("Mod {id}"),"latest_compatible_version":{"id":id*10,"version":"1.0"},"dependencies":children,"conflict":false})
}

async fn addon_fixture() -> common::TestApp {
    let server = MockServer::start().await;
    for id in [7, 8, 20, 30, 40] {
        let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        zip.start_file(
            format!("SPT/user/mods/item-{id}/payload"),
            zip::write::SimpleFileOptions::default(),
        )
        .unwrap();
        zip.write_all(format!("reviewed {id}").as_bytes()).unwrap();
        Mock::given(method("GET"))
            .and(path(format!("/archive/{id}")))
            .respond_with(
                ResponseTemplate::new(200).set_body_bytes(zip.finish().unwrap().into_inner()),
            )
            .mount(&server)
            .await;
        if id != 7 && id != 8 {
            Mock::given(method("GET")).and(path(format!("/mod/{id}"))).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"data":{"id":id,"name":format!("Mod {id}"),"slug":format!("item-{id}")}}))).mount(&server).await;
            Mock::given(method("GET")).and(path(format!("/mod/{id}/versions"))).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"data":[{"id":id*10,"version":"1.0","link":format!("{}/archive/{id}",server.uri())}]}))).mount(&server).await;
        }
    }
    Mock::given(method("GET"))
        .and(path("/addon/7"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"data":{"id":7,"name":"Addon","mod_id":9}})),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET")).and(path("/addon/7/versions")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"data":[{"id":70,"version":"2.0","link":format!("{}/archive/7",server.uri()),"mod_version_constraint":"^1.0"}]}))).mount(&server).await;
    Mock::given(method("GET"))
        .and(path("/addons/dependencies"))
        .and(wiremock::matchers::query_param("addons", "7:2.0"))
        .and(wiremock::matchers::query_param("spt_version", "3.10.0"))
        .respond_with(ResponseTemplate::new(200).set_body_json(
            serde_json::json!({"data":{"7:2.0":[dependency(20,vec![dependency(30,vec![])])]}}),
        ))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/addon/8"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(
                serde_json::json!({"data":{"id":8,"name":"Shared addon","mod_id":9}}),
            ),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET")).and(path("/addon/8/versions")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"data":[{"id":80,"version":"2.0","link":format!("{}/archive/8",server.uri()),"mod_version_constraint":"^1.0"}]}))).mount(&server).await;
    Mock::given(method("GET"))
        .and(path("/addons/dependencies"))
        .and(wiremock::matchers::query_param("addons", "8:2.0"))
        .respond_with(ResponseTemplate::new(200).set_body_json(
            serde_json::json!({"data":{"8:2.0":[dependency(20,vec![dependency(30,vec![])])]}}),
        ))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/mods/dependencies"))
        .and(wiremock::matchers::query_param("mods", "30:1.0"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"data":{"30:1.0":[]}})),
        )
        .mount(&server)
        .await;
    let app = TestAppBuilder::new()
        .with_user("admin", "password", "admin")
        .with_mod(9, "Parent", "1.0")
        .with_managed_container("stopped")
        .with_mock_server(server)
        .build()
        .await;
    std::fs::write(
        app.dirs().spt_server.join("SPT/SPT.Server.deps.json"),
        r#"{"libraries":{"SPT.Server/3.10.0":{}}}"#,
    )
    .unwrap();
    app
}

async fn addon_prerequisite_journey() {
    let mut app = addon_fixture().await;
    app.login_as("admin", "password").await;
    let csrf = app.csrf_token_from("/quma/mods").await;
    let parent = app.db.lock().get_mod_by_forge_id(9).unwrap().unwrap().id;
    assert_eq!(
        app.post_form(
            &format!("/quma/mods/{parent}/install-addon"),
            &format!("addon_id=7&csrf_token={csrf}")
        )
        .await
        .status(),
        StatusCode::SEE_OTHER
    );
    let batch = review(&app.db.lock(), ReviewScope::Protected).unwrap();
    assert_eq!(
        batch.items.len(),
        3,
        "add-on must stage its actual nested mod prerequisites, not complete without them"
    );
    assert!(app.db.lock().get_mod_by_forge_id(20).unwrap().is_none());
    assert!(app.db.lock().get_addon_by_forge_id(7).unwrap().is_none());
    assert!(!app
        .dirs()
        .mod_overlay()
        .join("SPT/user/mods/item-20/payload")
        .exists());
    assert!(
        batch.items.iter().all(|item| item.blocked_reason.is_none()),
        "{batch:?}"
    );
    let html = actix_web::test::read_body(app.get(&format!("/quma/mods/{parent}")).await).await;
    assert!(String::from_utf8_lossy(&html).contains("Addon: staged install"));
    let before_calls = app._mock_server.received_requests().await.unwrap().len();
    apply_addon_batch(&mut app).await;
    assert_eq!(
        app._mock_server.received_requests().await.unwrap().len(),
        before_calls,
        "Apply must use only frozen sources"
    );
    let addon = app.db.lock().get_addon_by_forge_id(7).unwrap().unwrap();
    assert_eq!(
        addon.id, parent,
        "fixture exercises overlapping mod/addon local IDs"
    );
    let reopened = spt_quartermaster::db::Database::open(&app.dirs().db_path()).unwrap();
    assert_eq!(addon_edges(&reopened, addon.id), vec![20, 30]);
    assert!(reopened.get_dependencies(parent).unwrap().is_empty());
    let mod20 = reopened.get_mod_by_forge_id(20).unwrap().unwrap();
    assert_eq!(
        reopened.get_dependencies(mod20.id).unwrap()[0].depends_on_forge_id,
        Some(30)
    );
    for id in [7, 20, 30] {
        assert_eq!(
            std::fs::read(
                app.dirs()
                    .mod_overlay()
                    .join(format!("SPT/user/mods/item-{id}/payload"))
            )
            .unwrap(),
            format!("reviewed {id}").as_bytes()
        );
    }
    let sibling = reopened
        .insert_addon(8, parent, 80, "Sibling", None, "1.0", None)
        .unwrap();
    reopened
        .conn()
        .execute(
            "INSERT INTO addon_dependencies VALUES (?1,?2,20,200,'1.0')",
            rusqlite::params![sibling, mod20.id],
        )
        .unwrap();
    Mock::given(method("GET")).and(path("/addon/7/versions")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"data":[{"id":71,"version":"3.0","link":format!("{}/archive/7-new",app._mock_server.uri()),"mod_version_constraint":"^1.0"}]}))).with_priority(1).mount(&app._mock_server).await;
    let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    zip.start_file(
        "SPT/user/mods/item-7/payload",
        zip::write::SimpleFileOptions::default(),
    )
    .unwrap();
    zip.write_all(b"addon v3").unwrap();
    Mock::given(method("GET"))
        .and(path("/archive/7-new"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(zip.finish().unwrap().into_inner()))
        .mount(&app._mock_server)
        .await;
    Mock::given(method("GET"))
        .and(path("/addons/dependencies"))
        .and(wiremock::matchers::query_param("addons", "7:3.0"))
        .respond_with(ResponseTemplate::new(200).set_body_json(
            serde_json::json!({"data":{"7:3.0":[dependency(40,vec![dependency(30,vec![])])]}}),
        ))
        .mount(&app._mock_server)
        .await;
    app.app_state.forge.invalidate_cache();
    let csrf = app.csrf_token_from("/quma/mods").await;
    assert_eq!(
        app.post_form(
            &format!("/quma/addons/{}/update", addon.id),
            &format!("csrf_token={csrf}")
        )
        .await
        .status(),
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        app.db.lock().get_addon(addon.id).unwrap().unwrap().version,
        "2.0"
    );
    assert_eq!(
        std::fs::read(
            app.dirs()
                .mod_overlay()
                .join("SPT/user/mods/item-7/payload")
        )
        .unwrap(),
        b"reviewed 7"
    );
    assert_eq!(addon_edges(&reopened, addon.id), vec![20, 30]);
    assert!(app.db.lock().get_mod_by_forge_id(40).unwrap().is_none());
    let batch = review(&app.db.lock(), ReviewScope::Protected).unwrap();
    assert_eq!(
        batch.items.len(),
        2,
        "installed nested prerequisite is recorded, not reinstalled"
    );
    let root = batch
        .items
        .iter()
        .find(|item| item.item_type == "addon")
        .unwrap();
    reopened.conn().execute_batch(&format!("CREATE TRIGGER addon_interrupt BEFORE UPDATE OF status ON queue_claims WHEN NEW.status='applied' AND NEW.row_id={} BEGIN SELECT RAISE(ABORT,'private fixture interrupt'); END;",root.row_id)).unwrap();
    let calls = app._mock_server.received_requests().await.unwrap().len();
    apply_addon_batch(&mut app).await;
    assert_eq!(
        app.db.lock().get_addon(addon.id).unwrap().unwrap().version,
        "3.0"
    );
    assert_eq!(
        std::fs::read(
            app.dirs()
                .mod_overlay()
                .join("SPT/user/mods/item-7/payload")
        )
        .unwrap(),
        b"addon v3"
    );
    assert_eq!(
        addon_edges(&reopened, addon.id),
        vec![20, 30],
        "relation pruning and completion must roll back together"
    );
    assert_eq!(
        reopened.list_pending_ops().unwrap().len(),
        1,
        "failed completion retains last evidence"
    );
    reopened
        .conn()
        .execute_batch("DROP TRIGGER addon_interrupt")
        .unwrap();
    drop(reopened);
    let db = std::sync::Arc::new(parking_lot::Mutex::new(
        spt_quartermaster::db::Database::open(&app.dirs().db_path()).unwrap(),
    ));
    let config = app.app_state.config.read().clone();
    let ctx = spt_quartermaster::queue::review::ApplyContext {
        config: &config,
        dirs: app.dirs(),
        forge: &app.app_state.forge,
        container_mgr: app.app_state.container_mgr.as_deref(),
        svm: Some(&app.app_state.svm),
        db: db.clone(),
    };
    let guard = spt_quartermaster::server_transition::acquire(app.dirs())
        .await
        .unwrap();
    assert_eq!(
        spt_quartermaster::queue::review::reconcile_claims(&ctx, guard.clone())
            .await
            .unwrap()
            .applied
            .len(),
        1
    );
    assert!(
        spt_quartermaster::queue::review::reconcile_claims(&ctx, guard)
            .await
            .unwrap()
            .applied
            .is_empty()
    );
    assert_eq!(addon_edges(&db.lock(), addon.id), vec![30, 40]);
    assert_eq!(addon_edges(&db.lock(), sibling), vec![20]);
    assert!(db.lock().get_dependencies(parent).unwrap().is_empty());
    assert_eq!(
        db.lock().get_dependencies(mod20.id).unwrap()[0].depends_on_forge_id,
        Some(30)
    );
    assert!(db.lock().list_pending_ops().unwrap().is_empty());
    assert_eq!(
        app._mock_server.received_requests().await.unwrap().len(),
        calls,
        "Apply and recovery must not resolve new targets"
    );
}

fn addon_edges(db: &spt_quartermaster::db::Database, addon: i64) -> Vec<i64> {
    db.conn().prepare("SELECT depends_on_forge_id FROM addon_dependencies WHERE addon_id=?1 ORDER BY depends_on_forge_id").unwrap().query_map([addon],|row|row.get(0)).unwrap().collect::<Result<_,_>>().unwrap()
}

async fn apply_addon_batch(app: &mut common::TestApp) {
    let csrf = app.csrf_token_from("/quma/mods").await;
    let batch = review(&app.db.lock(), ReviewScope::Protected).unwrap();
    assert!(
        batch.items.iter().all(|item| item.blocked_reason.is_none()),
        "{batch:?}"
    );
    assert_eq!(
        app.post_form(
            "/quma/queue/apply",
            &format!("csrf_token={csrf}&scope=protected&digest={}", batch.digest)
        )
        .await
        .status(),
        StatusCode::SEE_OTHER
    );
}

#[actix_web::test]
async fn workbench_install_addon_requires_authoritative_evidence() {
    let mut parent = dependency(9, vec![]);
    parent["latest_compatible_version"]["id"] = 1.into();
    let mut conflict = dependency(20, vec![]);
    conflict["conflict"] = true.into();
    let mut missing = dependency(20, vec![]);
    missing["latest_compatible_version"] = serde_json::Value::Null;
    for (name, status, data, allowed) in [
        ("empty", 200, serde_json::json!({"7:2.0":[]}), true),
        ("legacy empty", 200, serde_json::json!([]), true),
        ("parent", 200, serde_json::json!({"7:2.0":[parent]}), true),
        (
            "legacy positive",
            200,
            serde_json::json!([dependency(30, vec![])]),
            true,
        ),
        ("missing", 200, serde_json::json!({}), false),
        ("unrelated", 200, serde_json::json!({"8:2.0":[]}), false),
        ("error", 503, serde_json::json!({"7:2.0":[]}), false),
        (
            "conflict",
            200,
            serde_json::json!({"7:2.0":[conflict]}),
            false,
        ),
        (
            "unselected",
            200,
            serde_json::json!({"7:2.0":[missing]}),
            false,
        ),
        (
            "parent conflict",
            200,
            serde_json::json!({"7:2.0":[dependency(9,vec![])]}),
            false,
        ),
    ] {
        let mut app = addon_fixture().await;
        Mock::given(method("GET"))
            .and(path("/addons/dependencies"))
            .respond_with(
                ResponseTemplate::new(status).set_body_json(serde_json::json!({"data":data})),
            )
            .with_priority(1)
            .mount(&app._mock_server)
            .await;
        app.login_as("admin", "password").await;
        stage_addon(&mut app, 7).await;
        let html = actix_web::test::read_body(app.get("/quma/mods").await).await;
        assert!(
            String::from_utf8_lossy(&html).contains(if allowed {
                "Addon: staged install"
            } else {
                "Addon: failed to stage install"
            }),
            "{name}"
        );
        let ops = app.db.lock().list_pending_ops().unwrap();
        assert_eq!(
            ops.iter().filter(|op| op.item_type == "addon").count(),
            usize::from(allowed),
            "{name}"
        );
        if !allowed {
            assert!(ops.is_empty(), "{name}: failed preparation must be atomic");
        }
        assert!(app.db.lock().get_addon_by_forge_id(7).unwrap().is_none());
        assert_eq!(app.db.lock().list_mods().unwrap().len(), 1);
        assert!(!app
            .dirs()
            .mod_overlay()
            .join("SPT/user/mods/item-7/payload")
            .exists());
    }
}

async fn stage_addon(app: &mut common::TestApp, id: i64) {
    let parent = app.db.lock().get_mod_by_forge_id(9).unwrap().unwrap().id;
    let csrf = app.csrf_token_from("/quma/mods").await;
    assert_eq!(
        app.post_form(
            &format!("/quma/mods/{parent}/install-addon"),
            &format!("addon_id={id}&csrf_token={csrf}")
        )
        .await
        .status(),
        StatusCode::SEE_OTHER
    );
}

#[actix_web::test]
async fn workbench_mixed_addon_shared_ownership_and_cli_collision() {
    use spt_quartermaster::db::{
        queue_review::ReviewPolicy,
        users::{InsertPendingOp, QueueAction},
    };
    let mut app = addon_fixture().await;
    app.login_as("admin", "password").await;
    let csrf = app.csrf_token_from("/quma/mods").await;
    assert_eq!(
        app.post_form(
            "/quma/mods/install",
            &format!("mod_ref=30&version_id=300&csrf_token={csrf}")
        )
        .await
        .status(),
        StatusCode::SEE_OTHER
    );
    let independent = app
        .db
        .lock()
        .get_pending_op_by_forge_id(30, QueueAction::Install)
        .unwrap()
        .unwrap();
    let path = independent.archive_path.as_ref().unwrap();
    let bytes = std::fs::read(path).unwrap();
    stage_addon(&mut app, 7).await;
    stage_addon(&mut app, 8).await;
    assert_eq!(app.db.lock().list_pending_ops().unwrap().len(), 4);
    for addon in [7, 8] {
        let id = app
            .db
            .lock()
            .list_pending_ops()
            .unwrap()
            .iter()
            .find(|op| op.forge_addon_id == Some(addon))
            .unwrap()
            .id;
        let csrf = app.csrf_token_from("/quma/mods").await;
        assert_eq!(
            app.post_form(
                &format!("/quma/queue/{id}/cancel"),
                &format!("csrf_token={csrf}")
            )
            .await
            .status(),
            StatusCode::SEE_OTHER
        );
        assert_eq!(std::fs::read(path).unwrap(), bytes);
        assert_eq!(
            app.db
                .lock()
                .get_pending_op_by_forge_id(30, QueueAction::Install)
                .unwrap()
                .unwrap()
                .id,
            independent.id
        );
        assert_eq!(
            app.db
                .lock()
                .get_pending_op_by_forge_id(20, QueueAction::Install)
                .unwrap()
                .is_some(),
            addon == 7
        );
    }
    assert_eq!(app.db.lock().list_pending_ops().unwrap().len(), 1);
    let mut app = addon_fixture().await;
    let archive = app.dirs().queue_dir().join("automatic.zip");
    std::fs::create_dir_all(app.dirs().queue_dir()).unwrap();
    std::fs::write(&archive, b"CLI retained bytes").unwrap();
    let url = format!("{}/archive/30", app._mock_server.uri());
    app.db
        .lock()
        .insert_pending_op(&InsertPendingOp {
            action: QueueAction::Install,
            forge_mod_id: Some(30),
            forge_version_id: Some(300),
            mod_name: "Mod 30",
            metadata: Some(r#"{"version":"1.0","dependencies":[]}"#),
            queued_by: None,
            item_type: "mod",
            forge_addon_id: None,
            archive_path: archive.to_str(),
            source: "forge",
            source_url: Some(&url),
            origin: "cli",
            review_policy: ReviewPolicy::CliAutomatic,
        })
        .unwrap();
    let before = app.db.lock().list_pending_ops().unwrap().remove(0);
    app.login_as("admin", "password").await;
    stage_addon(&mut app, 7).await;
    let after = app.db.lock().list_pending_ops().unwrap();
    assert_eq!(after.len(), 1);
    assert_eq!(after[0].id, before.id);
    assert_eq!(after[0].metadata, before.metadata);
    assert_eq!(std::fs::read(&archive).unwrap(), b"CLI retained bytes");
    assert!(app.db.lock().get_addon_by_forge_id(7).unwrap().is_none());
}

#[test]
fn workbench_update_addon_prerequisite_drift() {
    queue_inspection::inspected("workbench_update_addon_prerequisite_drift", || {
        actix_web::rt::System::new().block_on(async {
            let mut app = addon_fixture().await;
            Mock::given(method("GET"))
                .and(path("/addons/dependencies"))
                .respond_with(
                    ResponseTemplate::new(200).set_body_json(
                        serde_json::json!({"data":{"7:2.0":[dependency(30,vec![])]}}),
                    ),
                )
                .with_priority(1)
                .mount(&app._mock_server)
                .await;
            let id = app
                .db
                .lock()
                .insert_mod(
                    Some(30),
                    Some(300),
                    "Mod 30",
                    None,
                    "1.0",
                    "forge",
                    None,
                    None,
                )
                .unwrap();
            let live = app
                .dirs()
                .mod_overlay()
                .join("SPT/user/mods/item-30/payload");
            std::fs::create_dir_all(live.parent().unwrap()).unwrap();
            std::fs::write(&live, b"existing prerequisite").unwrap();
            app.login_as("admin", "password").await;
            stage_addon(&mut app, 7).await;
            let old = review(&app.db.lock(), ReviewScope::Protected).unwrap();
            assert_eq!(old.items.len(), 1);
            let path = old.items[0].artifact.as_ref().unwrap().path.clone();
            let bytes = std::fs::read(&path).unwrap();
            let config = app.app_state.config.read().clone();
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
            let result = spt_quartermaster::ops::install_mod_from_archive_prepared(
                &prepared,
                &spt_quartermaster::ops::InstallRequest {
                    db: &app.db.lock(),
                    dirs: app.dirs(),
                    config: &config,
                    forge_mod_id: Some(30),
                    version_id: Some(300),
                    name: "Mod 30",
                    slug: None,
                    version: "1.0",
                    archive_path: std::path::Path::new(&path),
                    source: spt_quartermaster::ops::ModSource::Forge,
                    source_url: None,
                    guid: None,
                },
            );
            assert!(
                result.unwrap_err().to_string().contains("protected"),
                "direct CLI primitive must honor an add-on's installed prerequisite"
            );
            drop(prepared);
            app.db.lock().update_mod(id, 301, "1.1").unwrap();
            let changed = review(&app.db.lock(), ReviewScope::Protected).unwrap();
            assert!(changed.items[0].blocked_reason.is_some());
            let csrf = app.csrf_token_from("/quma/mods").await;
            assert_eq!(
                app.post_form(
                    "/quma/queue/apply",
                    &format!("csrf_token={csrf}&scope=protected&digest={}", old.digest)
                )
                .await
                .status(),
                StatusCode::CONFLICT
            );
            assert_eq!(std::fs::read(path).unwrap(), bytes);
            assert_eq!(std::fs::read(live).unwrap(), b"existing prerequisite");
            assert!(app.db.lock().get_addon_by_forge_id(7).unwrap().is_none());
            assert_eq!(app.db.lock().list_pending_ops().unwrap().len(), 1);
        });
    });
}

#[test]
#[ignore = "manual isolated browser journey; requires an operator to stage and Apply before stop marker"]
fn workbench_addon_browser_fixture() {
    queue_inspection::inspected("workbench_addon_browser_fixture", || {
        actix_web::rt::System::new().block_on(async {
            let app = addon_fixture().await;
            Mock::given(method("GET")).and(path("/addons"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"data":[{"id":7,"name":"Addon","mod_id":9}]}))).mount(&app._mock_server).await;
            let stop=std::path::Path::new(".superpowers/sdd/2026-12-03-dashboard-workbench/task-4-addon-browser.stop");
            if stop.exists() { std::fs::remove_file(stop).unwrap(); }
            let (server,port)=app.serve_loopback().await;
            std::fs::write(".superpowers/sdd/2026-12-03-dashboard-workbench/task-4-addon-browser-ready.json",serde_json::json!({"url":format!("http://127.0.0.1:{port}"),"parent":1,"database":app.dirs().db_path()}).to_string()).unwrap();
            let deadline=tokio::time::Instant::now()+std::time::Duration::from_secs(600);
            while !stop.exists() && tokio::time::Instant::now()<deadline {
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            }
            server.stop(true).await;
            let db=app.db.lock();
            let addon=db.get_addon_by_forge_id(7).unwrap().expect("browser must apply the staged addon");
            assert_eq!(addon.forge_version_id,70);
            assert_eq!(addon_edges(&db,addon.id),vec![20,30]);
            assert!(db.list_pending_ops().unwrap().is_empty());
            for id in [7,20,30] {
                assert_eq!(std::fs::read(app.dirs().mod_overlay().join(format!("SPT/user/mods/item-{id}/payload"))).unwrap(),format!("reviewed {id}").as_bytes());
            }
        });
    });
}

async fn source_updates() {
    for addon in [false, true] {
        for running in [false, true] {
            for queue_changes in [false, true] {
                let server = MockServer::start().await;
                let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
                zip.start_file(
                    "SPT/user/mods/source/payload",
                    zip::write::SimpleFileOptions::default(),
                )
                .unwrap();
                zip.write_all(b"reviewed update").unwrap();
                let archive = zip.finish().unwrap().into_inner();
                let url = format!("{}/archive.zip", server.uri());
                Mock::given(method("GET"))
                    .and(path("/archive.zip"))
                    .respond_with(ResponseTemplate::new(200).set_body_bytes(archive))
                    .mount(&server)
                    .await;
                Mock::given(method("GET")).and(path("/repos/fixture/project/releases/latest"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"tag_name":"v2.0","assets":[{"name":"mod.zip","browser_download_url":url}]}))).mount(&server).await;
                Mock::given(method("GET"))
                    .and(path("/addon/7"))
                    .respond_with(ResponseTemplate::new(200).set_body_json(
                        serde_json::json!({"data":{"id":7,"name":"Addon","mod_id":9}}),
                    ))
                    .mount(&server)
                    .await;
                Mock::given(method("GET")).and(path("/addon/7/versions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"data":[{"id":70,"version":"2.0","link":url,"mod_version_constraint":"^1.0"}]}))).mount(&server).await;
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
                let id = {
                    let db = app.db.lock();
                    if addon {
                        let parent = db.get_mod_by_forge_id(9).unwrap().unwrap();
                        db.insert_addon(7, parent.id, 1, "Addon", None, "1.0", Some("^1.0"))
                            .unwrap()
                    } else {
                        db.insert_mod(
                            None,
                            None,
                            "GitHub mod",
                            None,
                            "1.0",
                            "url",
                            Some(
                                "https://github.com/fixture/project/releases/download/v1.0/mod.zip",
                            ),
                            None,
                        )
                        .unwrap()
                    }
                };
                let relative = "SPT/user/mods/source/payload";
                let live = app.dirs().mod_overlay().join(relative);
                std::fs::create_dir_all(live.parent().unwrap()).unwrap();
                let old_bytes = b"old bytes";
                std::fs::write(&live, old_bytes).unwrap();
                let hash = spt_quartermaster::spt::mods::compute_hash_public(old_bytes);
                {
                    let db = app.db.lock();
                    let size = Some(old_bytes.len() as i64);
                    if addon {
                        db.insert_addon_file(id, relative, Some(&hash), size)
                            .unwrap();
                    } else {
                        db.insert_file(id, relative, Some(&hash), size).unwrap();
                    }
                }
                app.login_as("admin", "password").await;
                let csrf = app.csrf_token_from("/quma/mods").await;
                let route = if addon {
                    format!("/quma/addons/{id}/update")
                } else {
                    format!("/quma/mods/{id}/update")
                };
                let body = format!("csrf_token={csrf}&parent_mod_id=1");
                let response = if running {
                    app.post_form_hx(&route, &body).await
                } else {
                    app.post_form(&route, &body).await
                };
                assert_eq!(response.status(), StatusCode::SEE_OTHER);
                assert_eq!(std::fs::read(&live).unwrap(), b"old bytes");
                let batch = review(&app.db.lock(), ReviewScope::Protected).unwrap();
                assert_eq!(batch.items.len(), 1, "addon={addon}");
                assert!(
                    batch.items[0].blocked_reason.is_none(),
                    "{:?}",
                    batch.items[0].blocked_reason
                );
                assert_eq!(batch.items[0].installed.as_ref().unwrap().version, "1.0");
                if !addon {
                    assert_eq!(batch.items[0].subject_key, format!("mod:local:{id}"));
                }
                app.app_state.config.write().server_container = Some("stopped".into());
                let response = app
                    .post_form(
                        "/quma/queue/apply",
                        &format!("csrf_token={csrf}&scope=protected&digest={}", batch.digest),
                    )
                    .await;
                assert_eq!(response.status(), StatusCode::SEE_OTHER);
                let db = app.db.lock();
                let outcomes = db.recent_queue_outcomes().unwrap();
                assert!(
                    outcomes.iter().any(|outcome| {
                        outcome.row_id == batch.items[0].row_id && outcome.status == "applied"
                    }),
                    "reviewed Apply did not complete (addon={addon}, running={running}, queue={queue_changes}): {outcomes:#?}"
                );
                assert_eq!(std::fs::read(&live).unwrap(), b"reviewed update");
                assert!(db.list_pending_ops().unwrap().is_empty());
                if addon {
                    assert_eq!(db.get_addon(id).unwrap().unwrap().version, "2.0");
                } else {
                    assert_eq!(
                        db.get_mod(id).unwrap().unwrap().source_url.as_deref(),
                        Some(url.as_str())
                    );
                }
            }
        }
    }
}
