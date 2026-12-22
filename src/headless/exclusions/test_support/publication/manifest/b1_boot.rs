use super::certification_fixture;
use crate::{
    config::{Config, HeadlessConfig},
    headless::b1::{self, bootstrap, mount},
};
use std::{
    fs,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc,
    },
};
use wiremock::{
    matchers::{method, path_regex},
    Mock, Request, ResponseTemplate,
};

#[derive(Clone, Copy, PartialEq)]
enum CreationRecovery {
    None,
    Recorded,
    Reviewed,
    PreDispatch,
    LegacyReserved,
    PreDispatchRegistryConflict,
    PreDispatchChangedOptions,
    PreDispatchMarkedDispatched,
}

#[tokio::test]
async fn b1_review_bootstrap_pre_dispatch_retries_exact_attempt_and_preserves_roots() {
    exercise_boot(CreationRecovery::PreDispatch, ConfigScenario::Complete).await;
}

#[tokio::test]
async fn b1_review_bootstrap_legacy_reservation_without_id_remains_ambiguous() {
    exercise_boot(CreationRecovery::LegacyReserved, ConfigScenario::Complete).await;
}

#[tokio::test]
async fn b1_review_bootstrap_pre_dispatch_retry_never_overwrites_existing_registry() {
    exercise_boot(
        CreationRecovery::PreDispatchRegistryConflict,
        ConfigScenario::Complete,
    )
    .await;
}

#[tokio::test]
async fn b1_review_bootstrap_pre_dispatch_rejects_changed_create_environment() {
    exercise_boot(
        CreationRecovery::PreDispatchChangedOptions,
        ConfigScenario::Complete,
    )
    .await;
}

#[tokio::test]
async fn b1_review_bootstrap_retry_proof_does_not_reauthorize_dispatch_ambiguity() {
    exercise_boot(
        CreationRecovery::PreDispatchMarkedDispatched,
        ConfigScenario::Complete,
    )
    .await;
}

#[tokio::test]
async fn b1_boot_create_then_explicit_resume_uses_new_generation_and_exact_id() {
    exercise_boot(CreationRecovery::None, ConfigScenario::Complete).await;
}

#[tokio::test]
async fn b1_boot_recovers_recorded_create_id_before_both_boots() {
    exercise_boot(CreationRecovery::Recorded, ConfigScenario::Complete).await;
}

#[tokio::test]
async fn b1_boot_recovers_reviewed_create_id_before_both_boots() {
    exercise_boot(CreationRecovery::Reviewed, ConfigScenario::Complete).await;
}

struct WineRegistryHookReset;

impl Drop for WineRegistryHookReset {
    fn drop(&mut self) {
        b1::binding::BEFORE_WINE_REGISTRY_CREATE.with(|hook| {
            hook.borrow_mut().take();
        });
    }
}

#[tokio::test]
async fn b1_boot_seed_failure_refuses_engine_create_and_start() {
    let _hook_reset = WineRegistryHookReset;
    let f = certification_fixture().await;
    let d = &f.dirs;
    for name in ["Core", "Headless"] {
        f.write(
            &format!("BepInEx/plugins/Fika/Fika.{name}.dll"),
            name.as_bytes(),
        );
    }
    fs::create_dir_all(&d.headless_base).unwrap();
    mount::enable_synthetic(d).unwrap();

    let config = Config {
        server_container: Some("configured-server".into()),
        headless: Some(HeadlessConfig {
            immutable_generations: true,
            image: "local:test".into(),
            ntsync: false,
            ..Default::default()
        }),
        ..Default::default()
    };
    let ctx = b1::Context {
        dirs: d,
        manager: &f.manager,
        db: &f.db,
        spt: &f.spt,
        config: &config,
    };
    let sentinel = b"operator registry sentinel\n";
    b1::binding::BEFORE_WINE_REGISTRY_CREATE.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move |wine| {
            use std::io::Write;

            let mut options = cap_std::fs::OpenOptions::new();
            options.write(true).create_new(true);
            let mut registry = wine.open_with("user.reg", &options)?;
            registry.write_all(sentinel)?;
            registry.sync_all()?;
            Ok(())
        }));
    });
    let opts = crate::client::converge::client_create_options(
        d,
        &config,
        config.headless.as_ref().unwrap(),
        1,
        "profile-1",
        false,
        &crate::numa::NumaTopology::empty(),
    )
    .unwrap();
    let t = crate::server_transition::acquire(d).await.unwrap();
    let p = Arc::new(crate::headless::exclusions::PolicyOperationGuard::acquire(d, 1).unwrap());
    let error = bootstrap::create_locked(ctx, 1, opts, "profile-1", &t, &p)
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("refusing to replace existing B1 Wine registry"));
    let view = b1::read_view(d, 1).unwrap().unwrap();
    assert_eq!(view.bootstrap.unwrap().phase, "create_pre_dispatch");
    assert!(view.pending.is_none());
    assert!(view.mount.is_none());
    assert!(view.start_id.is_none());
    assert!(view.binding.is_none());
    assert!(view.roots.get("b1_create_returned_id").is_none());
    assert_eq!(
        fs::read(d.headless_wine_prefix(1).join("user.reg")).unwrap(),
        sentinel
    );
    let requests = f._docker.received_requests().await.unwrap();
    assert!(requests.iter().all(|request| {
        request.method != "POST"
            || (!request.url.path().contains("/containers/create")
                && !request.url.path().contains("/start"))
    }));
    mount::disable_synthetic(d);
}

#[derive(Clone, Copy, PartialEq)]
enum ConfigScenario {
    Complete,
    Progressive,
    Incomplete,
    Exit,
    AbsentExit,
    Symlink,
    Hardlink,
    PostStopIncomplete,
    PostStopChanged,
    StoppedIncomplete(&'static str),
    StoppedChanged(&'static str),
}

const COMPLETE_CONFIG: &[u8] = b"[Network]\nUDP Port = 9001\nUse UPnP = true\nForce IP = \nOperator = retained\n[Hidden]\nLast Version = old\n";

#[tokio::test]
async fn b1_readiness_waits_for_all_requested_settings() {
    exercise_boot(CreationRecovery::None, ConfigScenario::Progressive).await;
}

#[tokio::test]
async fn b1_readiness_incomplete_config_times_out() {
    exercise_boot(CreationRecovery::None, ConfigScenario::Incomplete).await;
}

#[tokio::test]
async fn b1_readiness_exit_while_incomplete() {
    exercise_boot(CreationRecovery::None, ConfigScenario::Exit).await;
    exercise_boot(CreationRecovery::None, ConfigScenario::AbsentExit).await;
}

#[tokio::test]
async fn b1_readiness_symlink_refused() {
    exercise_boot(CreationRecovery::None, ConfigScenario::Symlink).await;
}

#[tokio::test]
async fn b1_readiness_hardlink_refused() {
    exercise_boot(CreationRecovery::None, ConfigScenario::Hardlink).await;
}

#[tokio::test]
async fn b1_readiness_post_stop_incomplete_refuses_playable() {
    exercise_boot(CreationRecovery::None, ConfigScenario::PostStopIncomplete).await;
}

#[tokio::test]
async fn b1_readiness_post_stop_changes_are_preserved() {
    exercise_boot(CreationRecovery::None, ConfigScenario::PostStopChanged).await;
}

#[tokio::test]
async fn b1_review_bootstrap_stopped_config_start_intent_rejects_incomplete_upper() {
    exercise_boot(
        CreationRecovery::None,
        ConfigScenario::StoppedIncomplete("config_start_intent"),
    )
    .await;
}

#[tokio::test]
async fn b1_review_bootstrap_stopped_config_start_intent_preserves_changed_upper() {
    exercise_boot(
        CreationRecovery::None,
        ConfigScenario::StoppedChanged("config_start_intent"),
    )
    .await;
}

#[tokio::test]
async fn b1_readiness_stopped_config_running_incomplete_refuses_playable() {
    exercise_boot(
        CreationRecovery::None,
        ConfigScenario::StoppedIncomplete("config_running"),
    )
    .await;
}

#[tokio::test]
async fn b1_readiness_stopped_config_stop_intent_incomplete_refuses_playable() {
    exercise_boot(
        CreationRecovery::None,
        ConfigScenario::StoppedIncomplete("config_stop_intent"),
    )
    .await;
}

#[tokio::test]
async fn b1_readiness_stopped_config_running_changed_contents_preserved() {
    exercise_boot(
        CreationRecovery::None,
        ConfigScenario::StoppedChanged("config_running"),
    )
    .await;
}

#[tokio::test]
async fn b1_readiness_stopped_config_stop_intent_changed_contents_preserved() {
    exercise_boot(
        CreationRecovery::None,
        ConfigScenario::StoppedChanged("config_stop_intent"),
    )
    .await;
}

async fn exercise_boot(recovery: CreationRecovery, scenario: ConfigScenario) {
    let _hook_reset = WineRegistryHookReset;
    let interrupted_before_create = matches!(
        recovery,
        CreationRecovery::PreDispatch
            | CreationRecovery::PreDispatchRegistryConflict
            | CreationRecovery::PreDispatchChangedOptions
            | CreationRecovery::PreDispatchMarkedDispatched
    );
    let f = certification_fixture().await;
    let d = &f.dirs;
    for name in ["Core", "Headless"] {
        f.write(
            &format!("BepInEx/plugins/Fika/Fika.{name}.dll"),
            name.as_bytes(),
        );
    }
    fs::create_dir_all(&d.headless_base).unwrap();
    mount::enable_synthetic(d).unwrap();

    let config = Config {
        server_container: Some("configured-server".into()),
        headless: Some(HeadlessConfig {
            immutable_generations: true,
            image: "local:test".into(),
            ntsync: false,
            numa_auto: false,
            numa_node: None,
            force_ip: Some("127.0.0.1".into()),
            use_upnp: false,
            ..Default::default()
        }),
        ..Default::default()
    };
    let ctx = b1::Context {
        dirs: d,
        manager: &f.manager,
        db: &f.db,
        spt: &f.spt,
        config: &config,
    };
    let id = "c".repeat(64);
    let running = Arc::new(AtomicBool::new(false));
    let starts = Arc::new(AtomicUsize::new(0));
    let reject_seal = Arc::new(AtomicBool::new(matches!(
        recovery,
        CreationRecovery::Recorded | CreationRecovery::Reviewed | CreationRecovery::LegacyReserved
    )));
    let opts = crate::client::converge::client_create_options(
        d,
        &config,
        config.headless.as_ref().unwrap(),
        1,
        "profile-1",
        false,
        &crate::numa::NumaTopology::empty(),
    )
    .unwrap();
    let bind_id = id.clone();
    let retry_attempt = Arc::new(std::sync::Mutex::new(None::<String>));
    let create_attempt = retry_attempt.clone();
    let create_view_path = b1::client_dir(d, 1).join("view.json");
    let wine_at_create = d.headless_wine_prefix(1).join("user.reg");
    Mock::given(method("POST"))
        .and(path_regex(r"/containers/create.*$"))
        .respond_with(move |request: &Request| {
            if let Some(expected) = create_attempt.lock().unwrap().as_ref() {
                let view: serde_json::Value =
                    serde_json::from_slice(&fs::read(&create_view_path).unwrap()).unwrap();
                assert_eq!(view["bootstrap"]["id"].as_str(), Some(expected.as_str()));
                let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
                assert_eq!(body["Image"], "local:test");
                assert!(body["Env"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|value| value == "PROFILE_ID=profile-1"));
                assert_eq!(body["Labels"], view["roots"]["b1_binding_request"]["labels"]);
                assert_eq!(
                    body["HostConfig"]["Binds"],
                    view["roots"]["b1_binding_request"]["requested_binds"]
                );
                assert!(request
                    .url
                    .query_pairs()
                    .any(|(key, value)| key == "name" && value == "fika-headless-1"));
                assert_ne!(
                    view["bootstrap"]["phase"], "create_pre_dispatch",
                    "Create must not be dispatched while retry-safe evidence remains durable"
                );
            }
            assert_eq!(
                fs::read(&wine_at_create).unwrap(),
                b"WINE REGISTRY Version 2\n;; All keys relative to \\\\Registry\\\\User\\\\S-1-5-21-0-0-0-1000\n\n#arch=win64\n\n[Software\\\\Wine\\\\DllOverrides]\n\"winhttp\"=\"native,builtin\"\n\n[Software\\\\Microsoft\\\\Windows\\\\CurrentVersion\\\\Internet Settings]\n\"ProxyEnable\"=dword:00000000\n\n",
                "the B1 Wine registry must be published before engine Create"
            );
            ResponseTemplate::new(201)
                .set_body_json(serde_json::json!({"Id":bind_id,"Warnings":[]}))
        })
        .expect(if recovery == CreationRecovery::PreDispatch {
            0..=1
        } else if interrupted_before_create {
            0..=0
        } else {
            1..=1
        })
        .mount(&f._docker)
        .await;
    let id_for_inspect = id.clone();
    let inspect_running = running.clone();
    let inspect_starts = starts.clone();
    let inspect_reject_seal = reject_seal.clone();
    let view_path = b1::client_dir(d, 1).join("view.json");
    let armed = Arc::new(AtomicBool::new(false));
    let ready = Arc::new(AtomicBool::new(matches!(
        scenario,
        ConfigScenario::Complete
            | ConfigScenario::PostStopIncomplete
            | ConfigScenario::PostStopChanged
    )));
    let stop_before_ready = Arc::new(AtomicBool::new(false));
    let polls = Arc::new(AtomicUsize::new(0));
    let inspect_armed = armed.clone();
    let inspect_ready = ready.clone();
    let inspect_polls = polls.clone();
    let (empty_tx, empty_rx) = tokio::sync::oneshot::channel();
    let empty_tx = std::sync::Mutex::new(Some(empty_tx));
    let permit = Arc::new(AtomicBool::new(false));
    let inspect_permit = permit.clone();
    let live_config = d
        .headless_runtime(1)
        .join("BepInEx/config/com.fika.core.cfg");
    let durable_config = b1::upper(d, 1).join("BepInEx/config/com.fika.core.cfg");
    Mock::given(method("GET")).and(path_regex(format!(r"/containers/{id}/json$")))
        .respond_with(move |_: &Request| {
            let live = inspect_running.load(Ordering::SeqCst);
            let status = if live { "running" } else if inspect_starts.load(Ordering::SeqCst) == 0 { "created" } else { "exited" };
            let view: serde_json::Value = serde_json::from_slice(&fs::read(&view_path).unwrap()).unwrap();
            if live && inspect_armed.load(Ordering::SeqCst)
                && view["bootstrap"]["phase"] == "config_running"
                && view["start_id"] != "pending-dispatch"
            {
                let poll = inspect_polls.fetch_add(1, Ordering::SeqCst);
                if scenario == ConfigScenario::Progressive {
                    let bytes: &[u8] = match poll {
                        0 => b"",
                        1 => b"[Network]\nUDP Port = 9001\nOperator = retained\n",
                        _ if inspect_permit.load(Ordering::SeqCst) => {
                            inspect_ready.store(true, Ordering::SeqCst);
                            b"[Network]\nUDP Port = 9001\nUse Port Mapping = true\nForce IP = \nOperator = retained\n[Hidden]\nLast Version = old\n"
                        }
                        _ => b"[Network]\nUDP Port = 9001\nOperator = retained\n",
                    };
                    fs::write(&live_config, bytes).unwrap();
                    fs::write(&durable_config, bytes).unwrap();
                    if poll == 0 {
                        empty_tx.lock().unwrap().take().unwrap().send(()).unwrap();
                    }
                }
                if matches!(scenario, ConfigScenario::Exit | ConfigScenario::AbsentExit) && poll >= 1 {
                    inspect_running.store(false, Ordering::SeqCst);
                }
            }
            let live = inspect_running.load(Ordering::SeqCst);
            let status = if live { status } else if inspect_starts.load(Ordering::SeqCst) == 0 { "created" } else { "exited" };
            let proof = &view["roots"]["b1_binding_request"];
            if recovery == CreationRecovery::LegacyReserved
                && !inspect_reject_seal.load(Ordering::SeqCst)
            {
                return ResponseTemplate::new(404);
            }
            let image = if inspect_reject_seal.load(Ordering::SeqCst) { "unexpected:image" } else { "local:test" };
            ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "Id": id_for_inspect, "Name":"/fika-headless-1",
                "Config":{"Image":image,"Labels":proof["labels"]},
                "HostConfig":{"Binds":proof["requested_binds"],"NetworkMode":proof["network_mode"],"SecurityOpt":proof["security_opt"]},
                "State":{"Status":status,"Running":live,"Paused":false,"Restarting":false,"StartedAt":if inspect_starts.load(Ordering::SeqCst) == 0 {""} else {"2026-12-13T10:00:00Z"}}
            }))
        }).mount(&f._docker).await;
    let first_running = running.clone();
    let first_starts = starts.clone();
    let runtime = d.headless_runtime(1);
    let backing = b1::upper(d, 1);
    Mock::given(method("POST"))
        .and(path_regex(format!(r"/containers/{id}/start$")))
        .respond_with(move |_: &Request| {
            let ordinal = first_starts.fetch_add(1, Ordering::SeqCst);
            if ordinal == 0 {
                let config_path = runtime.join("BepInEx/config/com.fika.core.cfg");
                fs::create_dir_all(config_path.parent().unwrap()).unwrap();
                // The test projection has no kernel copy-up. Model the game's
                // write in both the live view and its durable upper.
                let bytes: &[u8] = if matches!(
                    scenario,
                    ConfigScenario::Progressive | ConfigScenario::Incomplete | ConfigScenario::Exit
                ) {
                    b""
                } else {
                    COMPLETE_CONFIG
                };
                fs::write(config_path, bytes).unwrap();
                fs::write(backing.join("BepInEx/config/com.fika.core.cfg"), bytes).unwrap();
            }
            first_running.store(true, Ordering::SeqCst);
            ResponseTemplate::new(204)
        })
        .mount(&f._docker)
        .await;
    let stop_backing = b1::upper(d, 1).join("BepInEx/config/com.fika.core.cfg");
    let stop_running = running.clone();
    let stop_ready = ready.clone();
    let early_stop = stop_before_ready.clone();
    Mock::given(method("POST"))
        .and(path_regex(format!(r"/containers/{id}/stop.*$")))
        .respond_with(move |_: &Request| {
            early_stop.store(!stop_ready.load(Ordering::SeqCst), Ordering::SeqCst);
            if scenario == ConfigScenario::PostStopIncomplete {
                fs::write(&stop_backing, b"").unwrap();
            } else if scenario == ConfigScenario::PostStopChanged {
                fs::write(
                    &stop_backing,
                    String::from_utf8(COMPLETE_CONFIG.to_vec())
                        .unwrap()
                        .replace("Operator = retained", "Operator = flushed-after-stop"),
                )
                .unwrap();
            }
            stop_running.store(false, Ordering::SeqCst);
            ResponseTemplate::new(204)
        })
        .expect(if recovery == CreationRecovery::PreDispatch {
            0..=1
        } else if matches!(
            recovery,
            CreationRecovery::LegacyReserved
                | CreationRecovery::PreDispatchRegistryConflict
                | CreationRecovery::PreDispatchChangedOptions
                | CreationRecovery::PreDispatchMarkedDispatched
        ) || matches!(
            scenario,
            ConfigScenario::Incomplete
                | ConfigScenario::Exit
                | ConfigScenario::AbsentExit
                | ConfigScenario::Symlink
                | ConfigScenario::Hardlink
                | ConfigScenario::StoppedIncomplete(_)
                | ConfigScenario::StoppedChanged(_)
        ) {
            0..=0
        } else {
            1..=1
        })
        .mount(&f._docker)
        .await;

    let t = crate::server_transition::acquire(d).await.unwrap();
    let p = Arc::new(crate::headless::exclusions::PolicyOperationGuard::acquire(d, 1).unwrap());
    if interrupted_before_create {
        b1::binding::BEFORE_WINE_REGISTRY_CREATE.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(|_| {
                anyhow::bail!("injected interruption before Wine registry creation")
            }));
        });
    }
    let creation = bootstrap::create_locked(ctx, 1, opts, "profile-1", &t, &p).await;
    if interrupted_before_create {
        use std::os::unix::fs::MetadataExt as _;

        assert!(creation
            .unwrap_err()
            .to_string()
            .contains("injected interruption before Wine registry creation"));
        let mut reserved = b1::read_view(d, 1).unwrap().unwrap();
        let attempt = reserved.bootstrap.clone().unwrap();
        assert!(reserved.binding.is_none());
        assert!(reserved.mount.is_none());
        assert!(reserved.pending.is_none());
        assert!(reserved.start_id.is_none());
        assert!(reserved.roots.get("b1_create_returned_id").is_none());
        let requests = f._docker.received_requests().await.unwrap();
        assert!(requests.iter().all(|request| request.method != "POST"));
        assert_eq!(
            attempt.phase, "create_pre_dispatch",
            "a new durable phase must prove Create has not been dispatched"
        );
        if recovery == CreationRecovery::PreDispatchMarkedDispatched {
            reserved.bootstrap.as_mut().unwrap().phase = "reserved".into();
            b1::save_view(d, &reserved).unwrap();
        }
        let sentinel = d.headless_wine_prefix(1).join("operator-prefix-sentinel");
        fs::write(&sentinel, b"existing private prefix bytes").unwrap();
        let roots = [
            d.headless_runtime(1),
            b1::upper(d, 1),
            std::path::PathBuf::from(
                reserved.roots["b1_binding_request"]["work_source"]
                    .as_str()
                    .unwrap(),
            ),
            d.headless_wine_prefix(1),
        ];
        let identities: Vec<_> = roots
            .iter()
            .map(|path| {
                let metadata = fs::symlink_metadata(path).unwrap();
                (metadata.dev(), metadata.ino())
            })
            .collect();
        let before = fs::read(b1::client_dir(d, 1).join("view.json")).unwrap();
        drop(p);
        drop(t);
        assert!(bootstrap::resume(ctx, 1, "stale-attempt").await.is_err());
        assert_eq!(
            fs::read(b1::client_dir(d, 1).join("view.json")).unwrap(),
            before
        );
        if recovery == CreationRecovery::PreDispatchRegistryConflict {
            fs::write(
                d.headless_wine_prefix(1).join("user.reg"),
                b"operator registry",
            )
            .unwrap();
        }
        *retry_attempt.lock().unwrap() = Some(attempt.id.clone());
        let mut retry_config = config.clone();
        if recovery == CreationRecovery::PreDispatchChangedOptions {
            retry_config.web_port ^= 1;
        }
        let retry_ctx = b1::Context {
            config: &retry_config,
            ..ctx
        };
        let resume_request_offset = f._docker.received_requests().await.unwrap().len();
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            bootstrap::resume(retry_ctx, 1, &attempt.id),
        )
        .await
        .unwrap();
        if recovery == CreationRecovery::PreDispatch {
            result.expect("proven pre-dispatch recovery should reuse the exact attempt");
            let view = b1::read_view(d, 1).unwrap().unwrap();
            assert!(view.bootstrap.is_none());
            assert_eq!(view.binding.as_ref().unwrap().id, id);
            assert_eq!(view.instance, reserved.instance);
            assert_eq!(
                view.roots["b1_binding_request"],
                reserved.roots["b1_binding_request"]
            );
            assert_eq!(view.roots["profile_id"], "profile-1");
            assert_eq!(starts.load(Ordering::SeqCst), 2);
            let completed = fs::read(b1::client_dir(d, 1).join("view.json")).unwrap();
            assert!(bootstrap::resume(ctx, 1, &attempt.id).await.is_err());
            assert_eq!(
                fs::read(b1::client_dir(d, 1).join("view.json")).unwrap(),
                completed,
                "completed attempt replay changed the binding"
            );
        } else {
            let error = result.unwrap_err().to_string();
            if recovery == CreationRecovery::PreDispatchChangedOptions {
                assert!(error.contains("current Create options differ"), "{error}");
                assert!(!d.headless_wine_prefix(1).join("user.reg").exists());
            }
            assert_eq!(
                fs::read(b1::client_dir(d, 1).join("view.json")).unwrap(),
                before,
                "refused recovery changed its durable evidence"
            );
            assert_eq!(starts.load(Ordering::SeqCst), 0);
            if recovery == CreationRecovery::PreDispatchRegistryConflict {
                assert_eq!(
                    fs::read(d.headless_wine_prefix(1).join("user.reg")).unwrap(),
                    b"operator registry"
                );
            }
        }
        for (path, expected) in roots.iter().zip(identities) {
            let metadata = fs::symlink_metadata(path).unwrap();
            assert_eq!((metadata.dev(), metadata.ino()), expected);
        }
        assert_eq!(
            fs::read(&sentinel).unwrap(),
            b"existing private prefix bytes"
        );
        let requests = f._docker.received_requests().await.unwrap();
        assert_eq!(
            requests
                .iter()
                .filter(|request| request.method == "POST"
                    && request.url.path().contains("/containers/create"))
                .count(),
            usize::from(recovery == CreationRecovery::PreDispatch)
        );
        assert!(
            requests
                .iter()
                .skip(resume_request_offset)
                .filter(|request| {
                    request.method == "GET"
                        && request.url.path().contains("/containers/")
                        && !request
                            .url
                            .path()
                            .ends_with("/containers/configured-server/json")
                })
                .all(|request| {
                    request
                        .url
                        .path()
                        .ends_with(&format!("/containers/{id}/json"))
                }),
            "headless recovery must never resolve absence by the human-readable name"
        );
        mount::disable_synthetic(d);
        return;
    }
    if recovery != CreationRecovery::None {
        assert!(creation
            .unwrap_err()
            .to_string()
            .contains("container image differs"));
        let mut reserved = b1::read_view(d, 1).unwrap().unwrap();
        let attempt = reserved.bootstrap.clone().unwrap();
        assert_eq!(attempt.phase, "reserved");
        assert!(reserved.binding.is_none());
        assert_eq!(
            reserved.roots["b1_create_returned_id"].as_str(),
            Some(id.as_str())
        );
        assert_eq!(starts.load(Ordering::SeqCst), 0);
        if matches!(
            recovery,
            CreationRecovery::Reviewed | CreationRecovery::LegacyReserved
        ) {
            // Simulate an older durable receipt without the newly journaled ID.
            reserved
                .roots
                .as_object_mut()
                .unwrap()
                .remove("b1_create_returned_id");
            b1::save_view(d, &reserved).unwrap();
        }
        drop(p);
        drop(t);
        reject_seal.store(false, Ordering::SeqCst);
        let before = fs::read(b1::client_dir(d, 1).join("view.json")).unwrap();
        assert!(
            bootstrap::resume_with_created_id(ctx, 1, "stale-attempt", Some(&id))
                .await
                .is_err()
        );
        assert_eq!(
            fs::read(b1::client_dir(d, 1).join("view.json")).unwrap(),
            before
        );
        let wrong_id = "d".repeat(64);
        assert!(
            bootstrap::resume_with_created_id(ctx, 1, &attempt.id, Some(&wrong_id))
                .await
                .is_err()
        );
        assert_eq!(
            fs::read(b1::client_dir(d, 1).join("view.json")).unwrap(),
            before
        );
        if recovery == CreationRecovery::LegacyReserved {
            let registry = d.headless_wine_prefix(1).join("user.reg");
            let registry_before = fs::read(&registry).unwrap();
            let resume_request_offset = f._docker.received_requests().await.unwrap().len();
            let error = bootstrap::resume(ctx, 1, &attempt.id)
                .await
                .unwrap_err()
                .to_string();
            assert!(error.contains("unrecorded Create outcome"), "{error}");
            assert_eq!(
                fs::read(b1::client_dir(d, 1).join("view.json")).unwrap(),
                before
            );
            assert_eq!(fs::read(registry).unwrap(), registry_before);
            assert_eq!(starts.load(Ordering::SeqCst), 0);
            let requests = f._docker.received_requests().await.unwrap();
            assert_eq!(
                requests
                    .iter()
                    .skip(resume_request_offset)
                    .filter(|request| {
                        request.method == "POST"
                            && request.url.path().contains("/containers/create")
                    })
                    .count(),
                0,
                "missing ID or an absent engine lookup must not authorize a second Create"
            );
            assert!(
                requests
                    .iter()
                    .skip(resume_request_offset)
                    .filter(|request| {
                        request.method == "GET"
                            && request.url.path().contains("/containers/")
                            && !request
                                .url
                                .path()
                                .ends_with("/containers/configured-server/json")
                    })
                    .all(|request| {
                        request
                            .url
                            .path()
                            .ends_with(&format!("/containers/{id}/json"))
                    }),
                "legacy headless recovery attempted a human-readable name lookup"
            );
            mount::disable_synthetic(d);
            return;
        }
        let explicit = (recovery == CreationRecovery::Reviewed).then_some(id.as_str());
        bootstrap::resume_with_created_id(ctx, 1, &attempt.id, explicit)
            .await
            .unwrap();
        let view = b1::read_view(d, 1).unwrap().unwrap();
        assert!(view.bootstrap.is_none());
        assert_eq!(view.binding.as_ref().unwrap().id, id);
        assert_eq!(starts.load(Ordering::SeqCst), 2);
        let requests = f._docker.received_requests().await.unwrap();
        assert_eq!(
            requests
                .iter()
                .filter(|r| r.method == "POST" && r.url.path().contains("/containers/create"))
                .count(),
            1
        );
        assert!(requests
            .iter()
            .filter(|r| r.method == "POST"
                && (r.url.path().ends_with("/start") || r.url.path().contains("/stop")))
            .all(|r| r.url.path().contains(&id)));
        mount::disable_synthetic(d);
        return;
    }
    creation.unwrap();
    let attempt = b1::read_view(d, 1).unwrap().unwrap().bootstrap.unwrap();
    assert_eq!(attempt.phase, "config_running");
    assert_eq!(starts.load(Ordering::SeqCst), 1);
    assert_eq!(
        fs::read(
            d.headless_runtime(1)
                .join("BepInEx/config/com.fika.core.cfg")
        )
        .unwrap(),
        if matches!(
            scenario,
            ConfigScenario::Progressive | ConfigScenario::Incomplete | ConfigScenario::Exit
        ) {
            &b""[..]
        } else {
            COMPLETE_CONFIG
        }
    );

    // The continuation must not monopolize source serialization while waiting for config boot.
    drop(p);
    drop(t);
    f.write("BepInEx/plugins/Updated.dll", b"new certified payload");
    let t = crate::server_transition::acquire(d).await.unwrap();
    let expected = crate::headless::b1::generation::publish(ctx, &t)
        .await
        .unwrap();
    drop(t);
    if let ConfigScenario::StoppedIncomplete(phase) | ConfigScenario::StoppedChanged(phase) =
        scenario
    {
        let durable_path = b1::upper(d, 1).join("BepInEx/config/com.fika.core.cfg");
        let live_path = d
            .headless_runtime(1)
            .join("BepInEx/config/com.fika.core.cfg");
        let incomplete = matches!(scenario, ConfigScenario::StoppedIncomplete(_));
        let persisted = if incomplete {
            Vec::new()
        } else {
            String::from_utf8(COMPLETE_CONFIG.to_vec())
                .unwrap()
                .replace("Operator = retained", "Operator = flushed-after-stop")
                .into_bytes()
        };
        // Model Stop having persisted different upper bytes before a crash, while
        // the recorded synthetic mount still exposes its stale, valid snapshot.
        fs::write(&durable_path, &persisted).unwrap();
        assert!(fs::read(&live_path).unwrap() != persisted);
        running.store(false, Ordering::SeqCst);
        let mut interrupted = b1::read_view(d, 1).unwrap().unwrap();
        assert!(interrupted.mount.is_some());
        interrupted.bootstrap.as_mut().unwrap().phase = phase.into();
        if phase == "config_start_intent" {
            interrupted.start_id = Some("pending-dispatch".into());
        }
        b1::save_view(d, &interrupted).unwrap();
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            bootstrap::resume(ctx, 1, &attempt.id),
        )
        .await
        .unwrap();
        if incomplete {
            assert!(
                result.is_err(),
                "stale merged config permitted playable Start for {phase}"
            );
            assert!(result.unwrap_err().to_string().contains("missing Fika"));
            assert_eq!(starts.load(Ordering::SeqCst), 1);
            assert_eq!(fs::read(&durable_path).unwrap(), persisted);
            let view = b1::read_view(d, 1).unwrap().unwrap();
            assert!(view.mount.is_none());
            assert!(!running.load(Ordering::SeqCst));
            assert!(view
                .private
                .get("patch_intent")
                .is_none_or(serde_json::Value::is_null));
        } else {
            result.unwrap();
            let patched = String::from_utf8(fs::read(&durable_path).unwrap()).unwrap();
            assert!(
                patched.contains("Operator = flushed-after-stop"),
                "stale merged config overwrote persisted contents for {phase}"
            );
            assert!(!patched.contains("Operator = retained"));
            assert!(patched.contains("UDP Port = 25565"));
            assert!(patched.contains("Use UPnP = false"));
            assert!(patched.contains("Force IP = 127.0.0.1"));
            assert_eq!(starts.load(Ordering::SeqCst), 2);
            let view = b1::read_view(d, 1).unwrap().unwrap();
            assert!(view.bootstrap.is_none());
            assert_eq!(view.binding.as_ref().unwrap().id, id);
            assert_eq!(view.selected.as_ref().unwrap().id, expected.id);
        }
        let requests = f._docker.received_requests().await.unwrap();
        assert!(requests
            .iter()
            .filter(|r| r.method == "POST"
                && (r.url.path().ends_with("/start") || r.url.path().contains("/stop")))
            .all(|r| r.url.path().contains(&id) && !r.url.path().contains("/stop")));
        mount::disable_synthetic(d);
        return;
    }
    // Model a crash after the config process became live but before the
    // launcher's durable start-intent acknowledgement was saved.
    let mut interrupted = b1::read_view(d, 1).unwrap().unwrap();
    interrupted.start_id = Some("pending-dispatch".into());
    b1::save_view(d, &interrupted).unwrap();
    // Explicit resume proves the existing process and mount, acknowledges the
    // dispatch, then continues without duplicating the config Start.
    let live_path = d
        .headless_runtime(1)
        .join("BepInEx/config/com.fika.core.cfg");
    let durable_path = b1::upper(d, 1).join("BepInEx/config/com.fika.core.cfg");
    if matches!(
        scenario,
        ConfigScenario::Symlink | ConfigScenario::Hardlink | ConfigScenario::AbsentExit
    ) {
        fs::remove_file(&live_path).unwrap();
        match scenario {
            ConfigScenario::Symlink => {
                std::os::unix::fs::symlink(&durable_path, &live_path).unwrap()
            }
            ConfigScenario::Hardlink => fs::hard_link(&durable_path, &live_path).unwrap(),
            _ => {}
        }
    }
    let before = fs::read(&durable_path).unwrap();
    armed.store(true, Ordering::SeqCst);
    if scenario == ConfigScenario::Incomplete {
        fs::write(
            &live_path,
            b"Use UPnP = true\nForce IP = \nLast Version = old\n",
        )
        .unwrap();
        let view = b1::read_view(d, 1).unwrap().unwrap();
        let error = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            bootstrap::wait_for_config(ctx, &view, std::time::Duration::from_millis(500)),
        )
        .await
        .unwrap()
        .unwrap_err();
        assert!(error.to_string().contains("timed out"));
        assert!(error.to_string().contains("missing Fika UDP Port"));
        assert_eq!(starts.load(Ordering::SeqCst), 1);
        assert_eq!(fs::read(&durable_path).unwrap(), before);
        mount::disable_synthetic(d);
        return;
    }
    let resume = bootstrap::resume(ctx, 1, &attempt.id);
    let result = if scenario == ConfigScenario::Progressive {
        let acquire_while_waiting = async {
            empty_rx.await.unwrap();
            let t = crate::server_transition::acquire(d).await.unwrap();
            let p = crate::headless::exclusions::PolicyOperationGuard::acquire(d, 1).unwrap();
            drop(p);
            drop(t);
            permit.store(true, Ordering::SeqCst);
        };
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            let (result, ()) = tokio::join!(resume, acquire_while_waiting);
            result
        })
        .await
        .unwrap()
    } else {
        tokio::time::timeout(std::time::Duration::from_secs(5), resume)
            .await
            .unwrap()
    };
    assert!(
        !stop_before_ready.load(Ordering::SeqCst),
        "Stop occurred before complete publication"
    );
    if matches!(
        scenario,
        ConfigScenario::Exit
            | ConfigScenario::AbsentExit
            | ConfigScenario::Symlink
            | ConfigScenario::Hardlink
            | ConfigScenario::PostStopIncomplete
    ) {
        let error = format!("{:#}", result.unwrap_err());
        assert!(
            if matches!(scenario, ConfigScenario::Exit | ConfigScenario::AbsentExit) {
                error.contains("stopped")
            } else if scenario == ConfigScenario::PostStopIncomplete {
                error.contains("missing Fika")
            } else {
                error.contains("single-link regular file")
            }
        );
        assert_eq!(starts.load(Ordering::SeqCst), 1);
        assert_eq!(
            fs::read(&durable_path).unwrap(),
            if scenario == ConfigScenario::PostStopIncomplete {
                vec![]
            } else {
                before
            }
        );
        let view = b1::read_view(d, 1).unwrap().unwrap();
        assert!(view
            .private
            .get("patch_intent")
            .is_none_or(serde_json::Value::is_null));
        if scenario == ConfigScenario::PostStopIncomplete {
            assert!(!running.load(Ordering::SeqCst));
            assert!(view.mount.is_none());
        }
        mount::disable_synthetic(d);
        return;
    }
    result.unwrap();

    let view = b1::read_view(d, 1).unwrap().unwrap();
    assert!(view.bootstrap.is_none());
    assert_eq!(view.binding.as_ref().unwrap().id, id);
    assert_eq!(view.selected.as_ref().unwrap().id, expected.id);
    assert_eq!(starts.load(Ordering::SeqCst), 2);
    let patched = fs::read(b1::upper(d, 1).join("BepInEx/config/com.fika.core.cfg")).unwrap();
    assert!(
        String::from_utf8_lossy(&patched).contains(
            if scenario == ConfigScenario::PostStopChanged {
                "Operator = flushed-after-stop"
            } else {
                "Operator = retained"
            }
        ),
        "operator setting was lost"
    );
    assert!(String::from_utf8_lossy(&patched).contains("UDP Port = 25565"));
    assert!(String::from_utf8_lossy(&patched).contains(
        if scenario == ConfigScenario::Progressive {
            "Use Port Mapping = false"
        } else {
            "Use UPnP = false"
        }
    ));
    assert!(String::from_utf8_lossy(&patched).contains("Force IP = 127.0.0.1"));
    assert_eq!(
        fs::read(d.headless_runtime(1).join("BepInEx/plugins/Updated.dll")).unwrap(),
        b"new certified payload"
    );
    let requests = f._docker.received_requests().await.unwrap();
    let stops = requests
        .iter()
        .filter(|r| r.method.as_str() == "POST" && r.url.path().contains("/stop"))
        .count();
    let lifecycle_ids = requests
        .iter()
        .filter(|r| {
            r.method.as_str() == "POST"
                && (r.url.path().ends_with("/start") || r.url.path().ends_with("/stop"))
        })
        .map(|r| r.url.path().to_owned())
        .collect::<Vec<_>>();
    assert_eq!(
        stops, 1,
        "only the authorized config boot may be stopped: {lifecycle_ids:?}"
    );
    assert!(lifecycle_ids.iter().all(|path| path.contains(&id)));
    mount::disable_synthetic(d);
}
