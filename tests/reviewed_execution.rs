//! Private bytes and a Unix-socket Podman inspection double; never a game install.
use parking_lot::Mutex;
use spt_quartermaster::{
    config::Config,
    db::{
        queue_review::ReviewPolicy,
        users::{InsertPendingOp, QueueAction},
        Database,
    },
    dirs::QumaDirs,
    forge::client::ForgeClient,
    queue::review::{review, ReviewScope},
};
use std::{
    io::{Read, Write},
    sync::Arc,
};

fn archive(root: &std::path::Path, name: &str, bytes: &[u8]) -> std::path::PathBuf {
    let path = root.join(format!("{name}.zip"));
    let mut zip = zip::ZipWriter::new(std::fs::File::create(&path).unwrap());
    zip.start_file(
        format!("SPT/user/mods/{name}/payload"),
        zip::write::SimpleFileOptions::default(),
    )
    .unwrap();
    zip.write_all(bytes).unwrap();
    zip.finish().unwrap();
    path
}

// Build actual schema-31 data, then let Database::open perform the real upgrade.
// No live guard is disabled to manufacture an incompatible current admission.
fn seed_legacy_prerequisite_conflict(dirs: &QumaDirs) {
    use sha2::{Digest, Sha256};
    let conn = rusqlite::Connection::open(dirs.db_path()).unwrap();
    let mut scripts: Vec<_> =
        std::fs::read_dir(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("migrations"))
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.extension().is_some_and(|e| e == "sql"))
            .collect();
    scripts.sort();
    assert!(scripts.len() >= 31);
    for (i, path) in scripts.iter().take(31).enumerate() {
        assert!(path
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with(&format!("{:03}_", i + 1)));
        conn.execute_batch(&std::fs::read_to_string(path).unwrap())
            .unwrap();
        conn.pragma_update(None, "user_version", (i + 1) as i32)
            .unwrap();
    }
    let file = "SPT/user/mods/mod-1/payload";
    let live = dirs.mod_overlay().join(file);
    std::fs::create_dir_all(live.parent().unwrap()).unwrap();
    std::fs::write(&live, b"version 1").unwrap();
    conn.execute("INSERT INTO installed_mods(id,forge_mod_id,forge_version_id,name,version,source) VALUES(1,1,1,'Fixture','1','forge')",[]).unwrap();
    conn.execute(
        "INSERT INTO installed_files(mod_id,file_path,file_hash,file_size) VALUES(1,?1,?2,9)",
        rusqlite::params![
            file,
            format!("{:032x}", xxhash_rust::xxh3::xxh3_128(b"version 1"))
        ],
    )
    .unwrap();
    for (row, id, action, version, deps) in [
        (
            2,
            2,
            "install",
            1,
            serde_json::json!([{"forge_mod_id":1,"version_id":1}]),
        ),
        (3, 1, "update", 2, serde_json::json!([])),
    ] {
        let path = archive(
            &dirs.root,
            &format!("mod-{id}"),
            format!("version {version}").as_bytes(),
        );
        let bytes = std::fs::read(&path).unwrap();
        let meta =
            serde_json::json!({"version":version.to_string(),"dependencies":deps}).to_string();
        conn.execute("INSERT INTO pending_operations(id,action,forge_mod_id,forge_version_id,mod_name,metadata,archive_path,artifact_sha256,artifact_size,origin,review_policy,source,item_type) VALUES(?1,?2,?3,?4,'Fixture',?5,?6,?7,?8,'web','review_required','forge','mod')",rusqlite::params![row,action,id,version,meta,path.to_str().unwrap(),format!("{:x}",Sha256::digest(&bytes)),bytes.len() as i64]).unwrap();
    }
    assert_eq!(
        conn.pragma_query_value(None, "user_version", |r| r.get::<_, i32>(0))
            .unwrap(),
        31
    );
    assert_eq!(
        conn.query_row("SELECT count(*) FROM pending_operations", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        2
    );
}

struct Fixture {
    _root: tempfile::TempDir,
    dirs: QumaDirs,
    db: Arc<Mutex<Database>>,
    config: Config,
    forge: ForgeClient,
}
impl Fixture {
    fn new() -> Self {
        Self::new_with_legacy_conflict(false)
    }
    fn new_with_legacy_conflict(legacy: bool) -> Self {
        let root = tempfile::tempdir().unwrap();
        let dirs = QumaDirs::from_legacy(root.path().into());
        std::fs::create_dir_all(root.path().join("SPT")).unwrap();
        std::fs::write(root.path().join("SPT/SPT.Server.exe"), b"").unwrap();
        if legacy {
            seed_legacy_prerequisite_conflict(&dirs);
        }
        let db = Arc::new(Mutex::new(Database::open(&dirs.db_path()).unwrap()));
        Self {
            _root: root,
            dirs,
            db,
            config: Config {
                server_container: Some("stopped".into()),
                ..Default::default()
            },
            forge: ForgeClient::with_base_url("http://127.0.0.1:1".into()).unwrap(),
        }
    }
    fn stage(&self, id: i64, action: QueueAction, version: i64, deps: serde_json::Value) -> i64 {
        self.try_stage(id, action, version, deps).unwrap()
    }
    fn try_stage(
        &self,
        id: i64,
        action: QueueAction,
        version: i64,
        deps: serde_json::Value,
    ) -> rusqlite::Result<i64> {
        let path = archive(
            &self.dirs.root,
            &format!("mod-{id}"),
            format!("version {version}").as_bytes(),
        );
        self.db.lock().insert_pending_op(&InsertPendingOp {
            action,
            forge_mod_id: Some(id),
            forge_version_id: Some(version),
            mod_name: "Fixture",
            metadata: Some(
                &serde_json::json!({"version":version.to_string(),"dependencies":deps}).to_string(),
            ),
            queued_by: None,
            item_type: "mod",
            forge_addon_id: None,
            archive_path: path.to_str(),
            source: "forge",
            source_url: None,
            origin: "web",
            review_policy: ReviewPolicy::ReviewRequired,
        })
    }
}

fn inspected(test: &str, run: impl FnOnce()) {
    if std::env::var_os("QUMA_REVIEW_INSPECTION_CHILD").is_some() {
        run();
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let socket = root.path().join("podman.sock");
    let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop = done.clone();
    let replace_marker = root.path().join("replace-source");
    let server = std::thread::spawn(move || {
        while let Ok((mut stream, _)) = listener.accept() {
            if stop.load(std::sync::atomic::Ordering::SeqCst) {
                break;
            }
            stream
                .set_read_timeout(Some(std::time::Duration::from_secs(5)))
                .unwrap();
            let mut buf = [0; 8192];
            let n = stream.read(&mut buf).unwrap();
            let request = String::from_utf8_lossy(&buf[..n]);
            assert!(
                request.contains("/json "),
                "unexpected mutation request: {request}"
            );
            if let Ok(path) = std::fs::read_to_string(&replace_marker) {
                // Test-only race: prepare_update runs after private verification, before ops.
                std::fs::write(path, b"replacement producer bytes").unwrap();
                std::fs::remove_file(&replace_marker).unwrap();
            }
            let (status, body) = if request.contains("failed") {
                (
                    "500 Internal Server Error",
                    r#"{"message":"inspection failed"}"#,
                )
            } else if request.contains("unknown") {
                ("200 OK", r#"{"State":{}}"#)
            } else if request.contains("running") {
                ("200 OK", r#"{"State":{"Status":"running","Running":true}}"#)
            } else {
                ("200 OK", r#"{"State":{"Status":"exited","Running":false}}"#)
            };
            write!(stream,"HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len()).unwrap();
        }
    });
    eprintln!("{test}: PRIVATE PODMAN INSPECTION DOUBLE (not actual Podman)");
    let result = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test, "--nocapture"])
        .env("QUMA_REVIEW_INSPECTION_CHILD", "1")
        .env("QUMA_REVIEW_FIXTURE_DIR", root.path())
        .env("DOCKER_HOST", format!("unix://{}", socket.display()))
        .status()
        .unwrap();
    done.store(true, std::sync::atomic::Ordering::SeqCst);
    let _ = std::os::unix::net::UnixStream::connect(socket);
    server.join().unwrap();
    assert!(result.success());
}

#[test]
fn reviewed_queue_pinned_addon_confirmation() {
    inspected("reviewed_queue_pinned_addon_confirmation", || {
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            let f = Fixture::new();
            let parent =
                f.db.lock()
                    .insert_mod(Some(9), Some(90), "Parent", None, "9", "forge", None, None)
                    .unwrap();
            let path = archive(&f.dirs.root, "reviewed-addon", b"reviewed addon bytes");
            f.db.lock()
                .insert_pending_op(&InsertPendingOp {
                    action: QueueAction::Install,
                    forge_mod_id: None,
                    forge_version_id: Some(220),
                    mod_name: "Reviewed addon",
                    metadata: Some(r#"{"version":"22","parent_forge_mod_id":9,"dependencies":[]}"#),
                    queued_by: None,
                    item_type: "addon",
                    forge_addon_id: Some(22),
                    archive_path: path.to_str(),
                    source: "forge",
                    source_url: None,
                    origin: "web",
                    review_policy: ReviewPolicy::ReviewRequired,
                })
                .unwrap();
            let digest = review(&f.db.lock(), ReviewScope::Protected).unwrap().digest;
            let manager = spt_quartermaster::container::ContainerManager::new(10).unwrap();
            let result = f.apply(Some(&manager), digest).await.unwrap();
            assert_eq!(result.applied.len(), 1);
            assert_eq!(
                f.db.lock()
                    .get_addon_by_forge_id(22)
                    .unwrap()
                    .unwrap()
                    .parent_mod_id,
                parent
            );
            assert_eq!(
                std::fs::read(
                    f.dirs
                        .mod_overlay()
                        .join("SPT/user/mods/reviewed-addon/payload")
                )
                .unwrap(),
                b"reviewed addon bytes"
            );
        });
    });
}

#[test]
fn reviewed_queue_automatic_retry_preserves_unknown_parent_graph() {
    inspected(
        "reviewed_queue_automatic_retry_preserves_unknown_parent_graph",
        || {
            tokio::runtime::Runtime::new().unwrap().block_on(async {
                use spt_quartermaster::queue::review::{
                    apply_selection, ApplyContext, ApplySelection,
                };
                let f = Fixture::new();
                for (id, metadata) in [
                    (1, r#"{"version":"1","queued_for":[2]}"#),
                    (2, r#"{"version":"2"}"#),
                ] {
                    let path = archive(&f.dirs.root, &format!("mod-{id}"), b"payload");
                    if id == 2 {
                        std::fs::write(&path, b"not an archive").unwrap();
                    }
                    f.db.lock()
                        .insert_pending_op(&InsertPendingOp {
                            action: QueueAction::Install,
                            forge_mod_id: Some(id),
                            forge_version_id: Some(id),
                            mod_name: "automatic",
                            metadata: Some(metadata),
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
                }
                let manager = spt_quartermaster::container::ContainerManager::new(10).unwrap();
                let ctx = ApplyContext {
                    config: &f.config,
                    dirs: &f.dirs,
                    forge: &f.forge,
                    container_mgr: Some(&manager),
                    svm: None,
                    db: f.db.clone(),
                };
                let first = apply_selection(
                    &ctx,
                    spt_quartermaster::server_transition::acquire(&f.dirs)
                        .await
                        .unwrap(),
                    ApplySelection::AutomaticOnly,
                )
                .await
                .unwrap();
                assert_eq!((first.applied.len(), first.failed.len()), (1, 1));
                let second = apply_selection(
                    &ctx,
                    spt_quartermaster::server_transition::acquire(&f.dirs)
                        .await
                        .unwrap(),
                    ApplySelection::AutomaticOnly,
                )
                .await
                .unwrap();
                assert_eq!(
                    second.failed.len(),
                    0,
                    "unknown graph must not be silently discarded on retry"
                );
                assert_eq!(second.blocked.len(), 1);
                assert!(second.blocked[0].reason.contains("dependency evidence"));
                assert!(f.db.lock().get_mod_by_forge_id(2).unwrap().is_none());
            });
        },
    );
}

#[test]
fn reviewed_queue_automatic_shared_executor() {
    inspected("reviewed_queue_automatic_shared_executor", || {
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            use spt_quartermaster::queue::review::{apply_selection, ApplyContext, ApplySelection};
            let f = Fixture::new();
            let protected = f.stage(1, QueueAction::Install, 10, serde_json::json!([]));
            let path = archive(&f.dirs.root, "mod-2", b"version 20");
            f.db.lock()
                .insert_pending_op(&InsertPendingOp {
                    action: QueueAction::Install,
                    forge_mod_id: Some(2),
                    forge_version_id: Some(20),
                    mod_name: "automatic",
                    metadata: Some(r#"{"version":"20"}"#),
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
            for source in ["file", "url"] {
                let path = archive(&f.dirs.root, source, source.as_bytes());
                f.db.lock()
                    .insert_pending_op(&InsertPendingOp {
                        action: QueueAction::Install,
                        forge_mod_id: None,
                        forge_version_id: None,
                        mod_name: source,
                        metadata: None,
                        queued_by: None,
                        item_type: "mod",
                        forge_addon_id: None,
                        archive_path: path.to_str(),
                        source,
                        source_url: (source == "url")
                            .then_some("https://example.invalid/immutable.zip"),
                        origin: "cli",
                        review_policy: ReviewPolicy::CliAutomatic,
                    })
                    .unwrap();
            }
            let parent =
                f.db.lock()
                    .insert_mod(
                        Some(9),
                        Some(90),
                        "Addon parent",
                        None,
                        "9",
                        "forge",
                        None,
                        None,
                    )
                    .unwrap();
            let path = archive(&f.dirs.root, "addon", b"addon payload");
            f.db.lock()
                .insert_pending_op(&InsertPendingOp {
                    action: QueueAction::Install,
                    forge_mod_id: None,
                    forge_version_id: Some(220),
                    mod_name: "Addon",
                    metadata: Some(r#"{"version":"22","parent_forge_mod_id":9}"#),
                    queued_by: None,
                    item_type: "addon",
                    forge_addon_id: Some(22),
                    archive_path: path.to_str(),
                    source: "forge",
                    source_url: None,
                    origin: "cli",
                    review_policy: ReviewPolicy::CliAutomatic,
                })
                .unwrap();
            let corrupt = archive(&f.dirs.root, "corrupt", b"captured bytes");
            f.db.lock()
                .insert_pending_op(&InsertPendingOp {
                    action: QueueAction::Install,
                    forge_mod_id: Some(44),
                    forge_version_id: Some(440),
                    mod_name: "corrupt",
                    metadata: Some(r#"{"version":"44"}"#),
                    queued_by: None,
                    item_type: "mod",
                    forge_addon_id: None,
                    archive_path: corrupt.to_str(),
                    source: "forge",
                    source_url: None,
                    origin: "cli",
                    review_policy: ReviewPolicy::CliAutomatic,
                })
                .unwrap();
            let mut bytes = std::fs::read(&corrupt).unwrap();
            bytes[0] ^= 1;
            std::fs::write(&corrupt, bytes).unwrap();
            let manager = spt_quartermaster::container::ContainerManager::new(10).unwrap();
            let ctx = ApplyContext {
                config: &f.config,
                dirs: &f.dirs,
                forge: &f.forge,
                container_mgr: Some(&manager),
                svm: None,
                db: f.db.clone(),
            };
            let report = apply_selection(
                &ctx,
                spt_quartermaster::server_transition::acquire(&f.dirs)
                    .await
                    .unwrap(),
                ApplySelection::AutomaticOnly,
            )
            .await
            .unwrap();
            assert_eq!(report.applied.len(), 4, "{report:?}");
            assert_eq!(report.failed.len(), 1);
            assert!(f.db.lock().get_mod_by_forge_id(44).unwrap().is_none());
            assert_eq!(
                f.db.lock()
                    .get_addon_by_forge_id(22)
                    .unwrap()
                    .unwrap()
                    .parent_mod_id,
                parent
            );
            for source in ["file", "url"] {
                assert_eq!(
                    std::fs::read(
                        f.dirs
                            .mod_overlay()
                            .join(format!("SPT/user/mods/{source}/payload"))
                    )
                    .unwrap(),
                    source.as_bytes()
                );
            }
            assert!(report.blocked.iter().any(|i| i.row_id == protected));
            assert_eq!(
                f.db.lock()
                    .get_mod_by_forge_id(2)
                    .unwrap()
                    .unwrap()
                    .forge_version_id,
                Some(20)
            );
            assert_eq!(
                std::fs::read(f.dirs.mod_overlay().join("SPT/user/mods/mod-2/payload")).unwrap(),
                b"version 20"
            );
            assert!(f.db.lock().get_mod_by_forge_id(1).unwrap().is_none());
            assert_eq!(f.db.lock().list_pending_ops().unwrap().len(), 2);
        });
    });
}

impl Fixture {
    async fn apply(
        &self,
        manager: Option<&spt_quartermaster::container::ContainerManager>,
        digest: String,
    ) -> anyhow::Result<spt_quartermaster::queue::review::ApplyReport> {
        use spt_quartermaster::{
            queue::review::{apply_selection, ApplyContext, ApplySelection},
            server_transition,
        };
        let ctx = ApplyContext {
            config: &self.config,
            dirs: &self.dirs,
            forge: &self.forge,
            container_mgr: manager,
            svm: None,
            db: self.db.clone(),
        };
        apply_selection(
            &ctx,
            server_transition::acquire(&self.dirs).await?,
            ApplySelection::Confirmed {
                scope: ReviewScope::Protected,
                digest,
            },
        )
        .await
    }
    fn digest(&self) -> String {
        review(&self.db.lock(), ReviewScope::Protected)
            .unwrap()
            .digest
    }
    fn bytes(&self, id: i64) -> Vec<u8> {
        std::fs::read(
            self.dirs
                .mod_overlay()
                .join(format!("SPT/user/mods/mod-{id}/payload")),
        )
        .unwrap()
    }
}

#[test]
fn reviewed_queue_records_parent_edges_after_apply() {
    inspected("reviewed_queue_records_parent_edges_after_apply", || {
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            let f = Fixture::new();
            let mgr = spt_quartermaster::container::ContainerManager::new(1).unwrap();
            f.stage(
                2,
                QueueAction::Install,
                1,
                serde_json::json!([{ "forge_mod_id":1,"version_id":1 }]),
            );
            f.stage(1, QueueAction::Install, 1, serde_json::json!([]));
            let digest = f.digest();
            let result = f.apply(Some(&mgr), digest.clone()).await.unwrap();
            assert_eq!(result.applied.len(), 2, "{result:?}");
            assert_eq!(f.bytes(2), b"version 1");
            assert!(f.apply(Some(&mgr), digest).await.is_err());
            {
                let db = f.db.lock();
                let d = db.get_mod_by_forge_id(1).unwrap().unwrap();
                assert_eq!(db.get_reverse_dependencies(d.id).unwrap().len(), 1);
                assert!(db.list_pending_ops().unwrap().is_empty());
            }
            f.stage(3, QueueAction::Install, 1, serde_json::json!([]));
            assert_eq!(
                f.apply(Some(&mgr), f.digest()).await.unwrap().applied.len(),
                1
            );
            f.stage(
                2,
                QueueAction::Update,
                2,
                serde_json::json!([{ "forge_mod_id":3,"version_id":1 }]),
            );
            let result = f.apply(Some(&mgr), f.digest()).await.unwrap();
            assert_eq!(result.applied.len(), 1, "{result:?}");
            assert_eq!(f.bytes(2), b"version 2");
            let db = f.db.lock();
            let p = db.get_mod_by_forge_id(2).unwrap().unwrap();
            assert_eq!(p.forge_version_id, Some(2));
            let d = db.get_mod_by_forge_id(1).unwrap().unwrap();
            assert!(db.get_reverse_dependencies(d.id).unwrap().is_empty());
            let d = db.get_mod_by_forge_id(3).unwrap().unwrap();
            assert_eq!(db.get_reverse_dependencies(d.id).unwrap()[0].mod_id, p.id);
        })
    });
}

#[test]
fn reviewed_queue_managed_stop_required() {
    inspected("reviewed_queue_managed_stop_required", || {
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            let mgr = spt_quartermaster::container::ContainerManager::new(1).unwrap();
            for state in [
                None,
                Some("unknown"),
                Some("failed"),
                Some("running"),
                Some("stopped"),
            ] {
                let mut f = Fixture::new();
                f.config.server_container = state.map(str::to_owned);
                f.stage(1, QueueAction::Install, 1, serde_json::json!([]));
                let result = f
                    .apply(
                        if state == Some("stopped") {
                            None
                        } else {
                            Some(&mgr)
                        },
                        f.digest(),
                    )
                    .await;
                assert!(result.is_err());
                assert!(f.db.lock().get_mod_by_forge_id(1).unwrap().is_none());
                assert!(!f
                    .dirs
                    .mod_overlay()
                    .join("SPT/user/mods/mod-1/payload")
                    .exists());
            }
        })
    });
}

#[test]
fn reviewed_queue_stale_or_replayed() {
    inspected("reviewed_queue_stale_or_replayed", || {
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            let f = Fixture::new();
            let mgr = spt_quartermaster::container::ContainerManager::new(1).unwrap();
            let row = f.stage(1, QueueAction::Install, 1, serde_json::json!([]));
            let old = f.digest();
            f.db.lock()
                .update_pending_op_metadata(row, r#"{"version":"changed","dependencies":[]}"#)
                .unwrap();
            assert!(f.apply(Some(&mgr), old).await.is_err());
            assert!(f.db.lock().get_mod_by_forge_id(1).unwrap().is_none());
            let digest = f.digest();
            let path = f.dirs.root.join("mod-1.zip");
            let mut bytes = std::fs::read(&path).unwrap();
            bytes[0] ^= 1;
            std::fs::write(&path, bytes).unwrap();
            let result = f.apply(Some(&mgr), digest.clone()).await.unwrap();
            assert_eq!(result.failed.len(), 1);
            assert!(f.db.lock().get_mod_by_forge_id(1).unwrap().is_none());
            assert!(f.apply(Some(&mgr), digest).await.is_err());
        })
    });
}

fn linked_recipient(f: &Fixture, row: i64, version: &str) -> i64 {
    use spt_quartermaster::db::requests::RequestStatus;
    let db = f.db.lock();
    let user = db
        .get_user_by_username("linked-player")
        .unwrap()
        .map(|u| u.id)
        .unwrap_or_else(|| {
            db.insert_user("linked-player", None, None, "player", false)
                .unwrap()
        });
    let id = db
        .create_mod_request(user, 2, "Target", None, None, "unknown", None)
        .unwrap();
    db.transition_request_status(
        id,
        &[RequestStatus::Pending],
        RequestStatus::Queued,
        None,
        None,
    )
    .unwrap();
    db.conn()
        .execute(
            "UPDATE mod_requests SET target_version_id=1,target_version=?2 WHERE id=?1",
            rusqlite::params![id, version],
        )
        .unwrap();
    db.conn()
        .execute(
            "INSERT INTO request_queue_links(request_id,operation_id) VALUES (?1,?2)",
            rusqlite::params![id, row],
        )
        .unwrap();
    id
}

#[test]
fn fix1_f3_apply_validates_every_recipient_before_effects() {
    inspected(
        "fix1_f3_apply_validates_every_recipient_before_effects",
        || {
            tokio::runtime::Runtime::new().unwrap().block_on(async {
                for mode in [
                    "changed_operation_label",
                    "mismatching_recipient",
                    "ineligible_recipient",
                    "two_valid",
                ] {
                    let f = Fixture::new();
                    let mgr = spt_quartermaster::container::ContainerManager::new(1).unwrap();
                    let row = f.stage(2, QueueAction::Install, 1, serde_json::json!([]));
                    let first = linked_recipient(&f, row, "1");
                    let second = linked_recipient(
                        &f,
                        row,
                        if mode == "mismatching_recipient" {
                            "different"
                        } else {
                            "1"
                        },
                    );
                    if mode == "changed_operation_label" {
                        f.db.lock()
                            .update_pending_op_metadata(
                                row,
                                r#"{"version":"changed","dependencies":[]}"#,
                            )
                            .unwrap();
                    }
                    if mode == "ineligible_recipient" {
                        f.db.lock()
                            .conn()
                            .execute(
                                "UPDATE mod_requests SET status='rejected' WHERE id=?1",
                                [second],
                            )
                            .unwrap();
                    }
                    let _ = f.apply(Some(&mgr), f.digest()).await;
                    let db = f.db.lock();
                    if mode == "two_valid" {
                        assert!(db.list_pending_ops().unwrap().is_empty());
                        for id in [first, second] {
                            assert_eq!(
                                db.get_mod_request(id).unwrap().unwrap().status,
                                "installed"
                            );
                        }
                    } else {
                        assert!(
                            db.get_mod_by_forge_id(2).unwrap().is_none(),
                            "{mode}: invalid recipient must block live effects"
                        );
                        assert_eq!(db.list_pending_ops().unwrap().len(), 1);
                        assert_eq!(db.get_mod_request(first).unwrap().unwrap().status, "queued");
                        assert!(db
                            .get_request_status_log(first)
                            .unwrap()
                            .iter()
                            .all(|e| e.to_status != "installed"));
                    }
                }
            });
        },
    );
}

#[test]
fn fix1_f3_recovery_requires_all_recipient_transitions() {
    inspected(
        "fix1_f3_recovery_requires_all_recipient_transitions",
        || {
            tokio::runtime::Runtime::new().unwrap().block_on(async {
            use spt_quartermaster::{queue::review::{ApplyContext, reconcile_claims}, server_transition};
            let f = Fixture::new();
            let mgr = spt_quartermaster::container::ContainerManager::new(1).unwrap();
            let row = f.stage(2, QueueAction::Install, 1, serde_json::json!([]));
            let first = linked_recipient(&f, row, "1"); let second = linked_recipient(&f, row, "1");
            f.db.lock().conn().execute_batch("CREATE TRIGGER interrupt_recipients BEFORE UPDATE OF status ON queue_claims WHEN NEW.status='applied' BEGIN SELECT RAISE(ABORT,'fixture interrupt completion'); END;").unwrap();
            assert_eq!(f.apply(Some(&mgr), f.digest()).await.unwrap().uncertain.len(), 1);
            let reopened = Database::open(&f.dirs.db_path()).unwrap();
            reopened.conn().execute_batch("DROP TRIGGER interrupt_recipients").unwrap();
            let installed = reopened.get_mod_by_forge_id(2).unwrap().unwrap();
            reopened.conn().execute("UPDATE mod_requests SET status='rejected' WHERE id=?1", [second]).unwrap();
            let db = Arc::new(Mutex::new(reopened));
            let ctx = ApplyContext { config: &f.config, dirs: &f.dirs, forge: &f.forge, container_mgr: Some(&mgr), svm: None, db: db.clone() };
            let guard = server_transition::acquire(&f.dirs).await.unwrap();
            let result = reconcile_claims(&ctx, guard.clone()).await.unwrap();
            assert!(result.applied.is_empty(), "an ineligible recipient must not be silently skipped");
            assert_eq!(db.lock().get_mod_request(first).unwrap().unwrap().status, "queued");
            assert_eq!(db.lock().list_pending_ops().unwrap().len(), 1);
            db.lock().conn().execute("UPDATE mod_requests SET status='queued' WHERE id=?1", [second]).unwrap();
            // A known label mismatch on the proven installed target also blocks recovery.
            db.lock().conn().execute("UPDATE installed_mods SET version='different' WHERE id=?1", [installed.id]).unwrap();
            assert!(reconcile_claims(&ctx, guard.clone()).await.unwrap().applied.is_empty());
            db.lock().conn().execute("UPDATE installed_mods SET version='1' WHERE id=?1", [installed.id]).unwrap();
            let payload = f.dirs.mod_overlay().join("SPT/user/mods/mod-2/payload");
            use std::os::unix::fs::MetadataExt;
            let inode = std::fs::metadata(&payload).unwrap().ino();
            std::fs::remove_file(f.dirs.root.join("mod-2.zip")).unwrap();
            assert_eq!(reconcile_claims(&ctx, guard).await.unwrap().applied.len(), 1);
            assert_eq!(std::fs::metadata(payload).unwrap().ino(), inode);
            let db = db.lock();
            assert_eq!(db.get_mod_by_forge_id(2).unwrap().unwrap().id, installed.id);
            for id in [first, second] { assert_eq!(db.get_mod_request(id).unwrap().unwrap().status, "installed"); }
        });
        },
    );
}

#[test]
fn reviewed_queue_recovers_parent_edges() {
    inspected("reviewed_queue_recovers_parent_edges", || {
        tokio::runtime::Runtime::new().unwrap().block_on(async {
        use spt_quartermaster::{queue::review::{ApplyContext,reconcile_claims},server_transition};
        let f=Fixture::new(); let mgr=spt_quartermaster::container::ContainerManager::new(1).unwrap();
        f.stage(1,QueueAction::Install,1,serde_json::json!([]));
        assert_eq!(f.apply(Some(&mgr),f.digest()).await.unwrap().applied.len(),1);
        let row=f.stage(2,QueueAction::Install,1,serde_json::json!([{ "forge_mod_id":1,"version_id":1 }]));
        use spt_quartermaster::db::requests::RequestStatus;
        let (request, unrelated)={
            let db=f.db.lock();
            let user=db.insert_user("requester",None,None,"player",false).unwrap();
            let request=db.create_mod_request(user,2,"Fixture",None,None,"compatible",None).unwrap();
            db.transition_request_status(request,&[RequestStatus::Pending],RequestStatus::Queued,None,None).unwrap();
            db.conn().execute("UPDATE mod_requests SET target_version_id=1,target_version='1' WHERE id=?1", [request]).unwrap();
            db.conn().execute("INSERT INTO request_queue_links(request_id,operation_id) VALUES (?1,?2)", rusqlite::params![request,row]).unwrap();
            let unrelated=db.create_mod_request(user,2,"Other version",None,None,"compatible",None).unwrap();
            db.transition_request_status(unrelated,&[RequestStatus::Pending],RequestStatus::Approved,None,None).unwrap();
            db.conn().execute("UPDATE mod_requests SET target_version_id=99,target_version='99' WHERE id=?1", [unrelated]).unwrap();
            (request, unrelated)
        };
        // Persisted SQLite failure seam: the real ops write files/installed record,
        // but the atomic edge/outcome transaction cannot commit.
        f.db.lock().conn().execute_batch("CREATE TRIGGER interrupt_completion BEFORE UPDATE OF status ON queue_claims WHEN NEW.status='applied' BEGIN SELECT RAISE(ABORT,'fixture interrupt before completion'); END;").unwrap();
        let digest=f.digest(); let result=f.apply(Some(&mgr),digest.clone()).await.unwrap();
        assert_eq!(result.uncertain.len(),1,"{result:?}"); assert_eq!(f.bytes(2),b"version 1");
        let second=Database::open(&f.dirs.db_path()).unwrap();
        assert_eq!(second.get_mod_request(request).unwrap().unwrap().status,RequestStatus::Queued.as_str(),"request must not publish before edges/outcome commit");
        assert!(second.delete_pending_op(row).is_err());
        assert!(second.update_pending_op_metadata(row,"{}").is_err());
        assert!(second.conn().execute("INSERT INTO queue_attempts(scope,digest) VALUES ('protected',?1)",[&digest]).is_err(),"submission is single-use across connections");
        assert!(second.conn().execute("UPDATE pending_operations SET forge_version_id=99 WHERE id=?1",[row]).is_err());
        assert!(second.conn().execute("UPDATE mod_requests SET target_version_id=99 WHERE id=?1",[request]).is_err());
        assert!(second.conn().execute("DELETE FROM request_queue_links WHERE request_id=?1",[request]).is_err());
        assert!(second.conn().execute("INSERT INTO request_queue_links(request_id,operation_id) VALUES (?1,?2)",rusqlite::params![unrelated,row]).is_err());
        assert!(f.apply(Some(&mgr),digest).await.is_err());
        let archive_path=f.dirs.root.join("mod-2.zip");
        let replace=second.insert_pending_op(&InsertPendingOp{action:QueueAction::Update,forge_mod_id:Some(2),forge_version_id:Some(2),mod_name:"Replacement",metadata:Some(r#"{"version":"2","dependencies":[]}"#),queued_by:None,item_type:"mod",forge_addon_id:None,archive_path:archive_path.to_str(),source:"forge",source_url:None,origin:"web",review_policy:ReviewPolicy::ReviewRequired});
        assert!(replace.is_err());
        second.conn().execute_batch("DROP TRIGGER interrupt_completion").unwrap();
        let p=second.get_mod_by_forge_id(2).unwrap().unwrap(); let d=second.get_mod_by_forge_id(1).unwrap().unwrap();
        assert!(second.get_reverse_dependencies(d.id).unwrap().is_empty());
        second.insert_dependency(p.id,None,Some(1),Some("old unresolved endpoint"),None).unwrap();
        let reopened=Arc::new(Mutex::new(second));
        let ctx=ApplyContext{config:&f.config,dirs:&f.dirs,forge:&f.forge,container_mgr:Some(&mgr),svm:None,db:reopened.clone()};
        let guard=server_transition::acquire(&f.dirs).await.unwrap();
        let result=reconcile_claims(&ctx,guard.clone()).await.unwrap(); assert_eq!(result.applied.len(),1,"{result:?}");
        assert!(reconcile_claims(&ctx,guard).await.unwrap().applied.is_empty());
        let db=reopened.lock(); assert_eq!(db.get_mod_by_forge_id(2).unwrap().unwrap().id,p.id);
        assert_eq!(db.get_mod_request(request).unwrap().unwrap().status,RequestStatus::Installed.as_str());
        assert_eq!(db.get_mod_request(unrelated).unwrap().unwrap().status,RequestStatus::Approved.as_str());
        assert_eq!(db.get_reverse_dependencies(d.id).unwrap().len(),1); assert!(db.list_pending_ops().unwrap().is_empty());
    })
    });
}

#[test]
fn reviewed_queue_recovers_interrupted_dependency_changing_update() {
    inspected(
        "reviewed_queue_recovers_interrupted_dependency_changing_update",
        || {
            tokio::runtime::Runtime::new().unwrap().block_on(async {
            use std::os::unix::fs::MetadataExt;
            use spt_quartermaster::{queue::review::{ApplyContext, reconcile_claims}, server_transition};
            let f = Fixture::new();
            let mgr = spt_quartermaster::container::ContainerManager::new(1).unwrap();
            f.stage(1, QueueAction::Install, 1, serde_json::json!([]));
            f.stage(2, QueueAction::Install, 1, serde_json::json!([{"forge_mod_id":1,"version_id":1}]));
            assert_eq!(f.apply(Some(&mgr), f.digest()).await.unwrap().applied.len(), 2);
            let old = f.db.lock().get_mod_by_forge_id(1).unwrap().unwrap();
            assert_eq!(f.db.lock().get_reverse_dependencies(old.id).unwrap().len(), 1);
            f.stage(3, QueueAction::Install, 7, serde_json::json!([]));
            let row = f.stage(2, QueueAction::Update, 2, serde_json::json!([{"forge_mod_id":3,"version_id":7}]));
            f.db.lock().conn().execute_batch(&format!("CREATE TRIGGER interrupt_update_completion BEFORE UPDATE OF status ON queue_claims WHEN NEW.status='applied' AND NEW.row_id={row} BEGIN SELECT RAISE(ABORT,'fixture interrupted update completion'); END;")).unwrap();
            let report = f.apply(Some(&mgr), f.digest()).await.unwrap();
            assert_eq!(report.applied.len(), 1, "Dnew must finish first");
            assert_eq!(report.uncertain.len(), 1);
            assert_eq!(report.uncertain[0].row_id, row);
            assert!(report.uncertain[0].reason.contains("fixture interrupted update completion"));
            assert_eq!(f.bytes(2), b"version 2");
            let payload = f.dirs.mod_overlay().join("SPT/user/mods/mod-2/payload");
            let identity = |path: &std::path::Path| {
                let m = std::fs::metadata(path).unwrap();
                (m.dev(), m.ino(), m.mtime(), m.mtime_nsec(), m.len())
            };
            let before = identity(&payload);
            let reopened = Database::open(&f.dirs.db_path()).unwrap();
            let parent = reopened.get_mod_by_forge_id(2).unwrap().unwrap();
            let new = reopened.get_mod_by_forge_id(3).unwrap().unwrap();
            assert_eq!((parent.forge_version_id, parent.version.as_str()), (Some(2), "2"));
            assert_eq!(new.forge_version_id, Some(7));
            assert_eq!(reopened.get_reverse_dependencies(old.id).unwrap().len(), 1, "old graph must survive failed completion transaction");
            assert!(reopened.get_reverse_dependencies(new.id).unwrap().is_empty());
            assert_eq!(reopened.list_pending_ops().unwrap().len(), 1);
            reopened.conn().execute_batch("DROP TRIGGER interrupt_update_completion").unwrap();
            // Recovery must use frozen installed evidence, not replay the installer.
            std::fs::remove_file(f.dirs.root.join("mod-2.zip")).unwrap();
            let db = Arc::new(Mutex::new(reopened));
            let ctx = ApplyContext { config:&f.config, dirs:&f.dirs, forge:&f.forge, container_mgr:Some(&mgr), svm:None, db:db.clone() };
            let guard = server_transition::acquire(&f.dirs).await.unwrap();
            let recovered = reconcile_claims(&ctx, guard.clone()).await.unwrap();
            assert_eq!(recovered.applied.len(), 1);
            assert_eq!(recovered.applied[0].row_id, row);
            assert!(reconcile_claims(&ctx, guard).await.unwrap().applied.is_empty());
            assert_eq!(identity(&payload), before, "reconciliation must not reinstall or rewrite the payload");
            assert_eq!(f.bytes(2), b"version 2");
            let db = db.lock();
            assert!(db.list_pending_ops().unwrap().is_empty());
            assert!(db.get_reverse_dependencies(old.id).unwrap().is_empty());
            let edges = db.get_all_dependencies().unwrap().into_iter().filter(|e|e.mod_id==parent.id).collect::<Vec<_>>();
            assert_eq!(edges.len(), 1);
            assert_eq!((edges[0].depends_on_mod_id, edges[0].depends_on_forge_id), (Some(new.id), Some(3)));
            assert_eq!(db.conn().query_row::<i64,_,_>("SELECT count(*) FROM queue_claims WHERE row_id=?1 AND status='applied'", [row], |r|r.get(0)).unwrap(), 1);
            assert_eq!(db.get_mod_by_forge_id(2).unwrap().unwrap().forge_version_id, Some(2));
        });
        },
    );
}

#[test]
fn reviewed_queue_interrupted_unproven_stays_claimed() {
    inspected("reviewed_queue_interrupted_unproven_stays_claimed", || {
        tokio::runtime::Runtime::new().unwrap().block_on(async {
        use spt_quartermaster::{queue::review::{ApplyContext,reconcile_claims},server_transition};
        for mode in ["bytes", "missing", "manifest", "target"] {
            let f=Fixture::new(); let mgr=spt_quartermaster::container::ContainerManager::new(1).unwrap();
            let row=f.stage(2,QueueAction::Install,1,serde_json::json!([]));
            f.db.lock().conn().execute_batch("CREATE TRIGGER interrupt_completion BEFORE UPDATE OF status ON queue_claims WHEN NEW.status='applied' BEGIN SELECT RAISE(ABORT,'fixture interruption'); END;").unwrap();
            assert_eq!(f.apply(Some(&mgr),f.digest()).await.unwrap().uncertain.len(),1);
            f.db.lock().conn().execute_batch("DROP TRIGGER interrupt_completion").unwrap();
            let path=f.dirs.mod_overlay().join("SPT/user/mods/mod-2/payload");
            match mode {
                "missing" => std::fs::remove_file(&path).unwrap(),
                "manifest" => {f.db.lock().conn().execute("UPDATE queue_claims SET evidence=NULL WHERE row_id=?1",[row]).unwrap();},
                "target" => {f.db.lock().conn().execute("UPDATE installed_mods SET forge_version_id=99 WHERE forge_mod_id=2",[]).unwrap();},
                _ => std::fs::write(&path,b"corrupted").unwrap(),
            }
            let db=Arc::new(Mutex::new(Database::open(&f.dirs.db_path()).unwrap()));
            let ctx=ApplyContext{config:&f.config,dirs:&f.dirs,forge:&f.forge,container_mgr:Some(&mgr),svm:None,db:db.clone()};
            let guard=server_transition::acquire(&f.dirs).await.unwrap();
            for _ in 0..2 {let result=reconcile_claims(&ctx,guard.clone()).await.unwrap(); assert_eq!(result.uncertain.len(),1); assert!(result.applied.is_empty());}
            assert!(db.lock().delete_pending_op(row).is_err());
            match mode { "missing"=>assert!(!path.exists()), "bytes"=>assert_eq!(std::fs::read(path).unwrap(),b"corrupted"), _=>assert_eq!(std::fs::read(path).unwrap(),b"version 1") }
        }
    })
    });
}

#[test]
fn reviewed_queue_partial_failure() {
    inspected("reviewed_queue_partial_failure", || {
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            let f = Fixture::new();
            let mgr = spt_quartermaster::container::ContainerManager::new(1).unwrap();
            let bad = f.dirs.root.join("bad.zip");
            std::fs::write(&bad, b"not an archive").unwrap();
            f.db.lock()
                .insert_pending_op(&InsertPendingOp {
                    action: QueueAction::Install,
                    forge_mod_id: Some(1),
                    forge_version_id: Some(1),
                    mod_name: "Bad",
                    metadata: Some(r#"{"version":"1","dependencies":[]}"#),
                    queued_by: None,
                    item_type: "mod",
                    forge_addon_id: None,
                    archive_path: bad.to_str(),
                    source: "forge",
                    source_url: None,
                    origin: "web",
                    review_policy: ReviewPolicy::ReviewRequired,
                })
                .unwrap();
            f.stage(
                2,
                QueueAction::Install,
                1,
                serde_json::json!([{ "forge_mod_id":1,"version_id":1 }]),
            );
            f.stage(
                3,
                QueueAction::Install,
                1,
                serde_json::json!([{ "forge_mod_id":2,"version_id":1 }]),
            );
            f.stage(4, QueueAction::Install, 1, serde_json::json!([]));
            let result = f.apply(Some(&mgr), f.digest()).await.unwrap();
            assert_eq!(
                (
                    result.applied.len(),
                    result.failed.len(),
                    result.blocked.len(),
                    result.uncertain.len()
                ),
                (1, 1, 2, 0),
                "{result:?}"
            );
            assert_eq!(f.bytes(4), b"version 1");
            assert!(f.db.lock().get_mod_by_forge_id(2).unwrap().is_none());
        })
    });
}

#[test]
fn workbench_mixed_fix1_new_pin_conflict_preserves_old_graph() {
    inspected(
        "workbench_mixed_fix1_new_pin_conflict_preserves_old_graph",
        || {
            tokio::runtime::Runtime::new().unwrap().block_on(async {
                let mgr = spt_quartermaster::container::ContainerManager::new(1).unwrap();
                let f = Fixture::new();
                f.stage(1, QueueAction::Install, 1, serde_json::json!([]));
                assert_eq!(
                    f.apply(Some(&mgr), f.digest()).await.unwrap().applied.len(),
                    1
                );
                let parent = f.stage(
                    2,
                    QueueAction::Install,
                    1,
                    serde_json::json!([{"forge_mod_id":1,"version_id":1}]),
                );
                let rows = f.db.lock().list_pending_ops().unwrap();
                let bytes = std::fs::read(rows[0].archive_path.as_ref().unwrap()).unwrap();
                assert!(f
                    .try_stage(1, QueueAction::Update, 2, serde_json::json!([]))
                    .is_err());
                assert_eq!(
                    format!("{:?}", f.db.lock().list_pending_ops().unwrap()),
                    format!("{rows:?}")
                );
                assert_eq!(
                    std::fs::read(rows[0].archive_path.as_ref().unwrap()).unwrap(),
                    bytes
                );
                let batch = review(&f.db.lock(), ReviewScope::Protected).unwrap();
                assert!(batch
                    .items
                    .iter()
                    .any(|i| i.row_id == parent && i.blocked_reason.is_none()));
                assert_eq!(
                    f.apply(Some(&mgr), batch.digest)
                        .await
                        .unwrap()
                        .applied
                        .len(),
                    1
                );
                assert_eq!(
                    f.db.lock().get_mod_by_forge_id(1).unwrap().unwrap().version,
                    "1"
                );
                assert!(f.db.lock().get_mod_by_forge_id(2).unwrap().is_some());
            })
        },
    );
}

#[test]
fn reviewed_queue_pending_prerequisite_overrides_installed_pin() {
    inspected(
        "reviewed_queue_pending_prerequisite_overrides_installed_pin",
        || {
            tokio::runtime::Runtime::new().unwrap().block_on(async {
        let mgr=spt_quartermaster::container::ContainerManager::new(1).unwrap();
        for target in [1,2] {
            let (f,parent,dependency)=if target==1 {
                let f=Fixture::new(); f.stage(1,QueueAction::Install,1,serde_json::json!([]));
                assert_eq!(f.apply(Some(&mgr),f.digest()).await.unwrap().applied.len(),1);
                let parent=f.stage(2,QueueAction::Install,1,serde_json::json!([{ "forge_mod_id":1,"version_id":1 }]));
                let dependency=f.stage(1,QueueAction::Update,target,serde_json::json!([]));
                (f,parent,dependency)
            } else {
                let f=Fixture::new_with_legacy_conflict(true);
                assert_eq!(f.db.lock().conn().pragma_query_value(None,"user_version",|r|r.get::<_,i32>(0)).unwrap(),34);
                (f,2,3)
            };
            let batch=review(&f.db.lock(),ReviewScope::Protected).unwrap();
            if target==1 {
                let eligible:Vec<_>=batch.items.iter().filter(|i|i.blocked_reason.is_none()).map(|i|i.row_id).collect();
                assert_eq!(eligible,vec![dependency,parent],"queued prerequisite must precede parent even when its version is installed");
                assert_eq!(f.apply(Some(&mgr),batch.digest).await.unwrap().applied.len(),2);
            } else {
                assert!(batch.items.iter().find(|i|i.row_id==parent).unwrap().blocked_reason.is_some(),"scheduled conflicting target cannot satisfy an installed pin");
                let result=f.apply(Some(&mgr),batch.digest).await.unwrap(); assert_eq!((result.applied.len(),result.blocked.len()),(1,1));
                assert!(f.db.lock().get_mod_by_forge_id(2).unwrap().is_none());
            }
        }
    })
        },
    );
}

#[test]
fn reviewed_queue_batch_verification_failure_writes_nothing() {
    inspected(
        "reviewed_queue_batch_verification_failure_writes_nothing",
        || {
            tokio::runtime::Runtime::new().unwrap().block_on(async {
                let f = Fixture::new();
                let mgr = spt_quartermaster::container::ContainerManager::new(1).unwrap();
                f.stage(1, QueueAction::Install, 1, serde_json::json!([]));
                f.stage(2, QueueAction::Install, 1, serde_json::json!([]));
                let digest = f.digest();
                let path = f.dirs.root.join("mod-2.zip");
                let mut bytes = std::fs::read(&path).unwrap();
                bytes[0] ^= 1;
                std::fs::write(path, bytes).unwrap();
                let result = f.apply(Some(&mgr), digest).await.unwrap();
                assert_eq!(result.failed.len(), 2);
                assert!(result.applied.is_empty());
                let db = f.db.lock();
                assert!(db.get_mod_by_forge_id(1).unwrap().is_none());
                assert!(db.get_mod_by_forge_id(2).unwrap().is_none());
                assert!(!f
                    .dirs
                    .mod_overlay()
                    .join("SPT/user/mods/mod-1/payload")
                    .exists());
            })
        },
    );
}

#[tokio::test]
async fn reviewed_queue_empty_or_fully_blocked_never_claimed() {
    let f = Fixture::new();
    assert!(f
        .apply(None, f.digest())
        .await
        .unwrap_err()
        .to_string()
        .contains("no executable"));
    f.db.lock()
        .insert_pending_op(&InsertPendingOp {
            action: QueueAction::Remove,
            forge_mod_id: Some(1),
            forge_version_id: None,
            mod_name: "Blocked",
            metadata: None,
            queued_by: None,
            item_type: "mod",
            forge_addon_id: None,
            archive_path: None,
            source: "forge",
            source_url: None,
            origin: "web",
            review_policy: ReviewPolicy::ReviewRequired,
        })
        .unwrap();
    assert!(f
        .apply(None, f.digest())
        .await
        .unwrap_err()
        .to_string()
        .contains("no executable"));
    let count: i64 =
        f.db.lock()
            .conn()
            .query_row("SELECT count(*) FROM queue_attempts", [], |r| r.get(0))
            .unwrap();
    assert_eq!(count, 0);
}

#[test]
fn reviewed_queue_consumes_verified_private_snapshot() {
    inspected("reviewed_queue_consumes_verified_private_snapshot", || {
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            let f = Fixture::new();
            let mgr = spt_quartermaster::container::ContainerManager::new(1).unwrap();
            f.stage(1, QueueAction::Install, 1, serde_json::json!([]));
            let digest = f.digest();
            let source = f.dirs.root.join("mod-1.zip");
            let marker =
                std::path::PathBuf::from(std::env::var_os("QUMA_REVIEW_FIXTURE_DIR").unwrap())
                    .join("replace-source");
            std::fs::write(marker, source.to_str().unwrap()).unwrap();
            assert_eq!(f.apply(Some(&mgr), digest).await.unwrap().applied.len(), 1);
            assert_eq!(
                f.bytes(1),
                b"version 1",
                "ops must consume the verified snapshot, not reopen producer path"
            );
            assert_eq!(
                std::fs::read(source).unwrap(),
                b"replacement producer bytes",
                "completion must not unlink a replaced producer path"
            );
        })
    });
}

#[test]
fn reviewed_queue_double_submission_two_connections() {
    inspected("reviewed_queue_double_submission_two_connections", || {
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            use spt_quartermaster::{
                queue::review::{apply_selection, ApplyContext, ApplySelection},
                server_transition,
            };
            let f = Fixture::new();
            let mgr = spt_quartermaster::container::ContainerManager::new(1).unwrap();
            f.stage(1, QueueAction::Install, 1, serde_json::json!([]));
            let second = Arc::new(Mutex::new(Database::open(&f.dirs.db_path()).unwrap()));
            let first = ApplyContext {
                config: &f.config,
                dirs: &f.dirs,
                forge: &f.forge,
                container_mgr: Some(&mgr),
                svm: None,
                db: f.db.clone(),
            };
            let second = ApplyContext {
                config: &f.config,
                dirs: &f.dirs,
                forge: &f.forge,
                container_mgr: Some(&mgr),
                svm: None,
                db: second,
            };
            let digest = f.digest();
            let guard = server_transition::acquire(&f.dirs).await.unwrap();
            let (a, b) = tokio::join!(
                apply_selection(
                    &first,
                    guard.clone(),
                    ApplySelection::Confirmed {
                        scope: ReviewScope::Protected,
                        digest: digest.clone()
                    }
                ),
                apply_selection(
                    &second,
                    guard,
                    ApplySelection::Confirmed {
                        scope: ReviewScope::Protected,
                        digest
                    }
                )
            );
            assert_eq!(a.is_err() as usize + b.is_err() as usize, 1);
            assert_eq!(
                a.into_iter()
                    .chain(b)
                    .map(|r| r.applied.len())
                    .sum::<usize>(),
                1
            );
            assert_eq!(f.bytes(1), b"version 1");
            let count: i64 =
                f.db.lock()
                    .conn()
                    .query_row("SELECT count(*) FROM queue_attempts", [], |r| r.get(0))
                    .unwrap();
            assert_eq!(count, 1);
        })
    });
}

#[test]
fn reviewed_queue_fresh_review_after_safe_failure() {
    inspected("reviewed_queue_fresh_review_after_safe_failure", || {
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            let mut f = Fixture::new();
            let mgr = spt_quartermaster::container::ContainerManager::new(1).unwrap();
            f.config.server_container = Some("unknown".into());
            f.stage(1, QueueAction::Install, 1, serde_json::json!([]));
            let old = f.digest();
            assert!(f.apply(Some(&mgr), old.clone()).await.is_err());
            f.config.server_container = Some("stopped".into());
            assert_ne!(f.digest(), old);
            assert!(f.apply(Some(&mgr), old).await.is_err());
            assert_eq!(
                f.apply(Some(&mgr), f.digest()).await.unwrap().applied.len(),
                1
            );
            assert_eq!(f.bytes(1), b"version 1");
        })
    });
}

#[test]
fn reviewed_queue_unsupported_actions_preview() {
    let f = Fixture::new();
    let path = archive(&f.dirs.root, "unsupported", b"payload");
    f.db.lock()
        .insert_pending_op(&InsertPendingOp {
            action: QueueAction::Install,
            forge_mod_id: Some(9),
            forge_version_id: Some(1),
            mod_name: "URL",
            metadata: Some(r#"{"version":"1","dependencies":[]}"#),
            queued_by: None,
            item_type: "mod",
            forge_addon_id: None,
            archive_path: path.to_str(),
            source: "url",
            source_url: Some("https://example.invalid/a"),
            origin: "web",
            review_policy: ReviewPolicy::ReviewRequired,
        })
        .unwrap();
    let batch = review(&f.db.lock(), ReviewScope::Protected).unwrap();
    assert!(batch.items[0]
        .blocked_reason
        .as_deref()
        .is_some_and(|s| s.contains("unsupported")));
}
