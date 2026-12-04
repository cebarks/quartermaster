#![allow(clippy::unwrap_used)]
use crate::{container::ContainerManager, db::Database, dirs::QumaDirs};
use std::{
    io::{Read, Write},
    os::unix::net::UnixListener,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};

pub(crate) struct Fixture {
    pub dirs: QumaDirs,
    pub manager: ContainerManager,
    pub db: Arc<parking_lot::Mutex<Database>>,
}

/// Populate real native ownership/quarantine for lifecycle-generation tests.
pub(crate) fn seed_generation(f: &Fixture, clients: &[u32]) {
    const REL: &str = "BepInEx/plugins/Excluded.dll";
    let db = f.db.lock();
    let id = db
        .insert_mod(None, None, "Excluded", None, "1", "local", None, None)
        .unwrap();
    db.save_groups_atomic(&[(
        "No Headless".into(),
        "no-headless".into(),
        "optional".into(),
        true,
        vec![id],
    )])
    .unwrap();
    let hash = format!("{:032x}", xxhash_rust::xxh3::xxh3_128(b"published"));
    db.insert_file(id, REL, Some(&hash), Some(9)).unwrap();
    let policy = super::PolicySnapshot::load(&db).unwrap();
    drop(db);
    for root in [f.dirs.headless_base.clone(), f.dirs.mod_overlay()] {
        std::fs::create_dir_all(root.join("BepInEx/plugins")).unwrap();
        std::fs::write(root.join(REL), b"published").unwrap();
    }
    for &client in clients {
        let upper = f.dirs.headless_upper(client);
        std::fs::create_dir_all(upper.join("BepInEx/plugins")).unwrap();
        std::fs::create_dir_all(f.dirs.headless_work(client)).unwrap();
        std::fs::write(upper.join(REL), b"published").unwrap();
        let guard = super::PolicyOperationGuard::acquire(&f.dirs, client).unwrap();
        super::reconcile_private_overlay(&f.dirs, &policy, client, &guard).unwrap();
        let journal: serde_json::Value = serde_json::from_slice(
            &std::fs::read(
                f.dirs
                    .root
                    .join(format!("headless-policy/client-{client}/journal.json")),
            )
            .unwrap(),
        )
        .unwrap();
        assert!(journal["entries"][REL]["mask"].is_object());
    }
}

/// Real production orchestration in an isolated child; only the external Docker
/// HTTP boundary is simulated. Every start verifies reconciliation and lock hold.
pub(crate) fn run<F, Fut>(name: &str, case: &str, body: F)
where
    F: FnOnce(Fixture) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    if let Some(root) = std::env::var_os("QUMA_TASK2_ROOT") {
        if std::env::var("QUMA_TASK2_CASE").as_deref() != Ok(case) {
            return;
        }
        let dirs = QumaDirs::from_root(root.into());
        let db = Arc::new(parking_lot::Mutex::new(
            Database::open(&dirs.db_path()).unwrap(),
        ));
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(body(Fixture {
            dirs,
            manager: ContainerManager::new(1).unwrap(),
            db,
        }));
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let dirs = QumaDirs::from_root(tmp.path().to_owned());
    for p in [
        dirs.headless_base.clone(),
        dirs.headless_upper(1),
        dirs.headless_work(1),
        dirs.headless_runtime(1),
        dirs.mod_overlay(),
    ] {
        std::fs::create_dir_all(p).unwrap();
    }
    if case == "bootstrap-first-boot" || case.starts_with("bootstrap-fika-legacy-stopped-") {
        std::fs::remove_dir_all(dirs.headless_overlay(1)).unwrap();
        std::fs::remove_dir(dirs.headless_runtime(1)).unwrap();
    }
    let db = Database::open(&dirs.db_path()).unwrap();
    drop(db);
    if case == "preconfigured" {
        let cfg = dirs
            .headless_upper(1)
            .join("BepInEx/config/com.fika.core.cfg");
        std::fs::create_dir_all(cfg.parent().unwrap()).unwrap();
        std::fs::write(cfg, "[Network]\nUDPPort = 0\n").unwrap();
    }
    if case == "unit1d-existing-config" {
        use std::os::unix::fs::PermissionsExt;
        let bin = tmp.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        for (name, script) in [
            (
                "fusermount3",
                r#"#!/bin/sh
set -eu
if [ "${2-}" = "$QUMA_TASK2_ROOT/runtimes/headless/client-1" ] && [ ! -f "$QUMA_TASK2_ROOT/fika-before-first-unmount.cfg" ]; then
    cp "$QUMA_TASK2_ROOT/overlays/headless/client-1/upper/BepInEx/config/com.fika.core.cfg" "$QUMA_TASK2_ROOT/fika-before-first-unmount.cfg"
    cp /proc/self/mountinfo "$QUMA_TASK2_ROOT/fika-before-first-unmount.mountinfo"
fi
exec /usr/bin/fusermount3 "$@"
"#,
            ),
            (
                "fuse-overlayfs",
                r#"#!/bin/sh
set -eu
if [ "${3-}" = "$QUMA_TASK2_ROOT/runtimes/headless/client-1" ]; then
    cp "$QUMA_TASK2_ROOT/overlays/headless/client-1/upper/BepInEx/config/com.fika.core.cfg" "$QUMA_TASK2_ROOT/fika-before-mount.cfg"
fi
exec /usr/bin/fuse-overlayfs "$@"
"#,
            ),
        ] {
            let path = bin.join(name);
            std::fs::write(&path, script).unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
    }
    if case == "unit1b-boot-unmount-fail" {
        use std::os::unix::fs::PermissionsExt;
        let bin = tmp.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        let script = bin.join("fusermount3");
        std::fs::write(&script, "#!/bin/sh\nif [ -f \"$QUMA_TASK2_ROOT/fail-unmount\" ]; then exit 1; fi\nexec /usr/bin/fusermount3 \"$@\"\n").unwrap();
        std::fs::set_permissions(script, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    if case == "cancel" {
        use std::os::unix::fs::PermissionsExt;
        let bin = tmp.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        let script = bin.join("fuse-overlayfs");
        std::fs::write(&script,"#!/bin/sh\n: > \"$QUMA_TASK2_ROOT/entered\"\nwhile [ ! -f \"$QUMA_TASK2_ROOT/release\" ]; do sleep 0.01; done\nexec /usr/bin/fuse-overlayfs \"$@\"\n").unwrap();
        std::fs::set_permissions(script, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let socket = tmp.path().join("docker.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    listener.set_nonblocking(true).unwrap();
    let done = Arc::new(AtomicBool::new(false));
    let stop = done.clone();
    let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
    let recorded = calls.clone();
    let scenario = case.to_owned();
    let root = tmp.path().to_owned();
    let join = std::thread::spawn(move || {
        let dirs = QumaDirs::from_root(root);
        let mut created = false;
        let mut running = scenario.starts_with("memory")
            || scenario.starts_with("unit1b-fika-")
            || scenario.contains("headless-live")
            || scenario.starts_with("scale-");
        let mut server_running = scenario.contains("server-live") || scenario.starts_with("scale-");
        let mut headless_present = scenario != "bootstrap-first-boot"
            && !scenario.starts_with("bootstrap-fika-legacy-stopped-");
        let copied_up_case = scenario.starts_with("unit1d-copied-up-");
        let bootstrap_case =
            scenario.starts_with("bootstrap-") || scenario.starts_with("scale-") || copied_up_case;
        let mut starts = 0;
        while !stop.load(Ordering::SeqCst) {
            let (mut stream, _) = match listener.accept() {
                Ok(s) => s,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(std::time::Duration::from_millis(2));
                    continue;
                }
                Err(e) => panic!("{e}"),
            };
            stream
                .set_read_timeout(Some(std::time::Duration::from_secs(10)))
                .unwrap();
            let mut request = Vec::new();
            let mut buf = [0; 4096];
            let header_end = loop {
                let n = stream.read(&mut buf).unwrap();
                if n == 0 {
                    break request.len();
                }
                request.extend_from_slice(&buf[..n]);
                if let Some(pos) = request.windows(4).position(|b| b == b"\r\n\r\n") {
                    break pos + 4;
                }
            };
            let header = String::from_utf8_lossy(&request[..header_end]).to_string();
            let length = header
                .lines()
                .find_map(|s| {
                    s.to_ascii_lowercase()
                        .strip_prefix("content-length:")
                        .and_then(|v| v.trim().parse::<usize>().ok())
                })
                .unwrap_or(0);
            while request.len() < header_end + length {
                let n = stream.read(&mut buf).unwrap();
                if n == 0 {
                    break;
                }
                request.extend_from_slice(&buf[..n]);
            }
            let line = header.lines().next().unwrap_or("").to_owned();
            recorded.lock().unwrap().push(line.clone());
            if scenario.starts_with("unit1b-boot-") && line.contains("/logs?") {
                assert!(crate::server_transition::TransitionGuard::try_acquire(&dirs).is_err());
                assert!(super::PolicyOperationGuard::acquire(&dirs, 1).is_err());
                if scenario == "unit1b-boot-logs-fail" {
                    let payload = "{\"message\":\"log capture unavailable\"}";
                    let _ = write!(stream, "HTTP/1.1 500 Result\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}", payload.len());
                } else {
                    let message = b"owned-startup-failure\n";
                    let mut payload = vec![1, 0, 0, 0];
                    payload.extend_from_slice(&(message.len() as u32).to_be_bytes());
                    payload.extend_from_slice(message);
                    let _ = write!(stream, "HTTP/1.1 200 Result\r\nContent-Type: application/vnd.docker.raw-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", payload.len());
                    let _ = stream.write_all(&payload);
                }
                continue;
            }
            let mut code = 200;
            let payload = if bootstrap_case && line.contains("/containers/json") {
                if headless_present {
                    "[{\"Id\":\"owned-id\",\"Names\":[\"/fika-headless-1\"]}]".into()
                } else {
                    "[]".into()
                }
            } else if bootstrap_case && line.contains("/spt-server/json") {
                serde_json::json!({"Id":"server-id","Name":"/spt-server","State":{"Status":if server_running{"running"}else{"exited"},"Running":server_running}}).to_string()
            } else if bootstrap_case && line.contains("/spt-server/stop") {
                server_running = false;
                code = 204;
                String::new()
            } else if bootstrap_case && line.contains("/spt-server/start") {
                assert!(crate::server_transition::TransitionGuard::try_acquire(&dirs).is_err());
                if !dirs.spt_overlay().is_mounted().unwrap() {
                    code = 500;
                    "{\"message\":\"server runtime not remounted before Start\"}".into()
                } else {
                    let path = dirs.fika_config().unwrap();
                    let amount = crate::fika::config::read_fika_config(&path)
                        .unwrap()
                        .headless
                        .profiles
                        .amount;
                    assert_eq!(
                        amount,
                        if scenario == "scale-down-private" {
                            0
                        } else {
                            1
                        }
                    );
                    let profile = dirs
                        .spt_runtime()
                        .join("SPT_Runtime/user/profiles/profile.json");
                    std::fs::create_dir_all(profile.parent().unwrap()).unwrap();
                    std::fs::write(
                        profile,
                        br#"{"info":{"id":"profile","username":"headless_1"}}"#,
                    )
                    .unwrap();
                    server_running = true;
                    code = 204;
                    String::new()
                }
            } else if bootstrap_case && line.starts_with("DELETE ") {
                headless_present = false;
                running = false;
                code = 204;
                String::new()
            } else if bootstrap_case
                && line.contains("/json")
                && ((!line.contains("/fika-headless-1/") && !line.contains("/owned-id/"))
                    || !headless_present)
            {
                code = 404;
                "{\"message\":\"not found\"}".into()
            } else if scenario.starts_with("unit1b-fika-") && line.contains("/containers/json") {
                "[{\"Id\":\"owned-id\",\"Names\":[\"/fika-headless-1\"]}]".into()
            } else if scenario.starts_with("unit1b-fika-") && line.contains("/spt-server/json") {
                "{\"State\":{\"Status\":\"exited\",\"Running\":false}}".into()
            } else if scenario.starts_with("unit1b-fika-")
                && line.contains("/json")
                && !line.contains("/fika-headless-1/")
            {
                code = 404;
                "{\"message\":\"not found\"}".into()
            } else if scenario.starts_with("unit1b-boot-") && line.starts_with("DELETE ") {
                if scenario == "unit1b-boot-remove-fail" {
                    code = 500;
                    "{\"message\":\"owned removal failed\"}".into()
                } else {
                    created = false;
                    running = false;
                    code = 204;
                    String::new()
                }
            } else if scenario.starts_with("generation-") && line.contains("/version") {
                // Bound whole convergence before external image/Fika acquisition.
                "{\"Version\":\"3.0\"}".into()
            } else if scenario.starts_with("generation-") && line.contains("/containers/json") {
                "[{\"Id\":\"owned-id\",\"Names\":[\"/fika-headless-1\"]}]".into()
            } else if scenario.starts_with("generation-") && line.starts_with("DELETE ") {
                created = false;
                running = false;
                code = 204;
                String::new()
            } else if line.contains("/create?") {
                created = true;
                headless_present = true;
                let request: serde_json::Value =
                    serde_json::from_slice(&request[header_end..]).unwrap();
                let binds = request["HostConfig"]["Binds"].as_array().unwrap();
                assert!(
                    binds.iter().any(|bind| bind.as_str()
                        == Some(&format!(
                            "{}:/opt/tarkov:rw,Z",
                            dirs.headless_runtime(1).display()
                        ))),
                    "clean creation requires the canonical private host bind"
                );
                assert!(
                    binds.iter().any(|bind| bind.as_str()
                        == Some(&format!(
                            "{}:/.wine:rw,Z",
                            dirs.headless_overlay(1).join("wine-prefix").display()
                        ))),
                    "Wine state must remain client-private"
                );
                assert!(!binds
                    .iter()
                    .any(|bind| bind.as_str().unwrap().contains(":O,")));
                "{\"Id\":\"owned-id\",\"Warnings\":[]}".into()
            } else if line.contains("/json") {
                let status = if running {
                    "running"
                } else if created && starts == 0 {
                    "created"
                } else {
                    "exited"
                };
                let binds = if created && starts == 0 {
                    vec![]
                } else {
                    vec![format!(
                        "{}:/opt/tarkov:Z",
                        dirs.headless_runtime(1).display()
                    )]
                };
                let mut response = serde_json::json!({"Id":if scenario=="wrong-id"&&created{"foreign-id"}else{"owned-id"},"Name":"/fika-headless-1","Config":{"Labels":{"managed-by":"quma","quma.managed-by":"quartermaster-clients","quma.client.index":"1"}},"State":{"Status":status,"Running":running,"Paused":false,"Restarting":false,"Pid":if running{123}else{0}},"HostConfig":{"Binds":binds},"Mounts":[]});
                if scenario == "bootstrap-unknown-consumer" {
                    response["State"] = serde_json::json!({});
                }
                response.to_string()
            } else if line.contains("/start") {
                assert!(
                    crate::server_transition::TransitionGuard::try_acquire(&dirs).is_err(),
                    "headless Start without installation ownership"
                );
                if scenario == "bootstrap-first-boot" || scenario == "scale-private-live" {
                    assert!(
                        dirs.root.join("server-ready").is_file(),
                        "headless boot preceded server readiness"
                    );
                    assert!(dirs.spt_overlay().is_mounted().unwrap());
                    assert_eq!(
                        std::fs::read(
                            dirs.headless_runtime(1)
                                .join("BepInEx/plugins/Fika/Fika.Headless.dll")
                        )
                        .unwrap(),
                        b"new DLL"
                    );
                }
                if ["clean-shared", "shared-excluded"].contains(&scenario.as_str())
                    || copied_up_case
                {
                    for name in ["Fika.Core.dll", "Fika.Headless.dll", "Included.dll"] {
                        let relative = format!("BepInEx/plugins/{name}");
                        assert_eq!(
                            std::fs::read(dirs.headless_runtime(1).join(&relative)).unwrap(),
                            name.as_bytes(),
                            "shared-only required plugin missing before boot"
                        );
                        assert!(!dirs.headless_base.join(&relative).exists());
                    }
                    assert_eq!(
                        dirs.headless_runtime(1)
                            .join("BepInEx/plugins/Excluded.dll")
                            .exists(),
                        scenario != "shared-excluded"
                    );
                }
                assert!(
                    dirs.root.join("headless-policy/client-1").is_dir(),
                    "start before preparation"
                );
                if scenario == "native" || scenario.starts_with("generation-") {
                    let journal = std::fs::read_to_string(
                        dirs.root.join("headless-policy/client-1/journal.json"),
                    )
                    .unwrap();
                    assert!(
                        journal.contains("hidden"),
                        "native exclusion unfinished at start"
                    );
                }
                assert!(
                    super::PolicyOperationGuard::acquire(&dirs, 1).is_err(),
                    "start without operation guard"
                );
                starts += 1;
                if scenario == "boot-policy-change" && starts == 1 {
                    Database::open(&dirs.db_path())
                        .unwrap()
                        .conn()
                        .execute("DROP TABLE mod_groups", [])
                        .unwrap();
                }
                running = !scenario.starts_with("unit1b-boot-");
                code = 204;
                if scenario == "unit1b-boot-unmount-fail" {
                    std::fs::write(dirs.root.join("fail-unmount"), b"injected").unwrap();
                }
                if !scenario.starts_with("unit1b-boot-") && scenario != "unit1d-existing-config" {
                    let cfg = dirs
                        .headless_upper(1)
                        .join("BepInEx/config/com.fika.core.cfg");
                    std::fs::create_dir_all(cfg.parent().unwrap()).unwrap();
                    std::fs::write(cfg, "[Network]\nUDPPort = 0\n").unwrap();
                }
                String::new()
            } else if line.contains("/stop") {
                if scenario == "unit1b-boot-stop-fail" {
                    code = 500;
                    "{\"message\":\"owned stop failed\"}".into()
                } else {
                    code = if copied_up_case && !running { 304 } else { 204 };
                    running = false;
                    String::new()
                }
            } else if line.contains("/wait") {
                if scenario == "crash" {
                    "{\"StatusCode\":1,\"Error\":{\"Message\":\"crash\"}}".into()
                } else {
                    "{\"StatusCode\":0}".into()
                }
            } else {
                code = 500;
                "{\"message\":\"unexpected API\"}".into()
            };
            let _=write!(stream,"HTTP/1.1 {code} Result\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",payload.len());
        }
    });
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name, "--nocapture"])
        .env("QUMA_TASK2_ROOT", tmp.path())
        .env("QUMA_TASK2_CASE", case)
        .env(
            "PATH",
            format!(
                "{}:{}",
                tmp.path().join("bin").display(),
                std::env::var("PATH").unwrap()
            ),
        )
        .env("DOCKER_HOST", format!("unix://{}", socket.display()))
        .output()
        .unwrap();
    done.store(true, Ordering::SeqCst);
    let server_result = join.join();
    let cleanup = (1..=crate::config::MAX_HEADLESS_CLIENTS)
        .try_for_each(|client| dirs.headless_overlay_mount(client).unmount())
        .and_then(|_| dirs.spt_overlay().unmount());
    if let Err(error) = cleanup {
        let preserved = tmp.keep();
        panic!(
            "fixture unmount failed; preserving {}: {error:#}",
            preserved.display()
        );
    }
    server_result.unwrap();
    assert!(
        out.status.success(),
        "{case}: {}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let calls = calls.lock().unwrap();
    if case.starts_with("generation-") {
        assert!(
            calls.iter().any(|s| s.starts_with("DELETE ")),
            "must exercise container teardown"
        );
        assert_eq!(
            calls.iter().filter(|s| s.contains("/start")).count(),
            1,
            "replacement starts exactly once"
        );
    }
    if case.starts_with("unit1d-copied-up-") {
        assert_eq!(
            calls.iter().filter(|line| line.contains("/start")).count(),
            2
        );
        assert!(!calls.iter().any(|line| line.starts_with("DELETE ")));
        assert!(
            calls.iter().any(|line| line.contains("/owned-id/stop")),
            "copy-up sequence must stop the inspected owned ID"
        );
        assert_eq!(
            calls
                .iter()
                .filter(|line| line.contains("/containers/json"))
                .count(),
            2,
            "publication authority must inspect and reinspect actual created consumers"
        );
    }
    if case == "unit1d-existing-config" {
        assert_eq!(
            calls.iter().filter(|line| line.contains("/start")).count(),
            1
        );
        assert!(!calls.iter().any(|line| line.contains("/stop") || line.starts_with("DELETE ")),
            "an already-configured owned creation must not perform a config-generation boot/stop: {calls:?}");
    }
    if case == "boot-policy-change" {
        assert_eq!(calls.iter().filter(|s| s.contains("/start")).count(), 1);
        assert!(calls.iter().any(|s| s.contains("/stop")));
    }
    if case.starts_with("unit1b-boot-") {
        assert_eq!(
            calls.iter().filter(|line| line.contains("/start")).count(),
            1
        );
        let logs = calls
            .iter()
            .position(|line| line.contains("/logs?"))
            .expect("startup diagnostics omitted");
        let stop = calls
            .iter()
            .position(|line| line.contains("/stop"))
            .expect("owned stop omitted");
        assert!(logs < stop, "startup logs must be captured before cleanup");
        let removed = calls.iter().position(|line| line.starts_with("DELETE "));
        if ["unit1b-boot-stop-fail", "unit1b-boot-unmount-fail"].contains(&case) {
            assert!(
                removed.is_none(),
                "cleanup continued after unsafe stop/unmount"
            );
        } else {
            let removed = removed.expect("new owned container not removed");
            assert!(stop < removed);
            assert!(
                calls[removed].contains("/owned-id?"),
                "cleanup must remove the owned ID, never an unchecked name"
            );
        }
    }
    if case.starts_with("unit1b-fika-") {
        assert!(!calls.iter().any(|line| line.contains("/start")
            || line.contains("/stop")
            || line.starts_with("DELETE ")));
    }
    if case.starts_with("bootstrap-current-") {
        assert!(
            calls.is_empty(),
            "current bootstrap must not prepare or control consumers: {calls:?}"
        );
    } else if case.starts_with("bootstrap-") && case != "bootstrap-first-boot" {
        assert!(!calls.iter().any(|line| line.contains("/start")
            || line.contains("/stop")
            || line.starts_with("DELETE ")));
    }
    if case == "bootstrap-first-boot" || case == "scale-private-live" {
        assert_eq!(
            calls
                .iter()
                .filter(|line| line.contains("/spt-server/start"))
                .count(),
            1
        );
        assert_eq!(
            calls
                .iter()
                .filter(|line| line.contains("/fika-headless-1/start"))
                .count(),
            if case == "bootstrap-first-boot" { 2 } else { 1 }
        );
    }
    if case == "scale-private-live" {
        let stop = calls
            .iter()
            .position(|line| line.contains("/spt-server/stop"))
            .unwrap();
        let start = calls
            .iter()
            .position(|line| line.contains("/spt-server/start"))
            .unwrap();
        let client_stop = calls
            .iter()
            .position(|line| line.contains("/fika-headless-1/stop"))
            .unwrap();
        assert!(
            stop < start && start < client_stop,
            "private edit must not stop headless merely to publish: {calls:?}"
        );
    }
    if case == "scale-down-private" {
        let stop = calls
            .iter()
            .position(|line| line.contains("/spt-server/stop"))
            .unwrap();
        let start = calls
            .iter()
            .position(|line| line.contains("/spt-server/start"))
            .unwrap();
        assert!(stop < start);
        assert!(!calls
            .iter()
            .any(|line| line.contains("/fika-headless-1/start")));
    }
    if case == "affinity-running" {
        assert_eq!(calls.iter().filter(|s| s.contains("/start")).count(), 2);
        assert_eq!(
            calls.iter().filter(|s| s.contains("/stop")).count(),
            1,
            "running affinity refresh must not stop or restart clients"
        );
    }
    if [
        "valid",
        "native",
        "preconfigured",
        "memory",
        "graceful-valid",
        "root-start",
        "clean-shared",
        "shared-excluded",
    ]
    .contains(&case)
    {
        let expected = if ["valid", "native", "clean-shared", "shared-excluded"].contains(&case) {
            2
        } else {
            1
        };
        assert_eq!(
            calls.iter().filter(|s| s.contains("/start")).count(),
            expected,
            "successful orchestration omitted a start: {calls:?}"
        );
    }
    if case.starts_with("busy-") {
        assert!(
            calls.is_empty(),
            "busy operation made external calls: {calls:?}"
        );
    }
    if [
        "invalid",
        "clean",
        "crash",
        "wrong-id",
        "cancel",
        "memory-invalid",
        "memory-raid",
        "memory-manual",
        "graceful-invalid",
        "graceful-raid",
        "graceful-manual",
    ]
    .contains(&case)
    {
        assert!(
            !calls.iter().any(|s| s.contains("/start")),
            "failed preparation started: {calls:?}"
        );
    }
}
