use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use anyhow::{Context, Result};
use parking_lot::Mutex;
use tokio::sync::mpsc;

use super::Cli;
use crate::config::{self, is_fika_installed, Config};
use crate::db::Database;
use crate::dirs::QumaDirs;
use crate::forge::client::ForgeClient;
use crate::logging;
use crate::spt::detect::read_spt_version;

async fn prepare_server_for_startup(
    db: Arc<Mutex<Database>>,
    dirs: &QumaDirs,
    config: &Config,
    mgr: Option<&crate::container::ContainerManager>,
) -> Result<()> {
    let prepared = crate::web::prepare_mod_files_for_startup(db.clone(), dirs, config, mgr).await?;
    if crate::server_transition::restore_recovery_pending(dirs) {
        return Ok(());
    }
    crate::web::import_modsync_before_consumers(db.clone(), dirs, config, mgr, prepared.clone())
        .await?;
    if !config.auto_start_server {
        return Ok(());
    }
    let (Some(container), Some(mgr)) = (&config.server_container, mgr) else {
        return Ok(());
    };
    let result: Result<()> = async {
        let (prepared, needs_repair) = match prepared {
            Some(prepared) => (prepared, false),
            None => {
                if mgr.is_running(container).await? {
                    tracing::info!(container, "server container already running");
                    return Ok(());
                }
                let guard = crate::server_transition::acquire(dirs).await?;
                // Reinspect after acquisition: another owner may have started it.
                let prepared =
                    crate::server_transition::prepare_update(guard, config, dirs, Some(mgr), None)
                        .await?;
                (prepared, true)
            }
        };
        // The first pass already repaired under the retained lease. Only the
        // no-work path needs a second probe after auto-start takes ownership.
        if needs_repair {
            crate::web::repair_mod_files_under_transition(db.clone(), dirs, prepared.clone())
                .await?;
        }
        if crate::headless::b1::enabled(config) {
            crate::server_transition::activate_fika_release_shared(
                dirs,
                db.clone(),
                prepared.clone(),
            )
            .await?;
        }
        crate::server_transition::start_prepared(prepared, dirs, mgr, container).await
    }
    .await;
    if let Err(e) = result {
        // Best-effort auto-start may fail without taking the dashboard down,
        // but never swallow a pending repair blocker (including newly arrived work).
        crate::web::prepare_mod_files_for_startup(db, dirs, config, Some(mgr)).await?;
        tracing::warn!(container, err = %e, "failed to auto-start server container — web UI will start anyway");
    }
    Ok(())
}

#[cfg(test)]
mod startup_tests {
    use super::*;
    use wiremock::{
        matchers::{method, path_regex},
        Mock, MockServer, ResponseTemplate,
    };

    #[tokio::test]
    async fn startup_does_not_prepare_or_start_under_restore_recovery_hold() {
        let root = tempfile::tempdir().unwrap();
        let dirs = QumaDirs::from_legacy(root.path().into());
        let record = dirs
            .root
            .join(crate::server_transition::RESTORE_RECOVERY_FILE);
        std::fs::write(&record, b"fixture inventory").unwrap();
        let db = Arc::new(Mutex::new(Database::open_in_memory().unwrap()));
        db.lock()
            .insert_pending_update(999, 2, "2", "[]", "[]")
            .unwrap();
        let server = MockServer::start().await;
        Mock::given(path_regex(".*"))
            .respond_with(ResponseTemplate::new(500))
            .expect(0)
            .mount(&server)
            .await;
        let manager = crate::container::tests::manager(&server.uri());
        let config = Config {
            auto_start_server: true,
            server_container: Some("server".into()),
            ..Config::default()
        };

        prepare_server_for_startup(db.clone(), &dirs, &config, Some(&manager))
            .await
            .unwrap();
        assert_eq!(db.lock().list_pending_updates().unwrap().len(), 1);
        assert_eq!(std::fs::read(record).unwrap(), b"fixture inventory");
    }

    #[tokio::test]
    async fn startup_imports_before_consumers() {
        for auto_start_server in [false, true] {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path_regex(".*/containers/server/json"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "Id": "running-server",
                    "State": {"Status": "running", "Running": true}
                })))
                .mount(&server)
                .await;
            let root = tempfile::tempdir().unwrap();
            let dirs = QumaDirs::from_legacy(root.path().into());
            std::fs::create_dir_all(dirs.spt_server.join("SPT")).unwrap();
            std::fs::write(dirs.spt_server.join("SPT/SPT.Server.exe"), b"").unwrap();
            let db = Arc::new(Mutex::new(Database::open_in_memory().unwrap()));
            let mod_id = db
                .lock()
                .insert_mod(
                    Some(101),
                    Some(1),
                    "Imported",
                    None,
                    "1",
                    "forge",
                    None,
                    None,
                )
                .unwrap();
            let mut modsync = crate::config::ModSyncConfig::default();
            modsync.groups.insert(
                "before-consumers".into(),
                crate::config::ModSyncGroup {
                    display_name: "Before Consumers".into(),
                    members: vec![101],
                    enabled: Some(true),
                    enforced: None,
                    silent: None,
                    restart_required: None,
                    exclude_headless: false,
                },
            );
            let config = Config {
                auto_start_server,
                server_container: Some("server".into()),
                modsync: Some(modsync),
                ..Default::default()
            };
            let manager = crate::container::tests::manager(&server.uri());

            prepare_server_for_startup(db.clone(), &dirs, &config, Some(&manager))
                .await
                .unwrap();

            let groups = db.lock().list_groups().unwrap();
            assert_eq!(groups.len(), 1,
                "startup import must complete before consumers; auto_start_server={auto_start_server}");
            assert_eq!(groups[0].slug, "before-consumers");
            assert_eq!(
                db.lock().get_mod(mod_id).unwrap().unwrap().group_id,
                Some(groups[0].id)
            );
            assert!(
                crate::server_transition::TransitionGuard::try_acquire(&dirs).is_ok(),
                "startup must release transition ownership before consumers start"
            );
            assert!(
                server
                    .received_requests()
                    .await
                    .unwrap()
                    .iter()
                    .all(|r| r.method == "GET"),
                "no-file import must not stop or restart an already-running server"
            );
        }
    }

    #[tokio::test]
    async fn startup_recovers_before_auto_start() {
        let server = MockServer::start().await;
        let root = tempfile::tempdir().unwrap();
        let dirs = QumaDirs::from_legacy(root.path().into());
        std::fs::create_dir_all(dirs.spt_server.join("SPT")).unwrap();
        std::fs::write(dirs.spt_server.join("SPT/SPT.Server.exe"), b"").unwrap();
        let db = Arc::new(Mutex::new(Database::open_in_memory().unwrap()));
        let parent = db
            .lock()
            .insert_mod(Some(100), Some(1), "Parent", None, "1", "forge", None, None)
            .unwrap();
        let addon = db
            .lock()
            .insert_addon(200, parent, 1, "Addon", None, "1", None)
            .unwrap();
        db.lock().set_addon_disabled(addon, true).unwrap();
        let path = "SPT/user/mods/Addon/file.json";
        let target = dirs.disabled_dir().join(path);
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        std::fs::write(&target, b"new").unwrap();
        let hash = crate::spt::mods::compute_hash_public(b"new");
        let files = serde_json::to_string(&[crate::spt::mods::ExtractedFile {
            path: path.to_owned(),
            hash: hash.clone(),
            size: 3,
        }])
        .unwrap();
        db.lock()
            .insert_pending_addon_update(addon, 2, "2", &files, "[]", 200)
            .unwrap();
        Mock::given(method("GET"))
            .and(path_regex(".*/containers/server/json"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(
                    serde_json::json!({"State":{"Status":"exited","Running":false}}),
                ),
            )
            .mount(&server)
            .await;
        let observed = db.clone();
        Mock::given(method("POST"))
            .and(path_regex(".*/containers/server/start"))
            .respond_with(move |_: &wiremock::Request| {
                // A Start request must see committed recovery, not merely a scheduled repair.
                let db = observed.lock();
                assert!(db.list_pending_updates().unwrap().is_empty());
                let record = db.get_addon(addon).unwrap().unwrap();
                assert_eq!(record.version, "2");
                assert!(record.disabled);
                let files = db.get_files_for_addon(addon).unwrap();
                assert_eq!(files.len(), 1);
                assert_eq!(files[0].file_path, path);
                assert_eq!(files[0].file_hash.as_deref(), Some(hash.as_str()));
                assert_eq!(std::fs::read(&target).unwrap(), b"new");
                ResponseTemplate::new(204)
            })
            .expect(1)
            .mount(&server)
            .await;
        let config = Config {
            auto_start_server: true,
            server_container: Some("server".into()),
            ..Config::default()
        };
        let mgr = crate::container::tests::manager(&server.uri());
        prepare_server_for_startup(db.clone(), &dirs, &config, Some(&mgr))
            .await
            .unwrap();
        assert!(db.lock().list_pending_updates().unwrap().is_empty());
        assert_eq!(db.lock().get_addon(addon).unwrap().unwrap().version, "2");
    }

    #[tokio::test]
    async fn startup_without_pending_work_preserves_running_and_late_running_server() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        for late in [false, true] {
            let server = MockServer::start().await;
            let root = tempfile::tempdir().unwrap();
            let dirs = QumaDirs::from_root(root.path().into());
            let db = Arc::new(Mutex::new(Database::open_in_memory().unwrap()));
            let inspections = Arc::new(AtomicUsize::new(0));
            let requests = inspections.clone();
            Mock::given(method("GET"))
                .respond_with(move |_: &wiremock::Request| {
                    let n = requests.fetch_add(1, Ordering::SeqCst);
                    let running = !late || n > 0;
                    ResponseTemplate::new(200).set_body_json(serde_json::json!({"State": {
                        "Status": if running { "running" } else { "exited" }, "Running": running,
                    }}))
                })
                .mount(&server)
                .await;
            Mock::given(method("POST"))
                .respond_with(ResponseTemplate::new(204))
                .expect(0)
                .mount(&server)
                .await;
            let config = Config {
                auto_start_server: true,
                server_container: Some("server".into()),
                ..Config::default()
            };
            let mgr = crate::container::tests::manager(&server.uri());
            prepare_server_for_startup(db, &dirs, &config, Some(&mgr))
                .await
                .unwrap();
            assert_eq!(inspections.load(Ordering::SeqCst), if late { 2 } else { 1 });
            assert!(
                !dirs.spt_runtime().exists(),
                "no-work startup must not build/mount a runtime for a live server"
            );
        }
    }

    #[tokio::test]
    async fn startup_failed_required_mount_never_starts_container() {
        let server = MockServer::start().await;
        let root = tempfile::tempdir().unwrap();
        let dirs = QumaDirs::from_root(root.path().into());
        let runtime = dirs.spt_runtime();
        std::fs::create_dir_all(runtime.parent().unwrap()).unwrap();
        std::fs::write(&runtime, b"not a mount directory").unwrap();
        let db = Arc::new(Mutex::new(Database::open_in_memory().unwrap()));
        Mock::given(method("GET"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(
                    serde_json::json!({"State":{"Status":"exited","Running":false}}),
                ),
            )
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(204))
            .expect(0)
            .mount(&server)
            .await;
        let config = Config {
            auto_start_server: true,
            server_container: Some("server".into()),
            ..Config::default()
        };
        let mgr = crate::container::tests::manager(&server.uri());
        // Dashboard compatibility is best effort, but Start must never follow
        // failed preparation/prerequisites/mount (no actual FUSE mount here).
        prepare_server_for_startup(db, &dirs, &config, Some(&mgr))
            .await
            .unwrap();
        assert_eq!(std::fs::read(runtime).unwrap(), b"not a mount directory");
    }

    #[tokio::test]
    async fn startup_orphan_marker_refuses_auto_start() {
        let server = MockServer::start().await;
        let root = tempfile::tempdir().unwrap();
        let dirs = QumaDirs::from_legacy(root.path().into());
        let db = Arc::new(Mutex::new(Database::open_in_memory().unwrap()));
        db.lock()
            .insert_pending_update(999, 2, "2", "[]", "[]")
            .unwrap();
        Mock::given(method("GET"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(
                    serde_json::json!({"State":{"Status":"running","Running":true}}),
                ),
            )
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(204))
            .expect(0)
            .mount(&server)
            .await;
        let config = Config {
            auto_start_server: true,
            server_container: Some("server".into()),
            ..Config::default()
        };
        let mgr = crate::container::tests::manager(&server.uri());
        assert!(
            prepare_server_for_startup(db.clone(), &dirs, &config, Some(&mgr))
                .await
                .is_err()
        );
        assert_eq!(db.lock().list_pending_updates().unwrap().len(), 1);
    }
}

pub async fn run(bind: Option<&str>, port: Option<u16>, cli: &Cli) -> Result<()> {
    let dirs = QumaDirs::detect(cli.effective_quma_dir(), None)?;
    let spt_info = read_spt_version(&dirs.spt_server)?;

    let config_path = Config::resolve_path(cli.config.as_deref(), Some(&dirs.root));
    let mut config = Config::load_with_env(&config_path)
        .with_context(|| format!("failed to load config from {}", config_path.display()))?;

    if let Some(b) = bind {
        config.web_bind = b.to_string();
    }
    if let Some(p) = port {
        config.web_port = p;
    }

    // Create LogBroadcast with configured buffer size
    let log_broadcast = Arc::new(logging::LogBroadcast::new(config.logging.web.buffer_size));

    // Step 1: create mpsc channel before subscriber
    let (log_tx, log_rx) = mpsc::unbounded_channel();

    // Step 2: init subscriber with sender
    let reload_handles = logging::init_subscriber(&log_broadcast, Some(log_tx));

    // Reconfigure logging now that config is loaded
    let filter =
        logging::resolve_log_filter(&config.logging, cli.verbose, cli.log_level.as_deref());

    let mut logging_config = config.logging.clone();
    if let Some(ref fmt) = cli.log_format {
        if let Ok(format) = fmt.parse::<config::ConsoleFormat>() {
            logging_config.console.format = format;
        }
    }

    reload_handles.reconfigure(&logging_config, &filter, Some(&dirs));

    config.ensure_session_secret();
    config
        .save(&config_path)
        .context("failed to save config with session secret")?;

    let db_path = dirs.db_path();
    let db = Database::open(&db_path)
        .with_context(|| format!("failed to open database at {}", db_path.display()))?;

    // Step 3: spawn LogWriter after DB is available
    let db_arc = Arc::new(Mutex::new(db));

    // Initialize log level counts cache from DB
    let log_level_counts: crate::logging::writer::LogLevelCounts = Arc::new(
        parking_lot::RwLock::new(db_arc.lock().log_counts_by_level().unwrap_or_default()),
    );

    let (_log_writer_handle, log_writer_shutdown) = crate::logging::writer::spawn(
        Arc::clone(&db_arc),
        log_rx,
        config.logging.web.retention_days,
        config.logging.web.max_entries,
        Arc::clone(&log_level_counts),
    );

    if !db_arc.lock().has_user_manager()? {
        anyhow::bail!("No admin user exists. Run `quma setup` first to create an admin account.");
    }

    // Create ContainerManager if available
    let container_mgr = match crate::container::ContainerManager::new(config.container_stop_timeout)
    {
        Ok(mgr) => Some(Arc::new(mgr)),
        Err(e) => {
            tracing::warn!(err = %e, "failed to connect to Podman — container features disabled");
            None
        }
    };

    let forge = ForgeClient::new()?;
    if crate::headless::b1::enabled(&config)
        && config
            .headless
            .as_ref()
            .is_some_and(|h| h.client_count() > 0)
    {
        crate::headless::b1::release::discover_for_start(&dirs, &forge).await;
    }
    prepare_server_for_startup(db_arc.clone(), &dirs, &config, container_mgr.as_deref()).await?;

    let fika_installed = is_fika_installed(&dirs);
    let converging = Arc::new(AtomicBool::new(false));
    let config_arc = Arc::new(parking_lot::RwLock::new(config));

    // Initialize client supervisor. Always start it when Fika is installed and
    // Podman is available so that clients added via the web UI are picked up
    // without requiring a server restart.
    let config = config_arc.read().clone();
    let client_states = if fika_installed {
        if let Some(ref container_mgr_arc) = container_mgr {
            let (host, port) = crate::server_detect::resolve_server_addr(&config, &dirs);
            match crate::spt::server::SptClient::new(&host, port) {
                Ok(spt_client) => {
                    // Run initial convergence if clients are already configured
                    if let Some(ref headless_config) = config.headless {
                        if headless_config.client_count() > 0 {
                            if let Err(e) = headless_config.validate(&config, &dirs) {
                                tracing::error!(err = %e, "Invalid headless configuration — skipping initial convergence");
                            } else {
                                tracing::info!(
                                    "Running initial convergence for {} headless client(s)",
                                    headless_config.client_count()
                                );
                                let ctx = crate::client::converge::ConvergeContext {
                                    container_mgr: container_mgr_arc,
                                    headless_config,
                                    config: &config,
                                    dirs: &dirs,
                                    spt_client: &spt_client,
                                    forge: &forge,
                                    converging: &converging,
                                    db: &db_arc,
                                    client_states: None,
                                };
                                if let Err(e) = crate::client::converge::converge(&ctx).await {
                                    tracing::error!(err = %e, "Initial convergence failed");
                                }
                            }
                        }
                    }

                    let cancel_token = tokio_util::sync::CancellationToken::new();
                    let supervisor = crate::client::supervisor::ClientSupervisor::new(
                        container_mgr_arc.as_ref().clone(),
                        Arc::new(dirs.clone()),
                        spt_client,
                        Arc::clone(&config_arc),
                        config_path.clone(),
                        Arc::clone(&db_arc),
                        Arc::clone(&converging),
                        cancel_token,
                    );

                    let states = supervisor.state();
                    supervisor.run();

                    let client_count = config
                        .headless
                        .as_ref()
                        .map(|h| h.client_count())
                        .unwrap_or(0);
                    tracing::info!(
                        "ClientSupervisor started (managing {client_count} headless client(s))"
                    );
                    Some(states)
                }
                Err(e) => {
                    let has_clients = config
                        .headless
                        .as_ref()
                        .is_some_and(|h| h.client_count() > 0);
                    if has_clients {
                        tracing::error!(err = %e, "Failed to create SPT client — supervisor not started");
                        return Err(e);
                    }
                    tracing::warn!(err = %e, "Failed to create SPT client — supervisor not started");
                    None
                }
            }
        } else {
            if config
                .headless
                .as_ref()
                .is_some_and(|h| h.client_count() > 0)
            {
                tracing::warn!(
                    "Headless clients configured but Podman unavailable — supervisor not started"
                );
            }
            None
        }
    } else {
        None
    };

    // Generate API token file
    let api_token = crate::web::api_auth::generate_api_token(
        &dirs,
        &config.web_bind,
        config.web_port,
        config.tls_enabled,
    )
    .context("failed to generate API token")?;

    let on_exit = config.on_exit.clone();
    let teardown_mgr = container_mgr.clone();

    let server_future = crate::web::start_server(
        crate::web::ServerContext {
            config,
            config_handle: config_arc,
            config_path,
            db: db_arc,
            forge,
            dirs,
            spt_info,
            log_broadcast: Arc::clone(&log_broadcast),
            reload_handles: Arc::new(reload_handles),
            container_mgr,
            client_states,
            converging,
            fika_installed,
            log_level_counts: Arc::clone(&log_level_counts),
        },
        api_token,
    );

    // Actix-web handles SIGINT/SIGTERM internally. For SIGHUP, we race
    // the server future against the signal — dropping the future triggers
    // actix's cleanup. When on_exit is Nothing, skip the signal listener
    // entirely so there's zero overhead.
    let server_result = if on_exit != crate::config::OnExit::Nothing {
        let mut sighup = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup())
            .expect("failed to register SIGHUP handler");
        tokio::select! {
            result = server_future => result,
            _ = sighup.recv() => {
                tracing::info!("received SIGHUP, shutting down");
                Ok(())
            }
        }
    } else {
        server_future.await
    };

    // Shutdown log writer before tearing down containers
    log_writer_shutdown.shutdown().await;

    if let Some(ref mgr) = teardown_mgr {
        teardown_containers(mgr, &on_exit).await;
    }

    server_result
}

async fn teardown_containers(
    container_mgr: &crate::container::ContainerManager,
    on_exit: &crate::config::OnExit,
) {
    use crate::config::OnExit;

    if *on_exit == OnExit::Nothing {
        return;
    }

    tracing::info!(mode = %on_exit, "tearing down managed containers");

    let containers = match container_mgr
        .detect_containers_by_label("managed-by", "quma")
        .await
    {
        Ok(c) => c,
        Err(e) => {
            tracing::error!(err = %e, "failed to discover managed containers for teardown");
            return;
        }
    };

    if containers.is_empty() {
        tracing::debug!("no managed containers found");
        return;
    }

    for name in &containers {
        let result = match on_exit {
            OnExit::Stop => {
                tracing::info!(container = %name, "stopping container");
                container_mgr.stop(name).await
            }
            OnExit::Remove => {
                tracing::info!(container = %name, "removing container");
                container_mgr.remove_container(name).await
            }
            OnExit::Nothing => return,
        };
        if let Err(e) = result {
            tracing::warn!(container = %name, err = %e, "container teardown failed");
        }
    }

    tracing::info!(count = containers.len(), "container teardown complete");
}
