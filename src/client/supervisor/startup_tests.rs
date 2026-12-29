#![allow(clippy::unwrap_used)]

use super::*;
use crate::headless::exclusions::test_support::{self, Fixture, OwnedManifest};

fn startup_supervisor(
    f: &Fixture,
    server: &OwnedManifest,
    headless: HeadlessConfig,
) -> ClientSupervisor {
    let config = Config {
        server_host: Some("127.0.0.1".into()),
        server_port: Some(server.port),
        headless: Some(headless),
        ..Config::default()
    };
    let path = f.dirs.config_path();
    config.save(&path).unwrap();
    ClientSupervisor::new(
        f.manager.clone(),
        Arc::new(f.dirs.clone()),
        SptClient::new("127.0.0.1", server.port).unwrap(),
        Arc::new(parking_lot::RwLock::new(
            Config::load_with_env(&path).unwrap(),
        )),
        path,
        f.db.clone(),
        Default::default(),
        CancellationToken::new(),
    )
}

fn starts(f: &Fixture) -> usize {
    std::fs::read_to_string(f.dirs.root.join("docker-requests.log"))
        .unwrap_or_default()
        .lines()
        .filter(|l| l.starts_with("POST ") && l.contains("/start "))
        .count()
}

#[test]
fn auto_bootstraps_existing_stopped_client() {
    run_startup(
        "auto_bootstraps_existing_stopped_client",
        "diagnostic-publication-startup-auto",
    );
}

#[test]
fn preparation_failures_exhaust_attempt_budget() {
    run_startup(
        "preparation_failures_exhaust_attempt_budget",
        "diagnostic-publication-startup-fail-budget",
    );
}

#[test]
fn stale_running_tick_cannot_erase_given_up() {
    test_support::run(
        "client::supervisor::startup_tests::stale_running_tick_cannot_erase_given_up",
        "diagnostic-publication-startup-stale",
        |f| async move {
            let mut server =
                OwnedManifest::start_for_supervisor(Arc::new(true.into()), Arc::new(true.into()));
            let sup = Arc::new(startup_supervisor(
                &f,
                &server,
                HeadlessConfig {
                    restart_policy: RestartPolicy::Auto,
                    clients: vec![crate::config::HeadlessClientDef::default()],
                    max_restart_attempts: 2,
                    restart_backoff_cap: 0,
                    ..Default::default()
                },
            ));
            sup.tick().await.unwrap();
            assert!(sup.watcher_handles.read().await.contains_key(&1));
            f.db.lock()
                .conn()
                .execute("DROP TABLE mod_groups", [])
                .unwrap();
            let root = &f.dirs.root;
            std::fs::write(root.join("hold-stats"), b"").unwrap();
            let tick = tokio::spawn({
                let sup = sup.clone();
                async move { sup.tick().await }
            });
            tokio::time::timeout(Duration::from_secs(6), async {
                while !root.join("stats-parked").exists() {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                std::fs::write(root.join("release-exit"), b"").unwrap();
                while sup.watcher_handles.read().await.contains_key(&1) {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("running stats must remain parked through watcher retirement");
            assert_eq!(sup.state.read().await[0].health, ClientHealth::GivenUp);
            std::fs::write(root.join("release-stats"), b"").unwrap();
            tick.await.unwrap().unwrap();
            let states = sup.state.read().await;
            assert_eq!(
                states[0].consecutive_failures, 2,
                "pre-exit observation erased the failed-start budget"
            );
            assert_eq!(states[0].health, ClientHealth::GivenUp);
            drop(states);
            assert!(!sup.watcher_handles.read().await.contains_key(&1));
            sup.cancel_token.cancel();
            server.stop_join().unwrap();
            println!("STALE_TICK_OBSERVED");
        },
    );
}

#[test]
fn inflight_observation_cannot_readmit_removed_client() {
    test_support::run(
        "client::supervisor::startup_tests::inflight_observation_cannot_readmit_removed_client",
        "diagnostic-publication-startup-scale-zero",
        |f| async move {
            let mut server =
                OwnedManifest::start_for_supervisor(Arc::new(true.into()), Arc::new(true.into()));
            let sup = Arc::new(startup_supervisor(
                &f,
                &server,
                HeadlessConfig {
                    clients: vec![Default::default()],
                    restart_policy: RestartPolicy::Auto,
                    ..Default::default()
                },
            ));
            std::fs::write(f.dirs.root.join("hold-stats"), b"").unwrap();
            let tick = tokio::spawn({
                let sup = sup.clone();
                async move { sup.tick().await }
            });
            tokio::time::timeout(Duration::from_secs(5), async {
                while !f.dirs.root.join("stats-parked").exists() {
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
            })
            .await
            .unwrap();
            sup.config
                .write()
                .headless
                .as_mut()
                .unwrap()
                .clients
                .clear();
            sup.config.read().save(&sup.config_path).unwrap();
            std::fs::write(f.dirs.root.join("release-stats"), b"").unwrap();
            tick.await.unwrap().unwrap();
            assert!(
                sup.state.read().await.is_empty(),
                "pre-scale observation reinserted removed client state"
            );
            assert!(sup.watcher_handles.read().await.is_empty());
            assert!(sup.startup_pending.read().await.is_empty());
            sup.cancel_token.cancel();
            server.stop_join().unwrap();
            println!("INFLIGHT_SCALE_OBSERVED");
        },
    );
}

#[test]
fn accepted_stop_is_session_local_while_waiting_for_mods() {
    run_startup(
        "accepted_stop_is_session_local_while_waiting_for_mods",
        "diagnostic-publication-startup-manual-stop",
    );
}

#[test]
fn clean_exit_after_boot_restarts_without_another_tick() {
    run_startup(
        "clean_exit_after_boot_restarts_without_another_tick",
        "diagnostic-publication-startup-clean-exit",
    );
}

#[test]
fn busy_authority_then_unavailable_mods_preserve_budget() {
    for case in [
        "diagnostic-publication-startup-busy-transition",
        "diagnostic-publication-startup-busy-client",
    ] {
        run_startup("busy_authority_then_unavailable_mods_preserve_budget", case);
    }
}

#[test]
fn manual_environment_overrides_auto_file() {
    run_startup(
        "manual_environment_overrides_auto_file",
        "diagnostic-publication-startup-env-manual",
    );
}

#[test]
fn incomplete_or_transitional_inspections_retain_candidate() {
    run_startup(
        "incomplete_or_transitional_inspections_retain_candidate",
        "diagnostic-publication-startup-unknown",
    );
}

#[test]
fn exit_uses_policy_reloaded_while_waiting() {
    run_startup(
        "exit_uses_policy_reloaded_while_waiting",
        "diagnostic-publication-startup-policy-reload",
    );
}

#[test]
fn exit_during_convergence_defers_without_repeating_docker_wait() {
    run_startup(
        "exit_during_convergence_defers_without_repeating_docker_wait",
        "diagnostic-publication-startup-converging-exit",
    );
}

#[test]
fn deferred_owner_retires_on_stop_or_removal_without_reseeding() {
    for suffix in ["stop", "absent", "zero"] {
        let case = format!("diagnostic-publication-startup-deferred-{suffix}");
        if std::env::var("QUMA_TASK2_CASE").is_ok_and(|child| child != case) {
            continue;
        }
        run_startup(
            "deferred_owner_retires_on_stop_or_removal_without_reseeding",
            &case,
        );
    }
}

#[test]
fn config_changes_during_preparation_prevent_start() {
    for case in [
        "diagnostic-publication-startup-prestart-manual",
        "diagnostic-publication-startup-prestart-absent",
    ] {
        if std::env::var("QUMA_TASK2_CASE").is_ok_and(|child| child != case) {
            continue;
        }
        run_startup("config_changes_during_preparation_prevent_start", case);
    }
}

#[test]
fn convergence_during_readiness_defers_preparation() {
    run_startup(
        "convergence_during_readiness_defers_preparation",
        "diagnostic-publication-startup-prep-converge",
    );
}

#[test]
fn cancelling_owner_finishes_state_cleanup_before_retirement() {
    run_startup(
        "cancelling_owner_finishes_state_cleanup_before_retirement",
        "diagnostic-publication-startup-cancel-owner",
    );
}

#[test]
fn competing_guarded_start_is_not_repeated() {
    run_startup(
        "competing_guarded_start_is_not_repeated",
        "diagnostic-publication-startup-competing",
    );
}

pub(super) async fn hold_wait_error_for_reconfiguration(dirs: &crate::dirs::QumaDirs, index: u32) {
    if index == 2
        && std::env::var("QUMA_TASK2_CASE").as_deref()
            == Ok("diagnostic-publication-startup-shrink")
    {
        std::fs::write(dirs.root.join("old-owner-held"), b"").unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while !dirs.root.join("retire-owner").exists() {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
        .await
        .expect("owner retirement barrier never released");
    }
}

#[test]
fn partial_shrink_reexpand_keeps_old_owner_until_retirement() {
    test_support::run("client::supervisor::startup_tests::partial_shrink_reexpand_keeps_old_owner_until_retirement", "diagnostic-publication-startup-shrink", |f| async move {
        let mut server = OwnedManifest::start_for_supervisor(Arc::new(true.into()),Arc::new(true.into()));
        let sup = startup_supervisor(&f,&server,HeadlessConfig { clients: vec![Default::default();2], restart_policy: RestartPolicy::Auto, ..Default::default() });
        sup.tick().await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), async { while !f.dirs.root.join("old-owner-held").exists() { tokio::time::sleep(Duration::from_millis(2)).await; } }).await.unwrap();
        for n in [1,2] {
            let mut cfg = sup.config.read().clone();
            cfg.headless.as_mut().unwrap().clients.resize(n, Default::default());
            cfg.save(&sup.config_path).unwrap();
            sup.tick().await.unwrap();
            let handles = sup.watcher_handles.read().await;
            assert!(!handles[&1].is_cancelled());
            assert!(handles[&2].is_cancelled(), "cancelled old owner was prematurely replaced");
        }
        std::fs::write(f.dirs.root.join("retire-owner"),b"").unwrap();
        // The old owner is already cancelled. It must not sleep through its
        // first one-second Docker error backoff after releasing the barrier.
        tokio::time::timeout(Duration::from_millis(750), async {
            while sup.watcher_handles.read().await.contains_key(&2) {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        }).await.expect("cancelled owner slept through wait-stream error backoff");
        sup.tick().await.unwrap();
        assert!(!sup.watcher_handles.read().await[&2].is_cancelled());
        tokio::time::timeout(Duration::from_secs(5),async { while std::fs::read_to_string(f.dirs.root.join("docker-requests.log")).unwrap().matches("/fika-headless-2/wait").count() != 2 { tokio::time::sleep(Duration::from_millis(2)).await; } }).await.unwrap();
        sup.cancel_token.cancel();
        server.stop_join().unwrap();
        println!("SHRINK_OWNERS_OBSERVED");
    });
}

fn run_startup(name: &str, case: &str) {
    let full_name = format!("client::supervisor::startup_tests::{name}");
    let fail_policy = case.ends_with("fail-budget");
    let manual_stop = case.ends_with("manual-stop");
    test_support::run(&full_name, case, |f| async move {
        let mods_ready = Arc::new(AtomicBool::new(!manual_stop));
        let mut server =
            OwnedManifest::start_for_supervisor(Arc::new(true.into()), mods_ready.clone());
        test_support::seed_publication(&f.dirs);
        let queue = f.dirs.root.join("queue");
        std::fs::create_dir_all(&queue).unwrap();
        std::fs::write(queue.join("queued.txt"), b"queued sentinel\n").unwrap();
        let convergence_exit = case.ends_with("converging-exit");
        let prep_converge = case.ends_with("prep-converge");
        let policy_reload = case.ends_with("policy-reload") || convergence_exit || prep_converge;
        let mut supervisor = startup_supervisor(
            &f,
            &server,
            HeadlessConfig {
                restart_policy: if policy_reload {
                    RestartPolicy::Manual
                } else {
                    RestartPolicy::Auto
                },
                max_restart_attempts: 2,
                restart_backoff_cap: 0,
                clients: vec![crate::config::HeadlessClientDef::default()],
                ..HeadlessConfig::default()
            },
        );
        assert!(supervisor.spt_client.ping().await.unwrap().ok);
        if case.ends_with("env-manual") {
            for _ in 0..2 {
                supervisor.tick().await.unwrap();
                assert_eq!(
                    supervisor.headless_config().unwrap().restart_policy,
                    RestartPolicy::Manual
                );
                assert!(supervisor.watcher_handles.read().await.is_empty());
                assert_eq!(starts(&f), 0);
            }
            server.stop_join().unwrap();
            println!("MANUAL_POLICY_OBSERVED");
            return;
        }
        if case.ends_with("-unknown") {
            use serde_json::json;
            let path = f.dirs.root.join("inspect-state.json");
            for state in [
                json!(null),
                json!({}),
                json!({"Status":"exited", "Running":false}),
                json!({"Status":"running","Running":false,"Pid":0,"Paused":false,"Restarting":false}),
                json!({"Status":"paused","Running":true,"Pid":123,"Paused":true,"Restarting":false}),
                json!({"Status":"restarting","Running":false,"Pid":0,"Paused":false,"Restarting":true}),
                json!({"Status":"removing"}),
                json!({"Status":"dead"}),
            ] {
                std::fs::write(&path, serde_json::to_vec(&state).unwrap()).unwrap();
                supervisor.tick().await.unwrap();
                let states = supervisor.state.read().await;
                assert_eq!(
                    states[0].container_status,
                    ContainerStatus::Unknown,
                    "{state}"
                );
                assert_eq!(states[0].consecutive_failures, 0);
                assert!(supervisor.watcher_handles.read().await.is_empty());
            }
            std::fs::remove_file(path).unwrap();
        }
        if manual_stop {
            use crate::headless::service::{HeadlessService, LifecycleAction};
            assert!(supervisor.spt_client.loaded_server_mods().await.is_err());
            supervisor.tick().await.unwrap();
            assert!(supervisor.watcher_handles.read().await.is_empty());
            let svc = HeadlessService::new(
                f.manager.clone(),
                supervisor.config.clone(),
                supervisor.config_path.clone(),
                Default::default(),
                supervisor.dirs.clone(),
                f.db.clone(),
                supervisor.converging.clone(),
                supervisor.state(),
                None,
                Default::default(),
                crate::forge::client::ForgeClient::new().unwrap(),
                tokio::sync::broadcast::channel(8).0,
            );
            svc.client_lifecycle(1, LifecycleAction::Stop)
                .await
                .unwrap();
            mods_ready.store(true, Ordering::SeqCst);
            supervisor.tick().await.unwrap();
            assert!(supervisor.state.read().await[0].manually_stopped);
            assert!(supervisor.watcher_handles.read().await.is_empty());
            assert_eq!(starts(&f), 0);
            drop(svc);
            let persisted = Config::load_with_env(&supervisor.config_path).unwrap();
            supervisor.cancel_token.cancel();
            supervisor = ClientSupervisor::new(
                f.manager.clone(),
                supervisor.dirs.clone(),
                SptClient::new("127.0.0.1", server.port).unwrap(),
                Arc::new(parking_lot::RwLock::new(persisted)),
                supervisor.config_path.clone(),
                f.db.clone(),
                Default::default(),
                CancellationToken::new(),
            );
        }
        supervisor.spt_client.loaded_server_mods().await.unwrap();
        assert_eq!(starts(&f), 0);
        if fail_policy {
            f.db.lock()
                .conn()
                .execute("DROP TABLE mod_groups", [])
                .unwrap();
        }
        let deferred = case.contains("-deferred-");
        let transition =
            if case.ends_with("busy-transition") || case.ends_with("cancel-owner") || deferred {
                Some(crate::server_transition::acquire(&f.dirs).await.unwrap())
            } else {
                None
            };
        let client = if case.ends_with("busy-client") {
            Some(crate::headless::exclusions::lifecycle::acquire(&f.dirs, 1).unwrap())
        } else {
            None
        };
        let competing = if case.ends_with("competing") {
            Some(test_support::preparation_guard(&f.dirs, 1).unwrap())
        } else {
            None
        };
        let prestart = case.contains("-prestart-");
        if prestart {
            std::fs::write(f.dirs.root.join("hold-prestart-manifest"), b"").unwrap();
        }
        supervisor.tick().await.unwrap();
        if deferred {
            tokio::time::timeout(Duration::from_secs(5), async {
                while !supervisor.state.read().await[0].restarting {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("candidate must already have a recovery owner");
            let owner = supervisor.watcher_handles.read().await[&1].clone();
            assert!(!owner.is_cancelled());
            let original = supervisor.config.read().clone();
            if case.ends_with("-stop") {
                use crate::headless::service::{HeadlessService, LifecycleAction};
                mods_ready.store(false, Ordering::SeqCst);
                drop(transition);
                tokio::time::timeout(Duration::from_secs(5), async {
                    while server.unavailable_mod_probes.load(Ordering::SeqCst) == 0 {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                })
                .await
                .unwrap();
                // Acquire both authorities once to witness that the refused probe finished.
                tokio::time::timeout(Duration::from_millis(900), async {
                    loop {
                        match test_support::preparation_guard(&f.dirs, 1) {
                            Ok(guard) => {
                                drop(guard);
                                break;
                            }
                            Err(e)
                                if e.chain().any(|c| {
                                    matches!(
                                        c.downcast_ref::<std::fs::TryLockError>(),
                                        Some(std::fs::TryLockError::WouldBlock)
                                    )
                                }) =>
                            {
                                tokio::task::yield_now().await
                            }
                            Err(e) => panic!("unexpected authority error: {e:#}"),
                        }
                    }
                })
                .await
                .expect("watcher did not release authority during deferral");
                let svc = HeadlessService::new(
                    f.manager.clone(),
                    supervisor.config.clone(),
                    supervisor.config_path.clone(),
                    Default::default(),
                    supervisor.dirs.clone(),
                    f.db.clone(),
                    supervisor.converging.clone(),
                    supervisor.state(),
                    None,
                    Default::default(),
                    crate::forge::client::ForgeClient::new().unwrap(),
                    tokio::sync::broadcast::channel(8).0,
                );
                svc.client_lifecycle(1, LifecycleAction::Stop)
                    .await
                    .unwrap();
                assert!(supervisor.state.read().await[0].manually_stopped);
                mods_ready.store(true, Ordering::SeqCst);
            } else {
                let mut changed = original.clone();
                if case.ends_with("absent") {
                    changed.headless = None;
                } else {
                    changed.headless.as_mut().unwrap().clients.clear();
                }
                changed.save(&supervisor.config_path).unwrap();
                supervisor.tick().await.unwrap();
                assert!(owner.is_cancelled());
                assert!(supervisor.state.read().await.is_empty());
                drop(transition);
            }
            tokio::time::timeout(Duration::from_secs(5), async {
                while supervisor.watcher_handles.read().await.contains_key(&1) {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("old watcher did not retire");
            original.save(&supervisor.config_path).unwrap();
            supervisor.tick().await.unwrap();
            assert!(supervisor.startup_pending.read().await.is_empty());
            assert!(supervisor.watcher_handles.read().await.is_empty());
            assert_eq!(starts(&f), 0);
            assert_eq!(server.request_count(), 0);
            server.stop_join().unwrap();
            println!("DEFERRED_OWNER_RETIRED");
            return;
        }
        if prestart {
            tokio::time::timeout(Duration::from_secs(5), async {
                while !f.dirs.root.join("prestart-manifest-held").exists() {
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
            })
            .await
            .expect("guarded preparation never requested manifest");
            let original = supervisor.config.read().clone();
            {
                let mut config = supervisor.config.write();
                if case.ends_with("absent") {
                    config.headless = None;
                } else {
                    config.headless.as_mut().unwrap().restart_policy = RestartPolicy::Manual;
                }
                config.save(&supervisor.config_path).unwrap();
            }
            std::fs::write(f.dirs.root.join("release-prestart-manifest"), b"").unwrap();
            tokio::time::timeout(Duration::from_secs(5), async {
                while supervisor.watcher_handles.read().await.contains_key(&1) {
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
            })
            .await
            .expect("ineligible watcher did not retire");
            assert_eq!(server.request_count(), 1);
            assert_eq!(starts(&f), 0);
            supervisor.tick().await.unwrap();
            if case.ends_with("absent") {
                assert!(supervisor.state.read().await.is_empty());
            }
            original.save(&supervisor.config_path).unwrap();
            supervisor.tick().await.unwrap();
            assert!(supervisor.startup_pending.read().await.is_empty());
            assert!(supervisor.watcher_handles.read().await.is_empty());
            assert_eq!(starts(&f), 0);
            server.stop_join().unwrap();
            println!("PRESTART_RECHECK_OBSERVED");
            return;
        }
        if let Some(guard) = competing {
            tokio::time::timeout(Duration::from_secs(5), async {
                while !supervisor.state.read().await[0].restarting {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("bootstrap watcher must already be handling the stopped client");
            crate::headless::exclusions::lifecycle::start_locked(
                &f.manager,
                &f.dirs,
                &supervisor.spt_client,
                &f.db,
                1,
                guard,
            )
            .await
            .unwrap();
            tokio::time::timeout(Duration::from_secs(5), async {
                while !f.dirs.root.join("watching-competitor").exists() {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("watcher failed to recognize competitor's successful guarded start");
            let state = supervisor.state.read().await;
            assert!(!state[0].restarting);
            assert_eq!(state[0].restart_count, 0);
            assert_eq!(state[0].consecutive_failures, 0);
            assert_eq!(starts(&f), 1);
            assert_eq!(server.request_count(), 1);
            supervisor.cancel_token.cancel();
            server.stop_join().unwrap();
            println!("STARTUP_AUTO_OBSERVED");
            return;
        }
        if policy_reload {
            tokio::time::timeout(Duration::from_secs(5), async {
                while !f.dirs.root.join("wait-pending").exists() {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("watcher must already be waiting under Manual");
            let mut cfg = supervisor.config.read().clone();
            cfg.headless.as_mut().unwrap().restart_policy = RestartPolicy::Auto;
            cfg.save(&supervisor.config_path).unwrap();
            supervisor.tick().await.unwrap();
            assert_eq!(starts(&f), 0);
            supervisor
                .converging
                .store(convergence_exit, Ordering::Release);
            if prep_converge {
                std::fs::write(f.dirs.root.join("hold-recovery-probe"), b"").unwrap();
            }
            std::fs::write(f.dirs.root.join("release-exit"), b"").unwrap();
            if prep_converge {
                tokio::time::timeout(Duration::from_secs(5), async {
                    while !f.dirs.root.join("recovery-probe-held").exists() {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                })
                .await
                .expect("recovery readiness not reached");
                supervisor.converging.store(true, Ordering::Release);
                std::fs::write(f.dirs.root.join("release-recovery-probe"), b"").unwrap();
                tokio::time::sleep(Duration::from_millis(1250)).await;
                assert_eq!(
                    server.request_count(),
                    0,
                    "preparation fetched manifest during convergence"
                );
                assert_eq!(starts(&f), 0);
                supervisor.converging.store(false, Ordering::Release);
            }
            if convergence_exit {
                tokio::time::timeout(Duration::from_secs(5), async {
                    while !supervisor.state.read().await[0].restarting {
                        assert!(!f.dirs.root.join("repeated-stopped-wait").exists(), "watcher requested another exit for the same stopped container during convergence");
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                }).await.expect("exit not retained for deferred recovery");
                assert_eq!(starts(&f), 0);
                assert_eq!(supervisor.state.read().await[0].consecutive_failures, 0);
                supervisor.converging.store(false, Ordering::Release);
            }
        }
        if case.ends_with("cancel-owner") {
            tokio::time::timeout(Duration::from_secs(5), async {
                while !supervisor.state.read().await[0].restarting {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("expected an active recovery owner");
            // Hold a reader so the retiring actor cannot finish its state write.
            let states = supervisor.state.read().await;
            supervisor.cancel_token.cancel();
            let retired = async {
                while supervisor.watcher_handles.read().await.contains_key(&1) {
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
            };
            assert!(
                tokio::time::timeout(Duration::from_millis(250), retired)
                    .await
                    .is_err(),
                "watcher registration retired while its recovery cleanup was still blocked"
            );
            drop(states);
            tokio::time::timeout(Duration::from_secs(5), async {
                while supervisor.watcher_handles.read().await.contains_key(&1) {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("watcher did not retire after releasing state reader");
            assert!(!supervisor.state.read().await[0].restarting);
            assert_eq!(starts(&f), 0);
            server.stop_join().unwrap();
            println!("CANCEL_OWNER_OBSERVED");
            return;
        }
        if transition.is_some() || client.is_some() {
            tokio::time::timeout(Duration::from_secs(6), async {
                while !supervisor.state.read().await[0].restarting {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("watcher failed to enter recovery");
            // Hold authority beyond two one-second deferrals, not as a witness of success:
            // successful progress must still be proven by two later HTTPS probes and Start.
            tokio::time::sleep(Duration::from_millis(2200)).await;
            assert_eq!(supervisor.state.read().await[0].consecutive_failures, 0);
            assert!(supervisor.watcher_handles.read().await.contains_key(&1));
            mods_ready.store(false, Ordering::SeqCst);
            drop((transition, client));
            tokio::time::timeout(Duration::from_secs(6), async {
                while server.unavailable_mod_probes.load(Ordering::SeqCst) < 2 {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("expected repeated pre-preparation readiness checks");
            assert_eq!(server.request_count(), 0);
            assert_eq!(starts(&f), 0);
            assert_eq!(supervisor.state.read().await[0].consecutive_failures, 0);
            // Both authorities are available while the admitted watcher waits for SPT.
            // The server counts a probe before the client receives the 503. Wait for
            // the actual lock release, not merely the server's observation of a request.
            let guard = tokio::time::timeout(Duration::from_millis(900), async {
                loop {
                    match test_support::preparation_guard(&f.dirs, 1) {
                        Ok(guard) => break guard,
                        Err(e)
                            if matches!(
                                e.downcast_ref::<std::fs::TryLockError>(),
                                Some(std::fs::TryLockError::WouldBlock)
                            ) =>
                        {
                            tokio::time::sleep(Duration::from_millis(5)).await
                        }
                        Err(e) => panic!("unexpected authority probe failure: {e:#}"),
                    }
                }
            })
            .await
            .expect("watcher retained authority across its one-second deferred wait");
            drop(guard);
            mods_ready.store(true, Ordering::SeqCst);
        }
        if fail_policy {
            tokio::time::timeout(Duration::from_secs(6), async {
                while supervisor.watcher_handles.read().await.contains_key(&1) {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("watcher did not retire after bounded policy failures");
            let states = supervisor.state.read().await;
            assert_eq!(
                states[0].consecutive_failures, 2,
                "a failed guarded start must consume one attempt, not abandon recovery"
            );
            assert_eq!(states[0].health, ClientHealth::GivenUp);
            drop(states);
            supervisor.tick().await.unwrap();
            assert_eq!(starts(&f), 0);
            assert!(!supervisor.watcher_handles.read().await.contains_key(&1));
            server.stop_join().unwrap();
            println!("STARTUP_BUDGET_OBSERVED");
            return;
        }
        if !policy_reload {
            assert_eq!(
                supervisor.state.read().await[0].container_status,
                ContainerStatus::Stopped
            );
        }
        tokio::time::timeout(Duration::from_secs(6), async {
            while starts(&f) == 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("ready SPT and existing stopped client under Auto: no guarded Start request");
        assert_eq!(starts(&f), 1);
        tokio::time::timeout(Duration::from_secs(6), async {
            while supervisor.state.read().await[0].restart_count != 1 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("watcher did not acknowledge the successful start");
        if case.ends_with("clean-exit") {
            std::fs::write(f.dirs.root.join("release-exit"), b"").unwrap();
            tokio::time::timeout(Duration::from_secs(6), async {
                while supervisor.state.read().await[0].restart_count != 2 {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("a clean exit must produce a second guarded start without another tick");
            assert_eq!(starts(&f), 2);
            assert_eq!(supervisor.watcher_handles.read().await.len(), 1);
        }
        supervisor.cancel_token.cancel();
        server.stop_join().unwrap();
        println!("STARTUP_AUTO_OBSERVED");
    });
}
