#[allow(dead_code)]
mod common;
#[path = "common/fix1_feedback.rs"]
mod feedback;
#[path = "common/queue_inspection.rs"]
mod queue_inspection;

use common::{TestApp, TestAppBuilder};
use spt_quartermaster::{cli::common::CliContext, db::Database};
use std::io::Write;
use wiremock::{
    matchers::{method, path},
    Mock, MockServer, ResponseTemplate,
};

fn archive(id: i64) -> Vec<u8> {
    let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    zip.start_file(
        format!("SPT/user/mods/mod-{id}/payload"),
        zip::write::SimpleFileOptions::default().last_modified_time(zip::DateTime::default()),
    )
    .unwrap();
    write!(zip, "payload {id}").unwrap();
    zip.finish().unwrap().into_inner()
}
fn dep(id: i64, children: Vec<serde_json::Value>) -> serde_json::Value {
    serde_json::json!({"id":id,"name":format!("Mod {id}"),"latest_compatible_version":{"id":id*10,"version":"2.0"},"dependencies":children,"conflict":false})
}
async fn provider(groups: serde_json::Value) -> MockServer {
    let server = MockServer::start().await;
    for id in [19, 20, 30, 42, 43] {
        Mock::given(method("GET")).and(path(format!("/mod/{id}"))).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"data":{"id":id,"name":format!("Mod {id}"),"slug":format!("mod-{id}")}}))).mount(&server).await;
        Mock::given(method("GET")).and(path(format!("/mod/{id}/versions"))).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"data":[{"id":id*10,"version":"2.0","link":format!("{}/archive/{id}",server.uri())}]}))).mount(&server).await;
        Mock::given(method("GET"))
            .and(path(format!("/archive/{id}")))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(archive(id)))
            .mount(&server)
            .await;
    }
    Mock::given(method("GET"))
        .and(path("/mods/dependencies"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"data":groups})))
        .mount(&server)
        .await;
    server
}
fn version_file(app: &TestApp) {
    std::fs::write(
        app.dirs().spt_server.join("SPT/SPT.Server.deps.json"),
        r#"{"libraries":{"SPT.Server/3.10.0":{}}}"#,
    )
    .unwrap();
}
fn context(app: &TestApp) -> CliContext {
    CliContext {
        dirs: app.dirs().clone(),
        spt_info: spt_quartermaster::spt::detect::read_spt_version(&app.dirs().spt_server).unwrap(),
        config: app.app_state.config_cloned(),
        db: Database::open(&app.dirs().db_path()).unwrap(),
        forge: spt_quartermaster::forge::client::ForgeClient::with_base_url(app._mock_server.uri())
            .unwrap(),
        container_mgr: Some(spt_quartermaster::container::ContainerManager::new(10).unwrap()),
    }
}

#[actix_web::test]
async fn workbench_update_fix1_f1_ambiguous_legacy_batch() {
    let server = provider(serde_json::json!([dep(20, vec![]), dep(30, vec![])])).await;
    let client =
        spt_quartermaster::forge::client::ForgeClient::with_base_url(server.uri()).unwrap();
    assert!(
        client
            .get_dependencies(&[("42", "2.0"), ("43", "2.0")], "3.10.0")
            .await
            .is_err(),
        "F1: legacy flat batch cannot identify which root owns each tree"
    );
}

#[test]
fn workbench_update_fix1_f1_cli_group_ownership() {
    queue_inspection::inspected_with_input(
        "workbench_update_fix1_f1_cli_group_ownership",
        "y\n",
        || {
            actix_web::rt::System::new().block_on(async{
        let server=provider(serde_json::json!({"42:2.0":[dep(20,vec![])],"43:2.0":[dep(30,vec![])]})).await;
        let updates:Vec<_>=[42,43].into_iter().map(|id|serde_json::json!({"current_version":{"id":1,"mod_id":id,"name":format!("Mod {id}"),"version":"1.0"},"recommended_version":{"id":id*10,"version":"2.0"},"update_reason":"newer"})).collect();
        Mock::given(method("GET")).and(path("/mods/updates")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"data":{"spt_version":"3.10.0","updates":updates,"blocked_updates":[],"up_to_date":[],"incompatible_with_spt":[]}}))).mount(&server).await;
        let app=TestAppBuilder::new().with_mod(42,"Mod 42","1.0").with_mod(43,"Mod 43","1.0").with_mod(19,"Old dependency","1.0").with_managed_container("running").with_mock_server(server).build().await;
        version_file(&app);app.app_state.config.write().queue_changes=true;
        let mut ctx=context(&app);
        let root=ctx.db.get_mod_by_forge_id(42).unwrap().unwrap();let old=ctx.db.get_mod_by_forge_id(19).unwrap().unwrap();
        ctx.db.insert_dependency(root.id,Some(old.id),Some(19),Some("Old dependency"),Some("1.0")).unwrap();
        spt_quartermaster::cli::update::run(None,false,false,&ctx).await.unwrap();
        let ops=ctx.db.list_pending_ops().unwrap();
        assert_eq!(ops.len(),4,"F1: each requested root must retain its own provider group and stage its child");
        for (root,child) in [(42,20),(43,30)]{
            let op=ops.iter().find(|op|op.forge_mod_id==Some(root)).unwrap();let meta:serde_json::Value=serde_json::from_str(op.metadata.as_ref().unwrap()).unwrap();
            assert_eq!(meta["dependencies"],serde_json::json!([{"forge_mod_id":child,"version_id":child*10}]));
        }
        assert_eq!(ctx.db.get_dependencies(root.id).unwrap()[0].depends_on_forge_id,Some(19));
        ctx.config.server_container=Some("stopped".into());
        let requests=app._mock_server.received_requests().await.unwrap().len();
        spt_quartermaster::cli::apply::drain_automatic(&ctx).await.unwrap();
        assert!(ctx.db.list_pending_ops().unwrap().is_empty());
        for (root,child) in [(42,20),(43,30)]{
            let installed=ctx.db.get_mod_by_forge_id(root).unwrap().unwrap();let edges=ctx.db.get_dependencies(installed.id).unwrap();
            assert_eq!(edges.len(),1);assert_eq!(edges[0].depends_on_forge_id,Some(child));
        }
        assert_eq!(app._mock_server.received_requests().await.unwrap().len(),requests);
    })
        },
    );
}

#[test]
fn workbench_update_fix1_f1_overlap_after_resolution() {
    queue_inspection::inspected_with_input(
        "workbench_update_fix1_f1_overlap_after_resolution",
        "y\n",
        || {
            actix_web::rt::System::new().block_on(async {
        let server=provider(serde_json::json!({"42:2.0":[dep(20,vec![])]})).await;
        Mock::given(method("GET")).and(path("/mods/updates")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"data":{"spt_version":"3.10.0","updates":[{"current_version":{"id":1,"mod_id":42,"name":"Mod 42","version":"1.0"},"recommended_version":{"id":420,"version":"2.0"},"update_reason":"newer"}],"blocked_updates":[],"up_to_date":[],"incompatible_with_spt":[]}}))).mount(&server).await;
        let app=TestAppBuilder::new().with_mod(42,"Mod 42","1.0").with_mod(19,"Old dependency","1.0").with_managed_container("running").with_mock_server(server).build().await;
        version_file(&app);app.app_state.config.write().queue_changes=true;
        let ctx=context(&app);let root=ctx.db.get_mod_by_forge_id(42).unwrap().unwrap();let old=ctx.db.get_mod_by_forge_id(19).unwrap().unwrap();
        ctx.db.insert_dependency(root.id,Some(old.id),Some(19),Some("Old dependency"),Some("1.0")).unwrap();
        std::fs::create_dir_all(app.dirs().queue_dir()).unwrap();let retained=app.dirs().queue_dir().join("protected.zip");let original=archive(20);std::fs::write(&retained,&original).unwrap();
        let dirs=app.dirs().clone();let target=retained.clone();
        Mock::given(method("GET")).and(path("/mods/dependencies")).respond_with(move |_: &wiremock::Request| {
            let _guard=spt_quartermaster::server_transition::TransitionGuard::try_acquire(&dirs).unwrap();
            let db=Database::open(&dirs.db_path()).unwrap();
            db.insert_pending_op(&spt_quartermaster::db::users::InsertPendingOp{origin:"web",review_policy:spt_quartermaster::db::queue_review::ReviewPolicy::ReviewRequired,action:spt_quartermaster::db::users::QueueAction::Install,forge_mod_id:Some(20),forge_version_id:Some(200),mod_name:"Mod 20",metadata:Some(r#"{"version":"2.0","dependencies":[]}"#),queued_by:None,item_type:"mod",forge_addon_id:None,archive_path:target.to_str(),source:"forge",source_url:None}).unwrap();
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"data":{"42:2.0":[dep(20,vec![])]}}))
        }).with_priority(1).mount(&app._mock_server).await;
        spt_quartermaster::cli::update::run(Some("Mod 42"),false,false,&ctx).await.unwrap();
        let rows=ctx.db.list_pending_ops().unwrap();assert_eq!(rows.len(),1);assert_eq!(rows[0].forge_mod_id,Some(20));assert_eq!(rows[0].review_policy,spt_quartermaster::db::queue_review::ReviewPolicy::ReviewRequired);
        assert_eq!(std::fs::read(retained).unwrap(),original);assert_eq!(ctx.db.get_mod(root.id).unwrap().unwrap().version,"1.0");
        assert_eq!(ctx.db.get_dependencies(root.id).unwrap()[0].depends_on_forge_id,Some(19));
    })
        },
    );
}

fn protect_direct_subject(
    dirs: &spt_quartermaster::dirs::QumaDirs,
    id: i64,
    action: spt_quartermaster::db::users::QueueAction,
    version: i64,
) {
    std::fs::create_dir_all(dirs.queue_dir()).unwrap();
    let path = dirs.queue_dir().join(format!("protected-{id}.zip"));
    std::fs::write(&path, archive(id)).unwrap();
    let _guard = spt_quartermaster::server_transition::TransitionGuard::try_acquire(dirs).unwrap();
    Database::open(&dirs.db_path())
        .unwrap()
        .insert_pending_op(&spt_quartermaster::db::users::InsertPendingOp {
            action,
            forge_mod_id: Some(id),
            forge_version_id: Some(version),
            mod_name: "Protected",
            metadata: Some(&serde_json::json!({"version":"2.0","dependencies":[]}).to_string()),
            queued_by: None,
            item_type: "mod",
            forge_addon_id: None,
            archive_path: path.to_str(),
            source: "forge",
            source_url: None,
            origin: "web",
            review_policy: spt_quartermaster::db::queue_review::ReviewPolicy::ReviewRequired,
        })
        .unwrap();
}
async fn direct_install_contract(case: &str) {
    let server = provider(serde_json::json!({"42:2.0":[dep(20,vec![])]})).await;
    let app = TestAppBuilder::new()
        .with_managed_container("stopped")
        .with_mock_server(server)
        .build()
        .await;
    version_file(&app);
    app.app_state.config.write().queue_changes = false;
    let ctx = context(&app);
    let reached = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    if case == "installed" {
        ctx.db
            .insert_mod(
                Some(20),
                Some(200),
                "Mod 20",
                None,
                "2.0",
                "forge",
                None,
                None,
            )
            .unwrap();
        protect_direct_subject(
            app.dirs(),
            20,
            spt_quartermaster::db::users::QueueAction::Update,
            201,
        );
    } else if case == "race" {
        let dirs = app.dirs().clone();
        let reached = reached.clone();
        Mock::given(method("GET"))
            .and(path("/archive/42"))
            .respond_with(move |_: &wiremock::Request| {
                protect_direct_subject(
                    &dirs,
                    42,
                    spt_quartermaster::db::users::QueueAction::Install,
                    420,
                );
                reached.store(true, std::sync::atomic::Ordering::SeqCst);
                ResponseTemplate::new(200).set_body_bytes(archive(42))
            })
            .with_priority(1)
            .mount(&app._mock_server)
            .await;
    } else if case == "healthy" {
        protect_direct_subject(
            app.dirs(),
            43,
            spt_quartermaster::db::users::QueueAction::Install,
            430,
        );
    } else if case == "edges" {
        ctx.db.conn().execute_batch("CREATE TRIGGER fix1_edge_failure BEFORE INSERT ON mod_dependencies BEGIN SELECT RAISE(ABORT,'fixture edge failure'); END;").unwrap();
    }
    let before = ctx.db.list_pending_ops().unwrap();
    let result =
        spt_quartermaster::cli::install::run("42", Some("2.0"), None, false, false, &ctx).await;
    if case == "healthy" {
        result.unwrap();
        let root = ctx.db.get_mod_by_forge_id(42).unwrap().unwrap();
        assert_eq!(
            ctx.db.get_dependencies(root.id).unwrap()[0].depends_on_forge_id,
            Some(20)
        );
        assert_eq!(
            format!("{:?}", ctx.db.list_pending_ops().unwrap()),
            format!("{before:?}")
        );
        return;
    }
    assert!(
        result.is_err(),
        "F7 must refuse graph overlap or propagate edge publication failure"
    );
    if case == "edges" {
        assert!(ctx.db.get_mod_by_forge_id(42).unwrap().is_some());
        return;
    }
    if case == "race" {
        assert!(reached.load(std::sync::atomic::Ordering::SeqCst));
        assert!(ctx.db.get_mod_by_forge_id(20).unwrap().is_none(),"F7 newer protected root must refuse the whole direct decision before installing its first dependency");
    } else {
        assert_eq!(
            format!("{:?}", ctx.db.list_pending_ops().unwrap()),
            format!("{before:?}")
        );
    }
    assert!(ctx.db.get_mod_by_forge_id(42).unwrap().is_none());
    let rows = ctx.db.list_pending_ops().unwrap();
    assert_eq!(rows.len(), 1);
    let id = if case == "race" { 42 } else { 20 };
    assert_eq!(rows[0].forge_mod_id, Some(id));
    assert_eq!(
        std::fs::read(rows[0].archive_path.as_ref().unwrap()).unwrap(),
        archive(id)
    );
    assert!(!app
        .dirs()
        .mod_overlay()
        .join("SPT/user/mods/mod-42/payload")
        .exists());
}
#[test]
fn workbench_install_fix1_f7_installed() {
    queue_inspection::inspected_with_input("workbench_install_fix1_f7_installed", "y\n", || {
        actix_web::rt::System::new().block_on(direct_install_contract("installed"))
    });
}
#[test]
fn workbench_install_fix1_f7_race() {
    queue_inspection::inspected_with_input("workbench_install_fix1_f7_race", "y\n", || {
        actix_web::rt::System::new().block_on(direct_install_contract("race"))
    });
}
#[test]
fn workbench_install_fix1_f7_edges() {
    queue_inspection::inspected_with_input("workbench_install_fix1_f7_edges", "y\n", || {
        actix_web::rt::System::new().block_on(direct_install_contract("edges"))
    });
}
#[test]
fn workbench_install_fix1_f7_healthy() {
    queue_inspection::inspected_with_input("workbench_install_fix1_f7_healthy", "y\n", || {
        actix_web::rt::System::new().block_on(direct_install_contract("healthy"))
    });
}

type F7BusySignal = (std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>);
static F7_BUSY: std::sync::Mutex<Option<F7BusySignal>> = std::sync::Mutex::new(None);
struct F7MutationBoundary;
impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for F7MutationBoundary {
    fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        if !event.metadata().target().ends_with("::ops") {
            return;
        }
        struct Message(bool);
        impl tracing::field::Visit for Message {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                if field.name() == "message" {
                    self.0 = format!("{value:?}") == "installing mod from archive";
                }
            }
        }
        let mut message = Message(false);
        event.record(&mut message);
        if message.0 {
            let signal = F7_BUSY.lock().unwrap().take();
            if let Some((ready, resume)) = signal {
                ready.send(()).unwrap();
                resume
                    .recv_timeout(std::time::Duration::from_secs(60))
                    .unwrap();
            }
        }
    }
}
#[test]
fn workbench_install_fix1_f7_owner() {
    if std::path::Path::new(".fix1-direct-owner-child").exists() {
        let dirs = spt_quartermaster::dirs::QumaDirs::from_legacy(std::env::current_dir().unwrap());
        let error =
            spt_quartermaster::server_transition::TransitionGuard::try_acquire(&dirs).unwrap_err();
        assert!(error.to_string().contains("server operation busy"));
        return;
    }
    queue_inspection::inspected_with_input("workbench_install_fix1_f7_owner", "y\n", || {
        actix_web::rt::System::new().block_on(async {
        let server=provider(serde_json::json!({"42:2.0":[dep(20,vec![])]})).await;
        // Force selects the direct producer, but PreparedUpdate still requires a stopped runtime.
        // The existing ops trace fires inside install_mod_staged, after that fence and before writes.
        let app=TestAppBuilder::new().with_managed_container("stopped").with_mock_server(server).build().await;version_file(&app);
        let mut ctx=context(&app);ctx.config.queue_changes=true;
        for id in [20,42] {
            let dirs=app.dirs().clone();
            Mock::given(method("GET")).and(path(format!("/archive/{id}"))).respond_with(move |_:&wiremock::Request| {
                let _guard=spt_quartermaster::server_transition::TransitionGuard::try_acquire(&dirs).expect("downloads must precede exclusion");
                ResponseTemplate::new(200).set_body_bytes(archive(id))
            }).with_priority(1).expect(1).mount(&app._mock_server).await;
        }
        let (signal,blocked)=std::sync::mpsc::channel();let (resume,released)=std::sync::mpsc::channel();let (ready,locked)=std::sync::mpsc::channel();
        *F7_BUSY.lock().unwrap()=Some((signal,released));
        use tracing_subscriber::prelude::*;
        let _subscriber=tracing::subscriber::set_default(tracing_subscriber::registry().with(F7MutationBoundary));
        let dirs=app.dirs().clone();std::fs::write(dirs.root.join(".fix1-direct-owner-child"),b"").unwrap();
        let writer=std::thread::spawn(move || {
            let db=Database::open(&dirs.db_path()).unwrap();
            let tx=rusqlite::Transaction::new_unchecked(db.conn(),rusqlite::TransactionBehavior::Immediate).unwrap();ready.send(()).unwrap();
            blocked.recv_timeout(std::time::Duration::from_secs(60)).unwrap();
            let status=std::process::Command::new(std::env::current_exe().unwrap()).args(["--exact","workbench_install_fix1_f7_owner","--nocapture"]).current_dir(&dirs.root).stdin(std::process::Stdio::null()).status().unwrap();
            assert!(status.success(),"a separate producer process must not acquire the direct decision's owner at the first write");
            tx.commit().unwrap();resume.send(()).unwrap();
        });
        locked.recv_timeout(std::time::Duration::from_secs(60)).unwrap();
        let result=spt_quartermaster::cli::install::run("42",Some("2.0"),None,true,false,&ctx).await;
        writer.join().unwrap();result.unwrap();
        let root=ctx.db.get_mod_by_forge_id(42).unwrap().unwrap();assert_eq!(ctx.db.get_dependencies(root.id).unwrap().len(),1);
        assert!(ctx.db.list_pending_ops().unwrap().is_empty(),"explicit force must remain direct, not become reviewed work");
        assert!(spt_quartermaster::server_transition::TransitionGuard::try_acquire(app.dirs()).is_ok());
    })
    });
}

#[test]
fn workbench_install_fix1_f10_same_name_batch() {
    queue_inspection::inspected("workbench_install_fix1_f10_same_name_batch", || {
        actix_web::rt::System::new().block_on(async {
            let server = provider(serde_json::json!({})).await;
            for (project, id) in [("one", 42), ("two", 43)] {
                Mock::given(method("GET"))
                    .and(path(format!("/{project}/shared.zip")))
                    .respond_with(ResponseTemplate::new(200).set_body_bytes(archive(id)))
                    .mount(&server)
                    .await;
            }
            let mut app = TestAppBuilder::new()
                .with_user("admin", "password", "admin")
                .with_managed_container("stopped")
                .with_mock_server(server)
                .build()
                .await;
            version_file(&app);
            app.login_as("admin", "password").await;
            let mut urls = Vec::new();
            for project in ["one", "two"] {
                let url = format!("{}/{project}/shared.zip", app._mock_server.uri());
                let csrf = app.csrf_token_from("/quma/mods").await;
                app.post_form(
                    "/quma/mods/install",
                    &format!("mod_ref={}&csrf_token={csrf}", urlencoding::encode(&url)),
                )
                .await;
                urls.push(url);
            }
            let rows = app.db.lock().list_pending_ops().unwrap();
            assert_eq!(rows.len(), 2);
            assert_ne!(rows[0].subject_key, rows[1].subject_key);
            assert!(app.db.lock().list_mods().unwrap().is_empty());
            let batch = spt_quartermaster::queue::review::review(
                &app.db.lock(),
                spt_quartermaster::queue::review::ReviewScope::Protected,
            )
            .unwrap();
            assert!(batch.items.iter().all(|i| i.blocked_reason.is_none()));
            let requests = app._mock_server.received_requests().await.unwrap().len();
            let csrf = app.csrf_token_from("/quma/mods").await;
            app.post_form(
                "/quma/queue/apply",
                &format!("csrf_token={csrf}&scope=protected&digest={}", batch.digest),
            )
            .await;
            let installed = app.db.lock().list_mods().unwrap();
            assert_eq!(
                installed.len(),
                1,
                "F10 the second URL project must not claim an occupied name within the same Apply"
            );
            assert_eq!(installed[0].name, "shared");
            assert_eq!(installed[0].source_url.as_deref(), Some(urls[0].as_str()));
            assert_eq!(
                std::fs::read(
                    app.dirs()
                        .mod_overlay()
                        .join("SPT/user/mods/mod-42/payload")
                )
                .unwrap(),
                b"payload 42"
            );
            assert!(!app
                .dirs()
                .mod_overlay()
                .join("SPT/user/mods/mod-43/payload")
                .exists());
            let (status, reason): (String, String) = app
                .db
                .lock()
                .conn()
                .query_row(
                    "SELECT status,reason FROM queue_claims WHERE row_id=?1",
                    [rows[1].id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            assert_eq!(status, "failed");
            assert!(reason.contains("name"));
            assert_eq!(
                app._mock_server.received_requests().await.unwrap().len(),
                requests
            );
        })
    });
}

async fn github_assets(reverse: bool) {
    let server = provider(serde_json::json!({})).await;
    let assets:Vec<_>=[("Alpha",42),("Beta",43)].into_iter().map(|(name,id)|serde_json::json!({"name":format!("{name}-2.0.zip"),"browser_download_url":format!("{}/archive/{id}",server.uri())})).collect();
    Mock::given(method("GET"))
        .and(path("/repos/fixture/project/releases/latest"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"tag_name":"v2.0","assets":assets})),
        )
        .mount(&server)
        .await;
    let mut app = TestAppBuilder::new()
        .with_user("admin", "password", "admin")
        .with_managed_container("stopped")
        .with_mock_server(server)
        .build()
        .await;
    version_file(&app);
    let mut mods = Vec::new();
    for (name, old, asset) in [("Alpha", "1.0", 42), ("Beta", "1.5", 43)] {
        let source =
            format!("https://github.com/fixture/project/releases/download/v{old}/{name}-{old}.zip");
        let id = app
            .db
            .lock()
            .insert_mod(None, None, name, None, old, "url", Some(&source), None)
            .unwrap();
        mods.push((id, asset, old));
    }
    if reverse {
        mods.reverse();
    }
    app.login_as("admin", "password").await;
    for (id, _, _) in &mods {
        let csrf = app.csrf_token_from("/quma/mods").await;
        assert_eq!(
            app.post_form(
                &format!("/quma/mods/{id}/update"),
                &format!("csrf_token={csrf}")
            )
            .await
            .status(),
            actix_web::http::StatusCode::SEE_OTHER
        );
    }
    let batch = spt_quartermaster::queue::review::review(
        &app.db.lock(),
        spt_quartermaster::queue::review::ReviewScope::Protected,
    )
    .unwrap();
    assert_eq!(batch.items.len(), 2);
    for (id, asset, old) in &mods {
        let item = batch
            .items
            .iter()
            .find(|i| i.subject_key == format!("mod:local:{id}"))
            .unwrap();
        assert_eq!(
            item.source_url.as_deref(),
            Some(format!("{}/archive/{asset}", app._mock_server.uri()).as_str()),
            "F2: warm repo cache must not reuse another mod's selected asset"
        );
        assert_eq!(item.installed.as_ref().unwrap().version, *old);
        assert_eq!(item.target_version.as_deref(), Some("2.0"));
    }
    let release_requests = app
        ._mock_server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|r| r.url.path() == "/repos/fixture/project/releases/latest")
        .count();
    assert_eq!(release_requests, 1, "cache is exercised, not bypassed");
    let csrf = app.csrf_token_from("/quma/mods").await;
    app.post_form(
        "/quma/queue/apply",
        &format!("csrf_token={csrf}&scope=protected&digest={}", batch.digest),
    )
    .await;
    let db = app.db.lock();
    assert!(db.list_pending_ops().unwrap().is_empty());
    for (id, asset, _) in mods {
        assert_eq!(db.get_mod(id).unwrap().unwrap().version, "2.0");
        let files = db.get_files_for_mod(id).unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(
            files[0].file_path,
            format!("SPT/user/mods/mod-{asset}/payload")
        );
        assert_eq!(
            std::fs::read(app.dirs().mod_overlay().join(&files[0].file_path)).unwrap(),
            format!("payload {asset}").as_bytes()
        );
    }
}
#[test]
fn workbench_update_fix1_f2_assets_forward() {
    queue_inspection::inspected("workbench_update_fix1_f2_assets_forward", || {
        actix_web::rt::System::new().block_on(github_assets(false))
    });
}
#[test]
fn workbench_update_fix1_f2_assets_reverse() {
    queue_inspection::inspected("workbench_update_fix1_f2_assets_reverse", || {
        actix_web::rt::System::new().block_on(github_assets(true))
    });
}

async fn nested(update: bool) {
    let server = provider(serde_json::json!({"42:2.0":[dep(20,vec![dep(30,vec![])])]})).await;
    let mut builder = TestAppBuilder::new()
        .with_user("admin", "password", "admin")
        .with_mod(20, "Mod 20", "2.0")
        .with_managed_container("stopped")
        .with_mock_server(server);
    if update {
        builder = builder.with_mod(42, "Mod 42", "1.0");
    }
    let mut app = builder.build().await;
    version_file(&app);
    {
        let db = app.db.lock();
        let p = db.get_mod_by_forge_id(20).unwrap().unwrap();
        db.update_mod(p.id, 200, "2.0").unwrap();
    }
    app.login_as("admin", "password").await;
    let csrf = app.csrf_token_from("/quma/mods").await;
    let (url, form) = if update {
        let id = app.db.lock().get_mod_by_forge_id(42).unwrap().unwrap().id;
        (
            format!("/quma/mods/{id}/update"),
            format!("csrf_token={csrf}"),
        )
    } else {
        (
            "/quma/mods/install".into(),
            format!("mod_ref=42&version_id=420&csrf_token={csrf}"),
        )
    };
    assert_eq!(
        app.post_form(&url, &form).await.status(),
        actix_web::http::StatusCode::SEE_OTHER
    );
    let ops = app.db.lock().list_pending_ops().unwrap();
    assert_eq!(
        ops.len(),
        2,
        "F6: missing descendant below installed intermediate must be staged"
    );
    assert!(ops.iter().any(|op| op.forge_mod_id == Some(30)));
    assert!(!ops.iter().any(|op| op.forge_mod_id == Some(20)));
    let batch = spt_quartermaster::queue::review::review(
        &app.db.lock(),
        spt_quartermaster::queue::review::ReviewScope::Protected,
    )
    .unwrap();
    assert_eq!(batch.items[0].forge_mod_id, Some(30));
    let csrf = app.csrf_token_from("/quma/mods").await;
    let requests = app._mock_server.received_requests().await.unwrap().len();
    assert_eq!(
        app.post_form(
            "/quma/queue/apply",
            &format!("csrf_token={csrf}&scope=protected&digest={}", batch.digest)
        )
        .await
        .status(),
        actix_web::http::StatusCode::SEE_OTHER
    );
    assert_eq!(
        app._mock_server.received_requests().await.unwrap().len(),
        requests
    );
    let db = app.db.lock();
    assert!(db.list_pending_ops().unwrap().is_empty());
    assert!(db.get_mod_by_forge_id(30).unwrap().is_some());
    let root = db.get_mod_by_forge_id(42).unwrap().unwrap();
    let edges = db.get_dependencies(root.id).unwrap();
    assert_eq!(edges.len(), 1);
    assert_eq!(
        edges[0].depends_on_forge_id,
        Some(20),
        "transitive footprint is not a direct edge of root"
    );
}
#[test]
fn workbench_install_fix1_f6_nested() {
    queue_inspection::inspected("workbench_install_fix1_f6_nested", || {
        actix_web::rt::System::new().block_on(nested(false))
    });
}
#[test]
fn workbench_update_fix1_f6_nested() {
    queue_inspection::inspected("workbench_update_fix1_f6_nested", || {
        actix_web::rt::System::new().block_on(nested(true))
    });
}
#[actix_web::test]
async fn workbench_install_fix1_f6_label_mismatch() {
    let mut node = dep(20, vec![]);
    node["latest_compatible_version"]["version"] = "wrong label".into();
    let server = provider(serde_json::json!({"42:2.0":[node]})).await;
    let mut app = TestAppBuilder::new()
        .with_user("admin", "password", "admin")
        .with_mock_server(server)
        .build()
        .await;
    version_file(&app);
    app.login_as("admin", "password").await;
    let csrf = app.csrf_token_from("/quma/mods").await;
    app.post_form(
        "/quma/mods/install",
        &format!("mod_ref=42&version_id=420&csrf_token={csrf}"),
    )
    .await;
    assert!(
        app.db.lock().list_pending_ops().unwrap().is_empty(),
        "F6: selected record label must match tree label for mod-owned prerequisites too"
    );
}
