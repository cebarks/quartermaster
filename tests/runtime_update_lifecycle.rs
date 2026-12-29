mod common;
#[path = "common/queue_inspection.rs"]
mod queue_inspection;
use spt_quartermaster::{config::Config, db::Database, dirs::QumaDirs, ops};
use std::io::{Read, Write};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};

async fn install_mod(req: &ops::InstallRequest<'_>) -> anyhow::Result<i64> {
    let guard = spt_quartermaster::server_transition::acquire(req.dirs).await?;
    let prepared = spt_quartermaster::server_transition::prepare_update(
        guard, req.config, req.dirs, None, None,
    )
    .await?;
    ops::install_mod_from_archive_prepared(&prepared, req)
}

async fn install_addon(req: &ops::InstallAddonRequest<'_>) -> anyhow::Result<i64> {
    let guard = spt_quartermaster::server_transition::acquire(req.dirs).await?;
    let prepared = spt_quartermaster::server_transition::prepare_update(
        guard, req.config, req.dirs, None, None,
    )
    .await?;
    ops::install_addon_from_archive_prepared(&prepared, req)
}

#[tokio::test]
async fn runtime_recovery_completes_disabled_addon_for_both_layouts() {
    use spt_quartermaster::server_transition;
    for layout in ["SPT", "SPT_Runtime"] {
        let root = tempfile::tempdir().unwrap();
        let dirs = QumaDirs::from_root(root.path().into());
        std::fs::create_dir_all(dirs.spt_server.join(layout)).unwrap();
        std::fs::write(dirs.spt_server.join(layout).join("SPT.Server.exe"), b"").unwrap();
        let db = Database::open_in_memory().unwrap();
        let parent = db
            .insert_mod(Some(100), Some(1), "Parent", None, "1", "forge", None, None)
            .unwrap();
        let addon = db
            .insert_addon(200, parent, 1, "Addon", None, "1", None)
            .unwrap();
        db.set_addon_disabled(addon, true).unwrap();
        let path = format!("{layout}/user/mods/Addon/new.json");
        let target = dirs.disabled_dir().join(&path);
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        std::fs::write(&target, b"new").unwrap();
        let hash = spt_quartermaster::spt::mods::compute_hash_public(b"new");
        let files = serde_json::to_string(&vec![spt_quartermaster::spt::mods::ExtractedFile {
            path: path.clone(),
            hash: hash.clone(),
            size: 3,
        }])
        .unwrap();
        db.insert_pending_addon_update(addon, 2, "2", &files, "[]", 200)
            .unwrap();
        let marker = db.list_pending_updates().unwrap().remove(0);
        assert_eq!(marker.target_constraint_known, Some(1));
        assert_eq!(marker.target_mod_version_constraint, None);
        let config = Config {
            server_host: Some("127.0.0.1".into()),
            server_port: Some(1),
            ..Config::default()
        };
        let guard = server_transition::acquire(&dirs).await.unwrap();
        let prepared = server_transition::prepare_update(guard, &config, &dirs, None, None)
            .await
            .unwrap();
        ops::recover_pending_updates(&prepared, &db, &dirs).unwrap();
        assert!(db.list_pending_updates().unwrap().is_empty());
        let record = db.get_addon(addon).unwrap().unwrap();
        assert_eq!(record.version, "2");
        assert!(record.disabled);
        let files = db.get_files_for_addon(addon).unwrap();
        assert_eq!(files[0].file_path, path);
        assert_eq!(files[0].file_hash.as_deref(), Some(hash.as_str()));
        assert_eq!(std::fs::read(target).unwrap(), b"new");
        assert!(!dirs.mod_overlay().join(path).exists());
    }
}

#[tokio::test]
async fn runtime_recovery_refuses_unknown_pre_026_addon_constraint_evidence() {
    use spt_quartermaster::server_transition;
    let root = tempfile::tempdir().unwrap();
    let dirs = QumaDirs::from_root(root.path().into());
    std::fs::create_dir_all(dirs.spt_server.join("SPT")).unwrap();
    std::fs::write(dirs.spt_server.join("SPT/SPT.Server.exe"), b"").unwrap();
    let db = Database::open_in_memory().unwrap();
    let parent = db
        .insert_mod(Some(100), Some(1), "Parent", None, "1", "forge", None, None)
        .unwrap();
    let addon = db
        .insert_addon(200, parent, 1, "Addon", None, "1", Some("~1"))
        .unwrap();
    let path = "SPT/user/mods/Addon/new.json";
    let target = dirs.mod_overlay().join(path);
    std::fs::create_dir_all(target.parent().unwrap()).unwrap();
    std::fs::write(&target, b"new").unwrap();
    let hash = spt_quartermaster::spt::mods::compute_hash_public(b"new");
    let files = serde_json::to_string(&[spt_quartermaster::spt::mods::ExtractedFile {
        path: path.into(),
        hash,
        size: 3,
    }])
    .unwrap();
    db.insert_pending_addon_update(addon, 2, "2", &files, "[]", 200)
        .unwrap();
    // This is the exact NULL state produced when migration 026 upgrades a pre-026 marker.
    db.conn().execute(
        "UPDATE pending_updates SET target_constraint_known = NULL, target_mod_version_constraint = NULL",
        [],
    ).unwrap();
    let config = Config {
        server_port: Some(1),
        ..Config::default()
    };
    let guard = server_transition::acquire(&dirs).await.unwrap();
    let prepared = server_transition::prepare_update(guard, &config, &dirs, None, None)
        .await
        .unwrap();
    let error = ops::recover_pending_updates(&prepared, &db, &dirs).unwrap_err();
    assert!(error.to_string().contains("no target constraint evidence"));
    assert_eq!(db.list_pending_updates().unwrap().len(), 1);
    assert_eq!(db.get_addon(addon).unwrap().unwrap().version, "1");
    assert_eq!(
        db.get_addon(addon)
            .unwrap()
            .unwrap()
            .mod_version_constraint
            .as_deref(),
        Some("~1")
    );
    assert!(db.get_files_for_addon(addon).unwrap().is_empty());
    assert_eq!(std::fs::read(target).unwrap(), b"new");
}

#[tokio::test]
async fn runtime_recovery_rejects_foreign_preparation_before_marker_repair() {
    use spt_quartermaster::server_transition;
    let owner = tempfile::tempdir().unwrap();
    let other = tempfile::tempdir().unwrap();
    let owner_dirs = QumaDirs::from_root(owner.path().into());
    let other_dirs = QumaDirs::from_root(other.path().into());
    let db = Database::open_in_memory().unwrap();
    db.insert_pending_update(999, 2, "2", "[]", "[]").unwrap();
    let config = Config {
        server_host: Some("127.0.0.1".into()),
        server_port: Some(1),
        ..Config::default()
    };
    let guard = server_transition::acquire(&owner_dirs).await.unwrap();
    let prepared = server_transition::prepare_update(guard, &config, &owner_dirs, None, None)
        .await
        .unwrap();
    assert!(ops::recover_pending_updates(&prepared, &db, &other_dirs).is_err());
    assert_eq!(db.list_pending_updates().unwrap().len(), 1);
}

#[tokio::test]
async fn runtime_prepared_addon_disable_enable_and_remove_use_real_stopped_authority() {
    use spt_quartermaster::server_transition;

    let root = tempfile::tempdir().unwrap();
    let dirs = QumaDirs::from_root(root.path().into());
    std::fs::create_dir_all(dirs.spt_server.join("SPT/user/mods")).unwrap();
    std::fs::write(dirs.spt_server.join("SPT/SPT.Server.exe"), b"").unwrap();
    let mut config = Config {
        server_host: Some("127.0.0.1".into()),
        server_port: Some(1),
        ..Config::default()
    };
    config.backup.auto_backup = false;
    let db = Database::open_in_memory().unwrap();
    let parent_archive = archive(b"parent");
    let parent = install_mod(&ops::InstallRequest {
        db: &db,
        dirs: &dirs,
        config: &config,
        forge_mod_id: Some(100),
        version_id: Some(200),
        name: "Parent",
        slug: None,
        version: "1",
        archive_path: parent_archive.path(),
        source: ops::ModSource::Forge,
        source_url: None,
        guid: None,
    })
    .await
    .unwrap();
    let addon_archive = archive_at("SPT/user/mods/Addon/addon.json", b"addon payload");
    let addon = install_addon(&ops::InstallAddonRequest {
        db: &db,
        dirs: &dirs,
        config: &config,
        forge_addon_id: Some(300),
        parent_mod_id: parent,
        version_id: Some(301),
        name: "Addon",
        slug: None,
        version: "1",
        mod_version_constraint: None,
        archive_path: addon_archive.path(),
        source: ops::ModSource::Forge,
        source_url: None,
    })
    .await
    .unwrap();
    let relative = "SPT/user/mods/Addon/addon.json";
    let enabled = dirs.mod_overlay().join(relative);
    let disabled = dirs.disabled_dir().join(relative);

    let guard = server_transition::acquire(&dirs).await.unwrap();
    let prepared = server_transition::prepare_update(guard, &config, &dirs, None, None)
        .await
        .unwrap();
    ops::disable_addon(&prepared, &db, &dirs, &config, addon).unwrap();
    assert!(db.get_addon(addon).unwrap().unwrap().disabled);
    assert!(!enabled.exists());
    assert_eq!(std::fs::read(&disabled).unwrap(), b"addon payload");

    ops::enable_addon(&prepared, &db, &dirs, &config, addon).unwrap();
    assert!(!db.get_addon(addon).unwrap().unwrap().disabled);
    assert_eq!(std::fs::read(&enabled).unwrap(), b"addon payload");
    assert!(!disabled.exists());

    ops::remove_addon_by_id(&prepared, &db, &dirs, &config, addon).unwrap();
    assert!(db.get_addon(addon).unwrap().is_none());
    assert!(!enabled.exists());
    assert!(!disabled.exists());
}

#[test]
#[ignore = "requires disposable local FUSE mount permissions, fuse-overlayfs and fusermount3"]
fn runtime_update_real_fuse() {
    if std::env::var_os("QUMA_DISPOSABLE_FUSE_CHILD").is_some() {
        real_fuse_child();
        return;
    }
    spt_quartermaster::overlay::check_prerequisites().expect("FUSE prerequisite blocker");
    let socket_dir = tempfile::tempdir().unwrap();
    let socket = socket_dir.path().join("podman.sock");
    let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    let stopped = Arc::new(AtomicBool::new(false));
    let stop = stopped.clone();
    let inspected = Arc::new(AtomicBool::new(false));
    let started = Arc::new(AtomicBool::new(false));
    let inspect_event = inspected.clone();
    let start_event = started.clone();
    let server = std::thread::spawn(move || {
        let mut late_inspections = 0;
        while let Ok((mut stream, _)) = listener.accept() {
            if stop.load(Ordering::SeqCst) {
                break;
            }
            stream
                .set_read_timeout(Some(std::time::Duration::from_secs(5)))
                .unwrap();
            let mut request = [0; 8192];
            let size = stream.read(&mut request).unwrap();
            let request = String::from_utf8_lossy(&request[..size]);
            let (status, body) = if request.contains("/json ") {
                inspect_event.store(true, Ordering::SeqCst);
                if request.contains("inspection-error") {
                    (
                        "500 Internal Server Error",
                        r#"{"message":"injected inspection failure"}"#,
                    )
                } else if request.contains("unknown-state") {
                    ("200 OK", r#"{"State":{}}"#)
                } else if request.contains("running-server") {
                    ("200 OK", r#"{"State":{"Status":"running","Running":true}}"#)
                } else if request.contains("late-server") {
                    late_inspections += 1;
                    if late_inspections == 1 {
                        ("200 OK", r#"{"State":{"Status":"exited","Running":false}}"#)
                    } else {
                        ("200 OK", r#"{"State":{"Status":"running","Running":true}}"#)
                    }
                } else {
                    ("200 OK", r#"{"State":{"Status":"exited","Running":false}}"#)
                }
            } else if request.contains("/start ") {
                start_event.store(true, Ordering::SeqCst);
                ("204 No Content", "")
            } else {
                panic!("unexpected disposable Podman request: {request}");
            };
            write!(stream, "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
        }
    });
    let result = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "runtime_update_real_fuse",
            "--ignored",
            "--nocapture",
        ])
        .env("QUMA_DISPOSABLE_FUSE_CHILD", "1")
        .env("DOCKER_HOST", format!("unix://{}", socket.display()))
        .status()
        .unwrap();
    stopped.store(true, Ordering::SeqCst);
    let _ = std::os::unix::net::UnixStream::connect(&socket);
    server.join().unwrap();
    assert!(
        result.success(),
        "disposable FUSE child failed; see explicit prerequisite/mount error above"
    );
    assert!(inspected.load(Ordering::SeqCst));
    assert!(started.load(Ordering::SeqCst));
}

fn real_fuse_child() {
    use spt_quartermaster::{container::ContainerManager, server_transition};
    struct Unmount(spt_quartermaster::overlay::OverlayMount);
    impl Drop for Unmount {
        fn drop(&mut self) {
            let _ = self.0.unmount();
        }
    }
    let root = tempfile::tempdir().unwrap();
    let dirs = QumaDirs::from_root(root.path().into());
    std::fs::create_dir_all(dirs.spt_server.join("SPT")).unwrap();
    std::fs::write(dirs.spt_server.join("SPT/SPT.Server.exe"), b"").unwrap();
    let db = Database::open_in_memory().unwrap();
    let old = archive(b"old");
    let id = tokio::runtime::Runtime::new()
        .unwrap()
        .block_on(install_mod(&ops::InstallRequest {
            db: &db,
            dirs: &dirs,
            config: &Config::default(),
            forge_mod_id: Some(100),
            version_id: Some(200),
            name: "TestMod",
            slug: None,
            version: "1",
            archive_path: old.path(),
            source: ops::ModSource::Forge,
            source_url: None,
            guid: None,
        }))
        .unwrap();
    let overlay = dirs.spt_overlay();
    let _teardown = Unmount(overlay.clone());
    overlay
        .mount()
        .expect("FUSE prerequisite blocker: disposable mount failed");
    let path = "SPT/user/mods/TestMod/package.json";
    assert_eq!(
        std::fs::read(dirs.spt_runtime().join(path)).unwrap(),
        b"old"
    );
    let config = Config {
        server_container: Some("quma-disposable-fuse-test".into()),
        ..Config::default()
    };
    let mgr = ContainerManager::new(5).unwrap();
    let new = archive(b"new");
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        for container in [
            "inspection-error",
            "unknown-state",
            "running-server",
            "late-server",
        ] {
            let candidate = Config {
                server_container: Some(container.into()),
                queue_changes: true,
                ..Config::default()
            };
            if container == "running-server" {
                assert!(
                    spt_quartermaster::queue::should_queue(&candidate, false, &dirs, Some(&mgr))
                        .await
                        .unwrap(),
                    "running-server queue admission remains enabled"
                );
                assert!(!spt_quartermaster::queue::should_queue(
                    &candidate,
                    true,
                    &dirs,
                    Some(&mgr)
                )
                .await
                .unwrap());
            }
            if container == "late-server" {
                assert!(!spt_quartermaster::queue::should_queue(
                    &candidate,
                    false,
                    &dirs,
                    Some(&mgr)
                )
                .await
                .unwrap());
            }
            let guard = server_transition::acquire(&dirs).await.unwrap();
            assert!(
                server_transition::prepare_update(guard, &candidate, &dirs, Some(&mgr), None)
                    .await
                    .is_err()
            );
            assert!(
                overlay.is_mounted().unwrap(),
                "failed inspection/running state must not unmount"
            );
            assert_eq!(
                std::fs::read(dirs.spt_runtime().join(path)).unwrap(),
                b"old"
            );
            assert_eq!(db.get_mod(id).unwrap().unwrap().version, "1");
            assert!(db.list_pending_updates().unwrap().is_empty());
            assert!(db.list_all_backups().unwrap().is_empty());
        }
        let unmanaged = Config {
            server_port: Some(1),
            ..Config::default()
        };
        let guard = server_transition::acquire(&dirs).await.unwrap();
        assert!(
            server_transition::prepare_update(guard, &unmanaged, &dirs, None, None)
                .await
                .is_err(),
            "failed HTTP ping must never authorize automatic unmount"
        );
        assert!(overlay.is_mounted().unwrap());
        assert_eq!(
            std::fs::read(dirs.spt_runtime().join(path)).unwrap(),
            b"old"
        );
        let guard = server_transition::acquire(&dirs).await.unwrap();
        let prepared = server_transition::prepare_update(guard, &config, &dirs, Some(&mgr), None)
            .await
            .unwrap();
        assert!(
            !overlay.is_mounted().unwrap(),
            "runtime must be unmounted before replacement"
        );
        let contender = spt_quartermaster::cli::common::CliContext {
            dirs: dirs.clone(),
            config: config.clone(),
            db: Database::open_in_memory().unwrap(),
            spt_info: spt_quartermaster::spt::detect::SptInfo {
                root: dirs.spt_server.clone(),
                spt_version: "3.10.0".into(),
                tarkov_version: "test".into(),
            },
            forge: spt_quartermaster::forge::client::ForgeClient::with_base_url(
                "http://127.0.0.1:1".into(),
            )
            .unwrap(),
            container_mgr: Some(ContainerManager::new(5).unwrap()),
        };
        let late_start = spt_quartermaster::cli::server::run(
            &spt_quartermaster::cli::ServerAction::Start { timeout: 0 },
            &contender,
        )
        .await;
        assert!(format!("{:#}", late_start.unwrap_err()).contains("busy"));
        assert!(
            !overlay.is_mounted().unwrap(),
            "late Start must not mount during update"
        );
        ops::update_mod_from_archive(
            &prepared,
            &db,
            &dirs,
            &config,
            id,
            Some(201),
            "2",
            new.path(),
            None,
        )
        .unwrap();
        assert!(!overlay.is_mounted().unwrap());
        server_transition::start_prepared(
            prepared,
            &dirs,
            &mgr,
            config.server_container.as_deref().unwrap(),
        )
        .await
        .unwrap();
    });
    let lower = std::fs::read(dirs.mod_overlay().join(path)).unwrap();
    let runtime = std::fs::read(dirs.spt_runtime().join(path)).unwrap();
    assert_eq!(runtime, b"new");
    assert_eq!(runtime, lower);
    let tracked = db.get_files_for_mod(id).unwrap();
    assert_eq!(
        tracked[0].file_hash.as_deref(),
        Some(
            spt_quartermaster::spt::mods::compute_file_hash(&dirs.mod_overlay().join(path))
                .unwrap()
                .as_str()
        )
    );
    overlay.unmount().expect("disposable FUSE teardown failed");
    assert!(!overlay.is_mounted().unwrap());

    // Crash-recovery regression: warm a partial new file in a real mount, then
    // require stopped-state unmount before recovery removes the partial copy.
    let partial = "SPT/user/mods/TestMod/partial.json";
    std::fs::write(dirs.mod_overlay().join(partial), b"partial").unwrap();
    let files = vec![
        spt_quartermaster::spt::mods::ExtractedFile {
            path: partial.into(),
            hash: spt_quartermaster::spt::mods::compute_hash_public(b"partial"),
            size: 7,
        },
        spt_quartermaster::spt::mods::ExtractedFile {
            path: "SPT/user/mods/TestMod/missing.json".into(),
            hash: spt_quartermaster::spt::mods::compute_hash_public(b"missing"),
            size: 7,
        },
    ];
    db.insert_pending_update(
        id,
        202,
        "3",
        &serde_json::to_string(&files).unwrap(),
        &serde_json::to_string(&vec![path]).unwrap(),
    )
    .unwrap();
    overlay.mount().unwrap();
    assert_eq!(
        std::fs::read(dirs.spt_runtime().join(partial)).unwrap(),
        b"partial"
    );
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        let guard = server_transition::acquire(&dirs).await.unwrap();
        let prepared = server_transition::prepare_update(guard, &config, &dirs, Some(&mgr), None)
            .await
            .unwrap();
        assert!(!overlay.is_mounted().unwrap());
        ops::recover_pending_updates(&prepared, &db, &dirs).unwrap();
        assert!(!dirs.mod_overlay().join(partial).exists());
        assert!(db.list_pending_updates().unwrap().is_empty());
        assert_eq!(db.get_mod(id).unwrap().unwrap().version, "2");
        server_transition::start_prepared(
            prepared,
            &dirs,
            &mgr,
            config.server_container.as_deref().unwrap(),
        )
        .await
        .unwrap();
    });
    assert!(!dirs.spt_runtime().join(partial).exists());
    assert_eq!(
        std::fs::read(dirs.spt_runtime().join(path)).unwrap(),
        b"new"
    );
    overlay.unmount().expect("recovery FUSE teardown failed");
}

fn archive(bytes: &[u8]) -> tempfile::NamedTempFile {
    archive_at("SPT/user/mods/TestMod/package.json", bytes)
}

fn archive_at(path: &str, bytes: &[u8]) -> tempfile::NamedTempFile {
    let file = tempfile::NamedTempFile::new().unwrap();
    let mut zip = zip::ZipWriter::new(file.reopen().unwrap());
    zip.start_file(path, zip::write::SimpleFileOptions::default())
        .unwrap();
    zip.write_all(bytes).unwrap();
    zip.finish().unwrap();
    file
}

#[tokio::test]
async fn runtime_update_layouts_disabled_mod_and_addon_targets() {
    use spt_quartermaster::server_transition;
    for nested in [false, true] {
        for runtime in ["SPT", "SPT_Runtime"] {
            for disabled in [false, true] {
                let root = tempfile::tempdir().unwrap();
                let dirs = if nested {
                    QumaDirs::from_root(root.path().into())
                } else {
                    QumaDirs::from_legacy(root.path().into())
                };
                std::fs::create_dir_all(dirs.spt_server.join(runtime)).unwrap();
                std::fs::write(dirs.spt_server.join(runtime).join("SPT.Server.exe"), b"").unwrap();
                let config = Config {
                    server_port: Some(1),
                    ..Config::default()
                };
                let db = Database::open_in_memory().unwrap();
                let old = archive(b"old");
                let parent = install_mod(&ops::InstallRequest {
                    db: &db,
                    dirs: &dirs,
                    config: &config,
                    forge_mod_id: Some(100),
                    version_id: Some(200),
                    name: "TestMod",
                    slug: None,
                    version: "1",
                    archive_path: old.path(),
                    source: ops::ModSource::Forge,
                    source_url: None,
                    guid: None,
                })
                .await
                .unwrap();
                let old_addon = archive_at("SPT/user/mods/Addon/package.json", b"old-addon");
                let addon = install_addon(&ops::InstallAddonRequest {
                    db: &db,
                    dirs: &dirs,
                    config: &config,
                    forge_addon_id: Some(500),
                    parent_mod_id: parent,
                    version_id: Some(501),
                    name: "Addon",
                    slug: None,
                    version: "1",
                    mod_version_constraint: None,
                    archive_path: old_addon.path(),
                    source: ops::ModSource::Forge,
                    source_url: None,
                })
                .await
                .unwrap();
                let guard = server_transition::acquire(&dirs).await.unwrap();
                let prepared = server_transition::prepare_update(guard, &config, &dirs, None, None)
                    .await
                    .unwrap();
                if disabled {
                    ops::disable_addon(&prepared, &db, &dirs, &config, addon).unwrap();
                    ops::disable_mod(&prepared, &db, &dirs, &config, parent).unwrap();
                }
                let new = archive(b"new");
                ops::update_mod_from_archive(
                    &prepared,
                    &db,
                    &dirs,
                    &config,
                    parent,
                    Some(201),
                    "2",
                    new.path(),
                    None,
                )
                .unwrap();
                let new_addon = archive_at("SPT/user/mods/Addon/package.json", b"new-addon");
                ops::update_addon_from_archive(
                    &prepared,
                    &db,
                    &dirs,
                    &config,
                    addon,
                    502,
                    "2",
                    None,
                    new_addon.path(),
                )
                .unwrap();
                let expected_root = if disabled {
                    dirs.disabled_dir()
                } else {
                    dirs.mod_overlay()
                };
                assert_eq!(
                    std::fs::read(
                        expected_root
                            .join(runtime)
                            .join("user/mods/TestMod/package.json")
                    )
                    .unwrap(),
                    b"new"
                );
                assert_eq!(
                    std::fs::read(
                        expected_root
                            .join(runtime)
                            .join("user/mods/Addon/package.json")
                    )
                    .unwrap(),
                    b"new-addon"
                );
                assert_eq!(db.get_mod(parent).unwrap().unwrap().version, "2");
                assert_eq!(db.get_addon(addon).unwrap().unwrap().version, "2");
                if disabled {
                    assert!(!dirs
                        .mod_overlay()
                        .join(runtime)
                        .join("user/mods/TestMod/package.json")
                        .exists());
                    assert!(!dirs
                        .mod_overlay()
                        .join(runtime)
                        .join("user/mods/Addon/package.json")
                        .exists());
                }
            }
        }
    }
}

async fn queued_context() -> (
    tempfile::TempDir,
    tempfile::NamedTempFile,
    spt_quartermaster::cli::common::CliContext,
) {
    use spt_quartermaster::{
        cli::common::CliContext,
        db::users::{InsertPendingOp, QueueAction},
        forge::client::ForgeClient,
        spt::detect::SptInfo,
    };
    let root = tempfile::tempdir().unwrap();
    let dirs = QumaDirs::from_legacy(root.path().into());
    std::fs::create_dir_all(root.path().join("SPT")).unwrap();
    std::fs::write(root.path().join("SPT/SPT.Server.exe"), b"").unwrap();
    let db = Database::open(&dirs.db_path()).unwrap();
    let old = archive(b"old");
    let config = Config {
        server_port: Some(1),
        ..Config::default()
    };
    install_mod(&ops::InstallRequest {
        db: &db,
        dirs: &dirs,
        config: &config,
        forge_mod_id: Some(100),
        version_id: Some(200),
        name: "TestMod",
        slug: None,
        version: "1",
        archive_path: old.path(),
        source: ops::ModSource::Forge,
        source_url: None,
        guid: None,
    })
    .await
    .unwrap();
    let new = archive(b"new");
    db.insert_pending_op(&InsertPendingOp {
        origin: "cli",
        review_policy: spt_quartermaster::db::queue_review::ReviewPolicy::CliAutomatic,
        action: QueueAction::Update,
        forge_mod_id: Some(100),
        forge_version_id: Some(201),
        mod_name: "TestMod",
        metadata: Some(r#"{"version":"2"}"#),
        queued_by: None,
        item_type: "mod",
        forge_addon_id: None,
        archive_path: Some(new.path().to_str().unwrap()),
        source: "forge",
        source_url: None,
    })
    .unwrap();
    let ctx = CliContext {
        dirs,
        spt_info: SptInfo {
            root: root.path().into(),
            spt_version: "3.10.0".into(),
            tarkov_version: "test".into(),
        },
        config,
        db,
        forge: ForgeClient::with_base_url("http://127.0.0.1:1".into()).unwrap(),
        container_mgr: None,
    };
    (root, new, ctx)
}

#[tokio::test]
async fn restart_drain_reuses_transition_without_deadlock() {
    use spt_quartermaster::{cli::apply, server_transition::TransitionGuard};
    let (_root, _archive, ctx) = queued_context().await;
    let guard = TransitionGuard::try_acquire(&ctx.dirs).unwrap();
    let applied = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        apply::drain_automatic_under_transition(&ctx, guard.clone()),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(applied, 1);
    assert!(TransitionGuard::try_acquire(&ctx.dirs).is_err());
    assert!(ctx.db.list_pending_ops().unwrap().is_empty());
    assert_eq!(
        ctx.db.get_mod_by_forge_id(100).unwrap().unwrap().version,
        "2"
    );
    assert_eq!(
        std::fs::read(
            ctx.dirs
                .mod_overlay()
                .join("SPT/user/mods/TestMod/package.json")
        )
        .unwrap(),
        b"new"
    );
}

#[tokio::test]
async fn cli_forge_update_rejects_owner_drift_during_archive_download() {
    use spt_quartermaster::{
        cli::{common::CliContext, update::apply_update_by_version},
        forge::client::ForgeClient,
        spt::detect::SptInfo,
    };
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let root = tempfile::tempdir().unwrap();
    let dirs = QumaDirs::from_legacy(root.path().into());
    std::fs::create_dir_all(dirs.spt_server.join("SPT")).unwrap();
    std::fs::write(dirs.spt_server.join("SPT/SPT.Server.exe"), b"").unwrap();
    std::fs::write(
        dirs.spt_server.join("SPT/SPT.Server.deps.json"),
        r#"{"libraries":{"SPT.Server/3.10.0":{}}}"#,
    )
    .unwrap();
    std::fs::create_dir_all(dirs.spt_server.join("SPT/SPT_Data/configs")).unwrap();
    std::fs::write(
        dirs.spt_server.join("SPT/SPT_Data/configs/core.json"),
        r#"{"compatibleTarkovVersion":"0.16.9-40743"}"#,
    )
    .unwrap();
    let config = Config {
        server_port: Some(1),
        ..Config::default()
    };
    let db = Database::open(&dirs.db_path()).unwrap();
    let old = archive(b"old");
    let mod_id = install_mod(&ops::InstallRequest {
        db: &db,
        dirs: &dirs,
        config: &config,
        forge_mod_id: Some(100),
        version_id: Some(200),
        name: "TestMod",
        slug: None,
        version: "1",
        archive_path: old.path(),
        source: ops::ModSource::Forge,
        source_url: None,
        guid: None,
    })
    .await
    .unwrap();
    let installed = db.get_mod(mod_id).unwrap().unwrap();
    let archive_bytes = std::fs::read(archive(b"new").path()).unwrap();
    let server = MockServer::start().await;
    let download_url = format!("{}/archive.zip", server.uri());
    Mock::given(method("GET"))
        .and(path("/mod/100/versions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "data":[{"id":201,"version":"2","link":download_url}]
        })))
        .mount(&server)
        .await;
    let db_path = dirs.db_path();
    Mock::given(method("GET"))
        .and(path("/archive.zip"))
        .respond_with(move |_: &wiremock::Request| {
            let db = Database::open(&db_path).unwrap();
            let current = db.get_mod(mod_id).unwrap().unwrap();
            db.update_mod(mod_id, 999, "changed-during-download")
                .unwrap();
            assert_eq!(current.version, "1");
            ResponseTemplate::new(200).set_body_bytes(archive_bytes.clone())
        })
        .mount(&server)
        .await;
    let ctx = CliContext {
        dirs: dirs.clone(),
        config,
        db,
        spt_info: SptInfo {
            root: dirs.spt_server.clone(),
            spt_version: "3.10.0".into(),
            tarkov_version: "test".into(),
        },
        forge: ForgeClient::with_base_url(server.uri()).unwrap(),
        container_mgr: None,
    };

    let error = apply_update_by_version(&ctx, &installed, 201)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("stale update"), "{error:#}");
    let current = ctx.db.get_mod(mod_id).unwrap().unwrap();
    assert_eq!(current.version, "changed-during-download");
    assert_eq!(current.forge_mod_id, Some(100));
    assert_eq!(current.forge_version_id, Some(999));
    assert!(ctx.db.list_pending_updates().unwrap().is_empty());
    assert!(ctx.db.list_all_backups().unwrap().is_empty());
    let active_intents: i64 = ctx
        .db
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM headless_publication_intents WHERE phase = 'active'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(active_intents, 0);
    assert_eq!(
        std::fs::read(
            dirs.mod_overlay()
                .join("SPT/user/mods/TestMod/package.json")
        )
        .unwrap(),
        b"old"
    );
}

#[tokio::test]
async fn runtime_update_missing_queue_archive_is_not_consumed() {
    let (_root, archive, ctx) = queued_context().await;
    std::fs::remove_file(archive.path()).unwrap();
    let result = spt_quartermaster::cli::apply::drain_automatic(&ctx).await;
    assert!(
        result.is_err(),
        "an invalid queued update must not report success"
    );
    assert_eq!(ctx.db.list_pending_ops().unwrap().len(), 1);
    assert_eq!(
        ctx.db.get_mod_by_forge_id(100).unwrap().unwrap().version,
        "1"
    );
}

#[tokio::test]
async fn runtime_update_failed_queue_preparation_retains_archive_and_metadata() {
    let (_root, archive, mut ctx) = queued_context().await;
    ctx.config.server_container = Some("unavailable".into());
    assert!(spt_quartermaster::cli::apply::drain_automatic(&ctx)
        .await
        .is_err());
    assert!(archive.path().exists());
    assert_eq!(ctx.db.list_pending_ops().unwrap().len(), 1);
    assert_eq!(
        ctx.db.get_mod_by_forge_id(100).unwrap().unwrap().version,
        "1"
    );
    assert!(ctx.db.list_all_backups().unwrap().is_empty());
    assert!(ctx.db.list_pending_updates().unwrap().is_empty());
    assert_eq!(
        std::fs::read(
            ctx.dirs
                .mod_overlay()
                .join("SPT/user/mods/TestMod/package.json")
        )
        .unwrap(),
        b"old"
    );
}

async fn dependency_update_app(
    fail_parent: bool,
    download_can_acquire: bool,
    mutate_parent_during_fetch: bool,
) -> common::TestApp {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};
    let server = MockServer::start().await;
    let parent_link = format!("{}/parent.zip", server.uri());
    for id in [100, 101] {
        Mock::given(method("GET")).and(path(format!("/mod/{id}"))).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"data":{"id":id,"name":if id==100 {"TestMod"} else {"Dep"},"slug":format!("mod-{id}")}}))).mount(&server).await;
    }
    Mock::given(method("GET")).and(path("/mods/updates"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"data": {
            "spt_version":"3.10.0", "blocked_updates":[], "up_to_date":[], "incompatible_with_spt":[],
            "updates":[
                {"current_version":{"id":200,"mod_id":100,"guid":null,"name":"TestMod","slug":null,"version":"1"},"recommended_version":{"id":201,"version":"2","link":parent_link},"update_reason":"new_version"},
                {"current_version":{"id":400,"mod_id":102,"guid":null,"name":"FailMod","slug":null,"version":"1"},"recommended_version":{"id":401,"version":"2","link":format!("{}/missing.zip",server.uri())},"update_reason":"new_version"}
            ]
        }}))).mount(&server).await;
    Mock::given(method("GET"))
        .and(path("/mod/100/versions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(
            serde_json::json!({"data":[{"id":201,"version":"2","link":parent_link}]}),
        ))
        .mount(&server)
        .await;
    Mock::given(method("GET")).and(path("/mods/dependencies"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"data":[{
            "id":101,"guid":null,"name":"Dep","slug":"dep","latest_compatible_version":{"id":301,"version":"1"},"dependencies":[],"conflict":false
        }]}))).mount(&server).await;
    Mock::given(method("GET")).and(path("/mod/101/versions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"data":[{"id":301,"version":"1","link":format!("{}/dep.zip",server.uri())}]})))
        .mount(&server).await;
    // Distinct dependency path; parent and dependency must never overwrite each other.
    let mut bytes = std::io::Cursor::new(Vec::new());
    {
        let mut zip = zip::ZipWriter::new(&mut bytes);
        zip.start_file(
            "SPT/user/mods/Dep/package.json",
            zip::write::SimpleFileOptions::default(),
        )
        .unwrap();
        zip.write_all(b"dependency").unwrap();
        zip.finish().unwrap();
    }
    let witness = Arc::new(parking_lot::Mutex::new(None::<QumaDirs>));
    let observed = witness.clone();
    let bytes = bytes.into_inner();
    Mock::given(method("GET"))
        .and(path("/dep.zip"))
        .respond_with(move |_: &wiremock::Request| {
            let dirs = observed.lock().as_ref().unwrap().clone();
            let acquired =
                spt_quartermaster::server_transition::TransitionGuard::try_acquire(&dirs);
            assert_eq!(
                acquired.is_ok(),
                download_can_acquire,
                "dependency download transition availability must match the fixture"
            );
            drop(acquired);
            ResponseTemplate::new(200).set_body_bytes(bytes.clone())
        })
        .mount(&server)
        .await;
    let parent = archive(b"new");
    let parent_bytes = if fail_parent {
        b"invalid reviewed parent archive".to_vec()
    } else {
        std::fs::read(parent.path()).unwrap()
    };
    let db_witness = Arc::new(parking_lot::Mutex::new(
        None::<Arc<parking_lot::Mutex<spt_quartermaster::db::Database>>>,
    ));
    let observed_db = db_witness.clone();
    Mock::given(method("GET"))
        .and(path("/parent.zip"))
        .respond_with(move |_: &wiremock::Request| {
            if mutate_parent_during_fetch {
                let db = observed_db.lock().as_ref().unwrap().clone();
                let db = db.lock();
                let installed = db.get_mod_by_forge_id(100).unwrap().unwrap();
                db.update_mod(installed.id, 999, "changed-during-download")
                    .unwrap();
            }
            ResponseTemplate::new(200).set_body_bytes(parent_bytes.clone())
        })
        .mount(&server)
        .await;
    let app = common::TestAppBuilder::new()
        .with_user("admin", "pass", "admin")
        .with_mod(100, "TestMod", "1")
        .with_managed_container("stopped")
        .with_mock_server(server)
        .build()
        .await;
    *witness.lock() = Some(app.dirs().clone());
    *db_witness.lock() = Some(app.db.clone());
    app.app_state.config.write().server_port = Some(1);
    std::fs::write(
        app.dirs().spt_server.join("SPT/SPT.Server.deps.json"),
        r#"{"libraries":{"SPT.Server/3.10.0":{}}}"#,
    )
    .unwrap();
    app
}

async fn run_web_update(app: &mut common::TestApp) -> String {
    app.login_as("admin", "pass").await;
    let id = app.db.lock().get_mod_by_forge_id(100).unwrap().unwrap().id;
    let csrf = app.csrf_token_from(&format!("/quma/mods/{id}")).await;
    let response = app
        .post_form(
            &format!("/quma/mods/{id}/update"),
            &format!("csrf_token={csrf}"),
        )
        .await;

    assert_eq!(response.status(), actix_web::http::StatusCode::SEE_OTHER);
    let response = app.get("/quma/mods").await;
    let bytes = actix_web::test::read_body(response).await;
    let html = String::from_utf8_lossy(&bytes);
    html.split('<')
        .filter_map(|part| part.split_once('>').map(|(_, text)| text))
        .find(|text| text.contains("TestMod:"))
        .unwrap_or("missing staging feedback")
        .to_owned()
}

async fn reviewed_apply(app: &mut common::TestApp) -> actix_web::http::StatusCode {
    let csrf = app.csrf_token_from("/quma/mods").await;
    let batch = spt_quartermaster::queue::review::review(
        &app.db.lock(),
        spt_quartermaster::queue::review::ReviewScope::Protected,
    )
    .unwrap();
    app.post_form(
        "/quma/queue/apply",
        &format!("csrf_token={csrf}&scope=protected&digest={}", batch.digest),
    )
    .await
    .status()
}

#[test]
fn runtime_update_bulk_reports_completed_and_failed_items() {
    queue_inspection::inspected(
        "runtime_update_bulk_reports_completed_and_failed_items",
        || {
            actix_web::rt::System::new().block_on(async {
                let mut app = dependency_update_app(false, true, false).await;
                app.db
                    .lock()
                    .insert_mod(
                        Some(102),
                        Some(400),
                        "FailMod",
                        None,
                        "1",
                        "forge",
                        None,
                        None,
                    )
                    .unwrap();
                app.login_as("admin", "pass").await;
                let csrf = app.csrf_token_from("/quma/mods").await;
                let response = app
                    .post_form("/quma/mods/update-all", &format!("csrf_token={csrf}"))
                    .await;
                assert_eq!(response.status(), actix_web::http::StatusCode::OK);
                let bytes = actix_web::test::read_body(response).await;
                let html = String::from_utf8_lossy(&bytes);
                assert!(html.contains("TestMod: staged"));
                assert!(html.contains("FailMod: failed"));
                assert_eq!(
                    app.db
                        .lock()
                        .get_mod_by_forge_id(100)
                        .unwrap()
                        .unwrap()
                        .version,
                    "1"
                );
                assert!(app.db.lock().get_mod_by_forge_id(101).unwrap().is_none());
                assert_eq!(
                    reviewed_apply(&mut app).await,
                    actix_web::http::StatusCode::SEE_OTHER
                );
                assert_eq!(
                    app.db
                        .lock()
                        .get_mod_by_forge_id(100)
                        .unwrap()
                        .unwrap()
                        .version,
                    "2"
                );
                assert_eq!(
                    app.db
                        .lock()
                        .get_mod_by_forge_id(102)
                        .unwrap()
                        .unwrap()
                        .version,
                    "1"
                );
                assert!(app.db.lock().list_pending_updates().unwrap().is_empty());
                assert_eq!(
                    std::fs::read(
                        app.dirs()
                            .mod_overlay()
                            .join("SPT/user/mods/TestMod/package.json")
                    )
                    .unwrap(),
                    b"new"
                );
            });
        },
    );
}

#[test]
fn failed_preparation_installs_no_dependencies() {
    queue_inspection::inspected("failed_preparation_installs_no_dependencies", || {
        actix_web::rt::System::new().block_on(async {
            let mut app = dependency_update_app(false, true, false).await;
            app.app_state.config.write().server_container = Some("failed".into());
            assert!(run_web_update(&mut app).await.contains("staged"));
            assert_eq!(
                reviewed_apply(&mut app).await,
                actix_web::http::StatusCode::CONFLICT
            );
            assert!(app.db.lock().get_mod_by_forge_id(101).unwrap().is_none());
            assert!(!app.dirs().mod_overlay().join("SPT/user/mods/Dep").exists());
            assert_eq!(
                app.db
                    .lock()
                    .get_mod_by_forge_id(100)
                    .unwrap()
                    .unwrap()
                    .version,
                "1"
            );
            assert_eq!(app.db.lock().list_pending_ops().unwrap().len(), 2);
            assert!(app.db.lock().list_pending_updates().unwrap().is_empty());
        });
    });
}

#[actix_web::test]
async fn dependency_install_prepares_before_first_write() {
    let mut app = dependency_update_app(false, true, false).await;
    assert!(run_web_update(&mut app).await.contains("staged"));

    let guard =
        spt_quartermaster::server_transition::TransitionGuard::try_acquire(app.dirs()).unwrap();
    assert_eq!(
        reviewed_apply(&mut app).await,
        actix_web::http::StatusCode::CONFLICT
    );
    assert!(app.db.lock().get_mod_by_forge_id(101).unwrap().is_none());
    assert_eq!(app.db.lock().list_pending_ops().unwrap().len(), 2);
    drop(guard);
}

#[test]
fn runtime_update_dependency_success_survives_later_parent_failure() {
    queue_inspection::inspected(
        "runtime_update_dependency_success_survives_later_parent_failure",
        || {
            actix_web::rt::System::new().block_on(async {
                let mut app = dependency_update_app(true, true, false).await;
                assert!(run_web_update(&mut app).await.contains("staged"));
                assert!(app.db.lock().get_mod_by_forge_id(101).unwrap().is_none());
                assert_eq!(
                    reviewed_apply(&mut app).await,
                    actix_web::http::StatusCode::SEE_OTHER
                );
                assert!(app.db.lock().get_mod_by_forge_id(101).unwrap().is_some());
                assert_eq!(
                    std::fs::read(
                        app.dirs()
                            .mod_overlay()
                            .join("SPT/user/mods/Dep/package.json")
                    )
                    .unwrap(),
                    b"dependency"
                );
                assert_eq!(
                    app.db
                        .lock()
                        .get_mod_by_forge_id(100)
                        .unwrap()
                        .unwrap()
                        .version,
                    "1"
                );
                assert_eq!(app.db.lock().list_pending_ops().unwrap().len(), 1);
            });
        },
    );
}

#[test]
fn start_is_excluded_through_dependency_install() {
    queue_inspection::inspected("start_is_excluded_through_dependency_install", || {
        actix_web::rt::System::new().block_on(async {
            let mut app = dependency_update_app(false, true, false).await;
            assert!(run_web_update(&mut app).await.contains("staged"));
            let csrf = app.csrf_token_from("/quma/mods").await;
            let batch = spt_quartermaster::queue::review::review(
                &app.db.lock(),
                spt_quartermaster::queue::review::ReviewScope::Protected,
            )
            .unwrap();
            let state = app.app_state.clone();
            let inspection_log =
                std::path::PathBuf::from(std::env::var_os("QUMA_OPERATOR_REQUEST_LOG").unwrap());
            let previous_size = std::fs::metadata(&inspection_log).map_or(0, |m| m.len());
            let (ready, held) = std::sync::mpsc::channel();
            let witness = std::thread::spawn(move || {
                let _svm = state.svm.write();
                ready.send(()).unwrap();
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
                while std::time::Instant::now() < deadline {
                    if std::fs::metadata(&inspection_log).is_ok_and(|m| m.len() > previous_size) {
                        return spt_quartermaster::server_transition::TransitionGuard::try_acquire(
                            &state.dirs,
                        )
                        .is_err();
                    }
                    std::thread::yield_now();
                }
                false
            });
            held.recv_timeout(std::time::Duration::from_secs(10))
                .unwrap();
            let response = app
                .post_form(
                    "/quma/queue/apply",
                    &format!("csrf_token={csrf}&scope=protected&digest={}", batch.digest),
                )
                .await;
            assert!(
                witness.join().unwrap(),
                "Apply must own transition exclusion before acquiring SVM for writes"
            );
            assert_eq!(response.status(), actix_web::http::StatusCode::SEE_OTHER);
            assert!(app.app_state.svm.try_write().is_some());
            assert_eq!(
                app.db
                    .lock()
                    .get_mod_by_forge_id(100)
                    .unwrap()
                    .unwrap()
                    .version,
                "2"
            );
            assert!(app.db.lock().get_mod_by_forge_id(101).unwrap().is_some());
            assert_eq!(
                std::fs::read(
                    app.dirs()
                        .mod_overlay()
                        .join("SPT/user/mods/TestMod/package.json")
                )
                .unwrap(),
                b"new"
            );
        });
    });
}

#[actix_web::test]
async fn stale_parent_during_download_refuses_dependency_and_parent_effects() {
    let mut app = dependency_update_app(false, true, true).await;
    let message = run_web_update(&mut app).await;
    assert!(
        message.contains(
            "TestMod: failed to stage update: installed update target changed during preparation"
        ),
        "{message}"
    );
    assert!(app.db.lock().list_pending_ops().unwrap().is_empty());
    assert!(app.db.lock().list_pending_updates().unwrap().is_empty());
    assert!(app.db.lock().list_all_backups().unwrap().is_empty());
    assert_eq!(
        app.db
            .lock()
            .get_mod_by_forge_id(100)
            .unwrap()
            .unwrap()
            .version,
        "changed-during-download"
    );
    assert!(!app
        .dirs()
        .mod_overlay()
        .join("SPT/user/mods/TestMod/package.json")
        .exists());
    assert!(app.db.lock().get_mod_by_forge_id(101).unwrap().is_none());
}

#[actix_web::test]
async fn runtime_bulk_stale_owner_during_download_has_no_update_effects() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    // Only the compatible per-mod version record can supply the selected archive.
    let offer_url = format!("{}/offer-only.zip", server.uri());
    let download_url = format!("{}/parent.zip", server.uri());
    Mock::given(method("GET"))
        .and(path("/mods/updates"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"data": {
            "spt_version":"3.10.0", "blocked_updates":[], "up_to_date":[], "incompatible_with_spt":[],
            "updates":[{"current_version":{"id":1,"mod_id":100,"guid":null,"name":"TestMod","slug":null,"version":"1"},"recommended_version":{"id":201,"version":"2","link":offer_url},"update_reason":"new_version"}]
        }})))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/mod/100/versions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(
            serde_json::json!({"data":[{"id":201,"version":"2","link":download_url}]}),
        ))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/offer-only.zip"))
        .respond_with(ResponseTemplate::new(404))
        .expect(0)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/mod/100"))
        .respond_with(ResponseTemplate::new(200).set_body_json(
            serde_json::json!({"data":{"id":100,"name":"TestMod","slug":"test-mod"}}),
        ))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/mods/dependencies"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"data":[]})))
        .mount(&server)
        .await;
    let new = archive(b"new");
    let bytes = std::fs::read(new.path()).unwrap();
    let db_witness = Arc::new(parking_lot::Mutex::new(
        None::<Arc<parking_lot::Mutex<spt_quartermaster::db::Database>>>,
    ));
    let observed_db = db_witness.clone();
    Mock::given(method("GET"))
        .and(path("/parent.zip"))
        .respond_with(move |_: &wiremock::Request| {
            let db = observed_db.lock().as_ref().unwrap().clone();
            let db = db.lock();
            let installed = db.get_mod_by_forge_id(100).unwrap().unwrap();
            db.update_mod(installed.id, 999, "changed-during-download")
                .unwrap();
            ResponseTemplate::new(200).set_body_bytes(bytes.clone())
        })
        .expect(1)
        .mount(&server)
        .await;
    let mut app = common::TestAppBuilder::new()
        .with_user("admin", "pass", "admin")
        .with_mod(100, "TestMod", "1")
        .with_mock_server(server)
        .build()
        .await;
    *db_witness.lock() = Some(app.db.clone());
    app.app_state.config.write().server_port = Some(1);
    std::fs::write(
        app.dirs().spt_server.join("SPT/SPT.Server.deps.json"),
        r#"{"libraries":{"SPT.Server/3.10.0":{}}}"#,
    )
    .unwrap();
    std::fs::write(
        app.dirs().spt_server.join("SPT/SPT_Data/configs/core.json"),
        r#"{"compatibleTarkovVersion":"0.16.9-40743"}"#,
    )
    .unwrap();
    let old_file = app
        .dirs()
        .mod_overlay()
        .join("SPT/user/mods/TestMod/package.json");
    std::fs::create_dir_all(old_file.parent().unwrap()).unwrap();
    std::fs::write(&old_file, b"old").unwrap();
    let id = app.db.lock().get_mod_by_forge_id(100).unwrap().unwrap().id;
    app.db
        .lock()
        .insert_file(
            id,
            "SPT/user/mods/TestMod/package.json",
            Some(&spt_quartermaster::spt::mods::compute_hash_public(b"old")),
            Some(3),
        )
        .unwrap();

    app.login_as("admin", "pass").await;
    let csrf = app.csrf_token_from("/quma/mods").await;
    let response = app
        .post_form("/quma/mods/update-all", &format!("csrf_token={csrf}"))
        .await;
    assert_eq!(response.status(), actix_web::http::StatusCode::OK);
    let message = String::from_utf8(actix_web::test::read_body(response).await.to_vec()).unwrap();
    assert!(
        message.contains(
            "TestMod: failed to stage update: installed update target changed during preparation"
        ),
        "{message}"
    );
    assert!(app.db.lock().list_pending_ops().unwrap().is_empty());
    let db = app.db.lock();
    let current = db.get_mod_by_forge_id(100).unwrap().unwrap();
    assert_eq!(current.version, "changed-during-download");
    assert_eq!(current.forge_version_id, Some(999));
    assert!(db.list_pending_updates().unwrap().is_empty());
    assert!(db.list_all_backups().unwrap().is_empty());
    drop(db);
    assert_eq!(std::fs::read(old_file).unwrap(), b"old");
}

// Missing authoritative inspection must fail before backup, replacement or metadata.
#[tokio::test]
async fn runtime_update_inspection_failure_has_no_side_effects() {
    let root = tempfile::tempdir().unwrap();
    let dirs = QumaDirs::from_legacy(root.path().to_path_buf());
    std::fs::create_dir_all(root.path().join("SPT")).unwrap();
    std::fs::write(root.path().join("SPT/SPT.Server.exe"), b"").unwrap();
    let db = Database::open_in_memory().unwrap();
    let old = archive(b"old");
    let id = install_mod(&ops::InstallRequest {
        db: &db,
        dirs: &dirs,
        config: &Config::default(),
        forge_mod_id: Some(100),
        version_id: Some(200),
        name: "TestMod",
        slug: None,
        version: "1",
        archive_path: old.path(),
        source: ops::ModSource::Forge,
        source_url: None,
        guid: None,
    })
    .await
    .unwrap();
    let config = Config {
        server_container: Some("spt-test".into()),
        ..Config::default()
    };
    let new = archive(b"new");
    let guard = spt_quartermaster::server_transition::acquire(&dirs)
        .await
        .unwrap();
    let result =
        spt_quartermaster::server_transition::prepare_update(guard, &config, &dirs, None, None)
            .await
            .and_then(|prepared| {
                ops::update_mod_from_archive(
                    &prepared,
                    &db,
                    &dirs,
                    &config,
                    id,
                    Some(201),
                    "2",
                    new.path(),
                    None,
                )
            });
    assert!(
        result.is_err(),
        "update must refuse when managed container inspection is unavailable"
    );
    assert_eq!(
        std::fs::read(root.path().join("SPT/user/mods/TestMod/package.json")).unwrap(),
        b"old"
    );
    assert_eq!(db.get_mod(id).unwrap().unwrap().version, "1");
    assert!(db.list_pending_updates().unwrap().is_empty());
}
