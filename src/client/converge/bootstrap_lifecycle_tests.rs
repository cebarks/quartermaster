//! Bootstrap and lifecycle regressions: real orchestration/FUSE, fake transports.
#![allow(clippy::unwrap_used)]

use super::*;

fn rename_service(
    f: &crate::headless::exclusions::test_support::Fixture,
    dirs: &QumaDirs,
) -> crate::headless::service::HeadlessService {
    let states = vec![crate::client::ClientState {
        index: 1,
        container_name: "fika-headless-1".into(),
        container_status: crate::client::ContainerStatus::Running,
        fika_status: None,
        players: vec![],
        cpu_percent: None,
        memory_mb: None,
        restart_count: 0,
        last_restart: None,
        health: crate::client::ClientHealth::Down,
        restarting: false,
        consecutive_failures: 0,
        first_seen: chrono::Utc::now(),
        manually_stopped: false,
        profile_id: Some("profile".into()),
        prev_fika_status: None,
    }];
    let config = Config {
        server_container: Some("spt-server".into()),
        headless: Some(HeadlessConfig::default()),
        ..Default::default()
    };
    let (events, _) = tokio::sync::broadcast::channel(8);
    crate::headless::service::HeadlessService::new(
        f.manager.clone(),
        Arc::new(parking_lot::RwLock::new(config)),
        dirs.config_path(),
        Arc::new(Mutex::new(())),
        Arc::new(dirs.clone()),
        f.db.clone(),
        Default::default(),
        Arc::new(tokio::sync::RwLock::new(states)),
        None,
        Arc::new(Mutex::new(())),
        ForgeClient::new().unwrap(),
        events,
    )
}

#[test]
fn first_boot_failure_captures_logs_and_cleans_only_owned_container() {
    for case in ["unit1b-boot-exit", "unit1b-boot-logs-fail"] {
        crate::headless::exclusions::test_support::run(
            "client::converge::bootstrap_lifecycle_tests::first_boot_failure_captures_logs_and_cleans_only_owned_container",
            case,
            |f| async move {
                let unknown = f.dirs.headless_upper(1).join("user-owned-file");
                std::fs::write(&unknown, b"keep private data").unwrap();
                let base = f.dirs.headless_base.join("base-sentinel");
                std::fs::write(&base, b"keep clean base").unwrap();
                let config = Config::default();
                let hc = HeadlessConfig::default();
                let spt = SptClient::new("127.0.0.1", 1).unwrap();
                let forge = ForgeClient::new().unwrap();
                let converging = Default::default();
                let ctx = ConvergeContext {
                    container_mgr: &f.manager, headless_config: &hc, config: &config,
                    dirs: &f.dirs, spt_client: &spt, forge: &forge, converging: &converging, db: &f.db,
                };
                let transition = crate::server_transition::acquire(&f.dirs).await.unwrap();
                let guard = crate::headless::exclusions::lifecycle::acquire(&f.dirs, 1).unwrap();
                let error = create_client_container(
                    &ctx, 1, Some("profile".into()), false, &NumaTopology::empty(), None,
                    guard, transition,
                ).await.unwrap_err();
                let message = format!("{error:#}");
                assert!(message.contains("exited before Fika generated config"), "original boot failure lost: {message}");
                if std::env::var("QUMA_TASK2_CASE").unwrap() == "unit1b-boot-exit" {
                    assert!(message.contains("owned-startup-failure"), "bounded startup logs missing: {message}");
                }
                assert!(!f.dirs.headless_overlay_mount(1).is_mounted().unwrap(), "failed boot left canonical host runtime mounted");
                assert_eq!(std::fs::read(unknown).unwrap(), b"keep private data");
                assert_eq!(std::fs::read(base).unwrap(), b"keep clean base");
                crate::server_transition::TransitionGuard::try_acquire(&f.dirs).unwrap();
                crate::headless::exclusions::lifecycle::acquire(&f.dirs, 1).unwrap();
            },
        );
    }
}

#[test]
fn first_boot_cleanup_failure_is_not_reported_as_a_clean_retry() {
    for case in [
        "unit1b-boot-stop-fail",
        "unit1b-boot-unmount-fail",
        "unit1b-boot-remove-fail",
    ] {
        crate::headless::exclusions::test_support::run(
            "client::converge::bootstrap_lifecycle_tests::first_boot_cleanup_failure_is_not_reported_as_a_clean_retry",
            case,
            |f| async move {
                let unknown = f.dirs.headless_upper(1).join("user-owned-file");
                std::fs::write(&unknown, b"keep private data").unwrap();
                let config = Config::default();
                let hc = HeadlessConfig::default();
                let spt = SptClient::new("127.0.0.1", 1).unwrap();
                let forge = ForgeClient::new().unwrap();
                let converging = Default::default();
                let ctx = ConvergeContext {
                    container_mgr: &f.manager, headless_config: &hc, config: &config,
                    dirs: &f.dirs, spt_client: &spt, forge: &forge, converging: &converging, db: &f.db,
                };
                let transition = crate::server_transition::acquire(&f.dirs).await.unwrap();
                let guard = crate::headless::exclusions::lifecycle::acquire(&f.dirs, 1).unwrap();
                let error = create_client_container(
                    &ctx, 1, Some("profile".into()), false, &NumaTopology::empty(), None,
                    guard, transition,
                ).await.unwrap_err();
                let message = format!("{error:#}");
                assert!(message.contains("exited before Fika generated config"), "original boot failure lost: {message}");
                assert!(message.contains("cleanup"), "cleanup failure hidden behind an apparent clean retry: {message}");
                assert!(message.contains("owned-startup-failure"), "diagnostics lost before cleanup failure: {message}");
                assert_eq!(std::fs::read(unknown).unwrap(), b"keep private data");
                let unmounted = !f.dirs.headless_overlay_mount(1).is_mounted().unwrap();
                assert_eq!(unmounted, std::env::var("QUMA_TASK2_CASE").unwrap() == "unit1b-boot-remove-fail");
            },
        );
    }
}

#[test]
fn rename_refuses_live_shared_and_base_targets_without_mutation() {
    crate::headless::exclusions::test_support::run(
        "client::converge::bootstrap_lifecycle_tests::rename_refuses_live_shared_and_base_targets_without_mutation",
        "unit1b-fika-live",
        |f| async move {
            for runtime in ["SPT_Runtime", "SPT"] {
                let runtime_dir = f.dirs.spt_server.join(runtime);
                std::fs::create_dir_all(&runtime_dir).unwrap();
                for shared in [true, false] {
                    let relative = format!("{runtime}/user/mods/fika-server/assets/configs/fika.jsonc");
                    let root = if shared { f.dirs.mod_overlay() } else { f.dirs.spt_server.clone() };
                    let path = root.join(&relative);
                    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                    let before = include_str!("../../../tests/fixtures/fika-2.4.2.jsonc");
                    std::fs::write(&path, before).unwrap();
                    let service = rename_service(&f, &f.dirs);
                    let result = service.rename(1, "new alias").await;
                    assert!(result.is_err(), "live shared/base Fika publication was allowed");
                    assert_eq!(std::fs::read_to_string(&path).unwrap(), before, "refused Fika publication changed bytes");
                    std::fs::remove_file(path).unwrap();
                }
                std::fs::remove_dir_all(runtime_dir).unwrap();
                if f.dirs.mod_overlay().join(runtime).exists() {
                    std::fs::remove_dir_all(f.dirs.mod_overlay().join(runtime)).unwrap();
                }
            }
        },
    );
}

#[test]
fn rename_private_or_mounted_target_allows_live_consumers() {
    crate::headless::exclusions::test_support::run(
        "client::converge::bootstrap_lifecycle_tests::rename_private_or_mounted_target_allows_live_consumers",
        "unit1b-fika-private-live",
        |f| async move {
            for runtime in ["SPT_Runtime", "SPT"] {
                let relative = format!("{runtime}/user/mods/fika-server/assets/configs/fika.jsonc");
                for mounted in [false, true] {
                    let base = f.dirs.spt_server.join(&relative);
                    let shared = f.dirs.mod_overlay().join(&relative);
                    let private = f.dirs.runtime_upper().join(&relative);
                    let document = include_str!("../../../tests/fixtures/fika-2.4.2.jsonc");
                    for (path, source) in [(&base, "base"), (&shared, "shared")] {
                        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                        std::fs::write(path, format!("// {source} comment\n{document}")).unwrap();
                    }
                    if !mounted {
                        std::fs::create_dir_all(private.parent().unwrap()).unwrap();
                        std::fs::write(&private, format!("// private comment\n{document}")).unwrap();
                    }
                    let before = [&base, &shared].map(|path| std::fs::read(path).unwrap());
                    if mounted {
                        f.dirs.spt_overlay().mount().unwrap();
                        assert_eq!(crate::fika::config::fika_config_path(&f.dirs).unwrap(), f.dirs.spt_runtime().join(&relative));
                    }
                    let result = rename_service(&f, &f.dirs).rename(1, "new alias").await;
                    // Unmount before assertions so failures cannot leave a fixture mount.
                    if mounted {
                        f.dirs.spt_overlay().unmount().unwrap();
                    }
                    result.unwrap();
                    let config = crate::fika::config::read_fika_config(&private).unwrap();
                    assert_eq!(config.headless.profiles.aliases.get("profile").map(String::as_str), Some("new alias"));
                    let comment = if mounted { "// shared comment" } else { "// private comment" };
                    assert!(std::fs::read_to_string(&private).unwrap().contains(comment));
                    assert_eq!([&base, &shared].map(|path| std::fs::read(path).unwrap()), before);
                    for path in [base, shared, private] {
                        std::fs::remove_file(path).unwrap();
                    }
                }
                for root in [f.dirs.spt_server.clone(), f.dirs.mod_overlay(), f.dirs.runtime_upper()] {
                    std::fs::remove_dir_all(root.join(runtime)).unwrap();
                }
            }
        },
    );
}

#[test]
fn rename_legacy_is_publication_and_refuses_live_consumers() {
    crate::headless::exclusions::test_support::run(
        "client::converge::bootstrap_lifecycle_tests::rename_legacy_is_publication_and_refuses_live_consumers",
        "unit1b-fika-legacy-live",
        |f| async move {
            let dirs = QumaDirs::from_legacy(f.dirs.root.clone());
            for runtime in ["SPT_Runtime", "SPT"] {
                let path = dirs.spt_server.join(format!("{runtime}/user/mods/fika-server/assets/configs/fika.jsonc"));
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                let before = include_str!("../../../tests/fixtures/fika-2.4.2.jsonc");
                std::fs::write(&path, before).unwrap();
                let result = rename_service(&f, &dirs).rename(1, "new alias").await;
                assert!(result.is_err(), "legacy backing write bypassed publication authority");
                assert_eq!(std::fs::read_to_string(path).unwrap(), before);
                std::fs::remove_dir_all(dirs.spt_server.join(runtime)).unwrap();
            }
        },
    );
}
