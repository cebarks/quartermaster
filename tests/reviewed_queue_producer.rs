#[path = "common/queue_inspection.rs"]
mod queue_inspection;
use parking_lot::Mutex;
use spt_quartermaster::{
    config::Config,
    db::Database,
    dirs::QumaDirs,
    forge::client::ForgeClient,
    queue::{
        review::{apply_selection, review, ApplyContext, ApplySelection, ReviewScope},
        stage_and_queue_mod, StageRequest,
    },
    server_transition,
};
use std::{io::Write, sync::Arc};
use wiremock::{
    matchers::{method, path},
    Mock, MockServer, ResponseTemplate,
};

#[test]
fn reviewed_queue_fresh_forge_producer_to_apply() {
    queue_inspection::inspected("reviewed_queue_fresh_forge_producer_to_apply", || {
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            let root = tempfile::tempdir().unwrap(); let dirs = QumaDirs::from_legacy(root.path().into());
            std::fs::create_dir_all(root.path().join("SPT/SPT_Data/configs")).unwrap();
            std::fs::write(root.path().join("SPT/SPT.Server.exe"), b"").unwrap();
            std::fs::write(root.path().join("SPT/SPT.Server.deps.json"), r#"{"libraries":{"SPT.Server/3.10.0":{}}}"#).unwrap();
            std::fs::write(root.path().join("SPT/SPT_Data/configs/core.json"), r#"{"sptVersion":"3.10.0","compatibleTarkovVersion":"0.16"}"#).unwrap();
            let db = Arc::new(Mutex::new(Database::open(&dirs.db_path()).unwrap()));
            db.lock().insert_mod(Some(10), Some(100), "Installed dependency", None, "1.0", "forge", None, None).unwrap();
            let server = MockServer::start().await;
            for (id, version) in [(42,420), (20,200)] {
                let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
                zip.start_file(format!("SPT/user/mods/mod-{id}/payload"), zip::write::SimpleFileOptions::default()).unwrap();
                zip.write_all(format!("payload {id}").as_bytes()).unwrap();
                let bytes = zip.finish().unwrap().into_inner();
                Mock::given(method("GET")).and(path(format!("/mod/{id}")))
                    .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"data":{"id":id,"name":format!("Mod {id}"),"slug":format!("mod-{id}")}}))).mount(&server).await;
                Mock::given(method("GET")).and(path(format!("/mod/{id}/versions")))
                    .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"data":[{"id":version,"version":"1.0","link":format!("{}/archive/{id}",server.uri())}]}))).mount(&server).await;
                Mock::given(method("GET")).and(path(format!("/archive/{id}")))
                    .respond_with(ResponseTemplate::new(200).set_body_bytes(bytes)).mount(&server).await;
            }
            let installed = serde_json::json!({"id":10,"name":"Installed dependency","latest_compatible_version":{"id":100,"version":"1.0"},"dependencies":[],"conflict":false});
            let dep = serde_json::json!({"id":20,"name":"Dependency","latest_compatible_version":{"id":200,"version":"1.0"},"dependencies":[installed.clone()],"conflict":false});
            Mock::given(method("GET")).and(path("/mods/dependencies"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"data":{"42:1.0":[{"id":42,"name":"Main","latest_compatible_version":{"id":420,"version":"1.0"},"dependencies":[dep,installed],"conflict":false}]}}))).mount(&server).await;
            let forge = ForgeClient::with_base_url(server.uri()).unwrap();
            stage_and_queue_mod(&forge, &db, &dirs, &StageRequest { forge_mod_id:42, version_id:420, mod_name:"Main", slug:None, queued_by:None, metadata:Some(r#"{"request_id":77}"#) }).await.unwrap();
            let batch = review(&db.lock(), ReviewScope::Protected).unwrap();
            assert_eq!(batch.items.len(), 2);
            for item in &batch.items { assert!(item.blocked_reason.is_none(), "{}: {:?}", item.name, item.blocked_reason); }
            let parent = batch.items.iter().find(|i| i.forge_mod_id == Some(42)).unwrap();
            assert_eq!(parent.prerequisites.as_ref().unwrap().len(), 2);
            assert!(parent.metadata.contains("request_id"));
            let child = batch.items.iter().find(|i| i.forge_mod_id == Some(20)).unwrap();
            assert_eq!(child.prerequisites.as_ref().unwrap().len(), 1);
            let config = Config { server_container:Some("stopped".into()), ..Default::default() };
            let manager = spt_quartermaster::container::ContainerManager::new(10).unwrap();
            let ctx = ApplyContext { config:&config, dirs:&dirs, forge:&forge, container_mgr:Some(&manager), svm:None, db:db.clone() };
            let report = apply_selection(&ctx, server_transition::acquire(&dirs).await.unwrap(), ApplySelection::Confirmed { scope:ReviewScope::Protected, digest:batch.digest }).await.unwrap();
            assert_eq!(report.applied.len(), 2);
            let db = db.lock();
            let installed = db.get_mod_by_forge_id(10).unwrap().unwrap();
            assert_eq!(db.get_reverse_dependencies(installed.id).unwrap().len(), 2);
            assert!(db.list_pending_ops().unwrap().is_empty());
            assert_eq!(std::fs::read(dirs.mod_overlay().join("SPT/user/mods/mod-42/payload")).unwrap(), b"payload 42");
        });
    });
}
