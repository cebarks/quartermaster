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
        tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(producer_to_apply(false));
    });
}

#[test]
fn reviewed_queue_producer_survives_preadmission_sweep() {
    queue_inspection::inspected(
        "reviewed_queue_producer_survives_preadmission_sweep",
        || {
            tokio::runtime::Runtime::new()
                .unwrap()
                .block_on(producer_to_apply(true));
        },
    );
}

async fn producer_to_apply(sweep_during_download: bool) {
    let root = tempfile::tempdir().unwrap();
    let dirs = QumaDirs::from_legacy(root.path().into());
    std::fs::create_dir_all(root.path().join("SPT/SPT_Data/configs")).unwrap();
    std::fs::write(root.path().join("SPT/SPT.Server.exe"), b"").unwrap();
    std::fs::write(
        root.path().join("SPT/SPT.Server.deps.json"),
        r#"{"libraries":{"SPT.Server/3.10.0":{}}}"#,
    )
    .unwrap();
    std::fs::write(
        root.path().join("SPT/SPT_Data/configs/core.json"),
        r#"{"sptVersion":"3.10.0","compatibleTarkovVersion":"0.16"}"#,
    )
    .unwrap();
    let db = Arc::new(Mutex::new(Database::open(&dirs.db_path()).unwrap()));
    db.lock()
        .insert_mod(
            Some(10),
            Some(100),
            "Installed dependency",
            None,
            "1.0",
            "forge",
            None,
            None,
        )
        .unwrap();
    let server = MockServer::start().await;
    let (reached_tx, reached_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let release_rx = Arc::new(Mutex::new(release_rx));
    for (id, version) in [(42, 420), (20, 200)] {
        let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        zip.start_file(
            format!("SPT/user/mods/mod-{id}/payload"),
            zip::write::SimpleFileOptions::default(),
        )
        .unwrap();
        zip.write_all(format!("payload {id}").as_bytes()).unwrap();
        let bytes = zip.finish().unwrap().into_inner();
        Mock::given(method("GET")).and(path(format!("/mod/{id}")))
                    .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"data":{"id":id,"name":format!("Mod {id}"),"slug":format!("mod-{id}")}}))).mount(&server).await;
        Mock::given(method("GET")).and(path(format!("/mod/{id}/versions")))
                    .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"data":[{"id":version,"version":"1.0","link":format!("{}/archive/{id}",server.uri())}]}))).mount(&server).await;
        let mock = Mock::given(method("GET")).and(path(format!("/archive/{id}")));
        if sweep_during_download && id == 42 {
            let reached = reached_tx.clone();
            let released = release_rx.clone();
            mock.respond_with(move |_: &wiremock::Request| {
                reached.send(()).unwrap();
                released
                    .lock()
                    .recv_timeout(std::time::Duration::from_secs(30))
                    .unwrap();
                ResponseTemplate::new(200).set_body_bytes(bytes.clone())
            })
            .mount(&server)
            .await;
        } else {
            mock.respond_with(ResponseTemplate::new(200).set_body_bytes(bytes))
                .mount(&server)
                .await;
        }
    }
    let installed = serde_json::json!({"id":10,"name":"Installed dependency","latest_compatible_version":{"id":100,"version":"1.0"},"dependencies":[],"conflict":false});
    let dep = serde_json::json!({"id":20,"name":"Dependency","latest_compatible_version":{"id":200,"version":"1.0"},"dependencies":[installed.clone()],"conflict":false});
    Mock::given(method("GET")).and(path("/mods/dependencies"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"data":{"42:1.0":[{"id":42,"name":"Main","latest_compatible_version":{"id":420,"version":"1.0"},"dependencies":[dep,installed],"conflict":false}]}}))).mount(&server).await;
    let forge = ForgeClient::with_base_url(server.uri()).unwrap();
    let sweeper = if sweep_during_download {
        std::fs::create_dir_all(dirs.queue_dir()).unwrap();
        std::fs::write(dirs.queue_dir().join("orphan.zip"), b"orphan").unwrap();
        let dirs = dirs.clone();
        Some(std::thread::spawn(move || {
            reached_rx
                .recv_timeout(std::time::Duration::from_secs(30))
                .unwrap();
            let second = Database::open(&dirs.db_path()).unwrap();
            assert!(
                second.list_pending_ops().unwrap().is_empty(),
                "pause must precede admission, not merely its commit"
            );
            assert!(
                std::fs::read_dir(dirs.queue_dir())
                    .unwrap()
                    .flatten()
                    .any(|e| e.file_name().to_string_lossy().starts_with("queued-")
                        && e.metadata().unwrap().is_file()
                        && e.metadata().unwrap().len() > 0),
                "dependency download must already be complete"
            );
            spt_quartermaster::queue::sweep_orphaned_archives(&dirs, &second);
            assert!(
                !dirs.queue_dir().join("orphan.zip").exists(),
                "sweep must execute, not skip a busy database"
            );
            release_tx.send(()).unwrap();
        }))
    } else {
        None
    };
    let staged = stage_and_queue_mod(
        &forge,
        &db,
        &dirs,
        &StageRequest {
            forge_mod_id: 42,
            version_id: 420,
            mod_name: "Main",
            slug: None,
            queued_by: None,
            metadata: Some(r#"{"request_id":77}"#),
        },
    )
    .await;
    if let Some(sweeper) = sweeper {
        sweeper.join().unwrap();
    }
    staged.unwrap();
    for op in db.lock().list_pending_ops().unwrap() {
        use sha2::Digest;
        let bytes =
            std::fs::read(op.archive_path.unwrap()).expect("admitted archive must remain usable");
        assert_eq!(
            op.artifact_sha256.as_deref(),
            Some(format!("{:x}", sha2::Sha256::digest(&bytes)).as_str())
        );
    }
    let batch = review(&db.lock(), ReviewScope::Protected).unwrap();
    assert_eq!(batch.items.len(), 2);
    for item in &batch.items {
        assert!(
            item.blocked_reason.is_none(),
            "{}: {:?}",
            item.name,
            item.blocked_reason
        );
    }
    let parent = batch
        .items
        .iter()
        .find(|i| i.forge_mod_id == Some(42))
        .unwrap();
    assert_eq!(parent.prerequisites.as_ref().unwrap().len(), 2);
    assert!(parent.metadata.contains("request_id"));
    let child = batch
        .items
        .iter()
        .find(|i| i.forge_mod_id == Some(20))
        .unwrap();
    assert_eq!(child.prerequisites.as_ref().unwrap().len(), 1);
    let config = Config {
        server_container: Some("stopped".into()),
        ..Default::default()
    };
    let manager = spt_quartermaster::container::ContainerManager::new(10).unwrap();
    let ctx = ApplyContext {
        config: &config,
        dirs: &dirs,
        forge: &forge,
        container_mgr: Some(&manager),
        svm: None,
        db: db.clone(),
    };
    let report = apply_selection(
        &ctx,
        server_transition::acquire(&dirs).await.unwrap(),
        ApplySelection::Confirmed {
            scope: ReviewScope::Protected,
            digest: batch.digest,
        },
    )
    .await
    .unwrap();
    assert_eq!(report.applied.len(), 2);
    let db = db.lock();
    let installed = db.get_mod_by_forge_id(10).unwrap().unwrap();
    assert_eq!(db.get_reverse_dependencies(installed.id).unwrap().len(), 2);
    assert!(db.list_pending_ops().unwrap().is_empty());
    for (id, version) in [(20, 200), (42, 420)] {
        assert_eq!(
            db.get_mod_by_forge_id(id)
                .unwrap()
                .unwrap()
                .forge_version_id,
            Some(version)
        );
        assert_eq!(
            std::fs::read(
                dirs.mod_overlay()
                    .join(format!("SPT/user/mods/mod-{id}/payload"))
            )
            .unwrap(),
            format!("payload {id}").as_bytes()
        );
    }
    assert_eq!(
        std::fs::read(dirs.mod_overlay().join("SPT/user/mods/mod-42/payload")).unwrap(),
        b"payload 42"
    );
}
