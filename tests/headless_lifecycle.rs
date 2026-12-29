//! Behavioral lifecycle tests against a disposable Docker API, never a daemon.
#![allow(clippy::unwrap_used)]
use spt_quartermaster::{
    client::{ClientHealth, ClientState, ContainerStatus},
    config::Config,
    container::ContainerManager,
    db::Database,
    dirs::QumaDirs,
    forge::client::ForgeClient,
    headless::{service::LifecycleAction, HeadlessService},
};
use std::{
    collections::BTreeSet,
    io::{Read, Write},
    net::TcpListener,
    os::unix::net::UnixListener,
    path::Path,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};

const SOURCE: &str = "SPT_Runtime/user/mods/Example/bundles/assets/example.bundle";
const DESTINATION: &str = "SPT_Runtime/user/cache/bundles/A57B32FD/assets/example.bundle";
const PAYLOAD: &[u8] = b"bundle";
const MANIFEST: &str = r#"[{"ModPath":"user/mods/Example","FileName":"assets/example.bundle","Crc":2776314621,"Size":6}]"#;

// These declarations are made before any lifecycle call, not learned from a receipt.
fn expected_inventory() -> String {
    use sha2::{Digest, Sha256};
    let mut hash = Sha256::new();
    hash.update(DESTINATION.as_bytes());
    hash.update([0]);
    hash.update(SOURCE.as_bytes());
    hash.update([0]);
    hash.update(format!("{:x}", Sha256::digest(PAYLOAD)).as_bytes());
    hash.update((PAYLOAD.len() as u64).to_le_bytes());
    format!("{:x}", hash.finalize())
}

fn private_publication_paths(upper: &Path) -> Result<BTreeSet<std::path::PathBuf>, String> {
    fn visit(
        upper: &Path,
        dir: &Path,
        found: &mut BTreeSet<std::path::PathBuf>,
    ) -> Result<(), String> {
        for entry in std::fs::read_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))? {
            let path = entry.map_err(|e| e.to_string())?.path();
            let kind = std::fs::symlink_metadata(&path)
                .map_err(|e| e.to_string())?
                .file_type();
            if kind.is_dir() {
                visit(upper, &path, found)?;
            } else if kind.is_file() {
                found.insert(
                    path.strip_prefix(upper)
                        .map_err(|e| e.to_string())?
                        .to_owned(),
                );
            } else {
                return Err(format!(
                    "nonregular or aliased private publication path: {}",
                    path.display()
                ));
            }
        }
        Ok(())
    }

    let mut found = BTreeSet::new();
    for scope in [
        "BepInEx/plugins",
        "BepInEx/patchers",
        "BepInEx/config",
        "SPT_Runtime/user/cache/bundles",
    ] {
        let mut path = upper.to_owned();
        for component in Path::new(scope).components() {
            path.push(component);
            match std::fs::symlink_metadata(&path) {
                Ok(meta) if meta.file_type().is_dir() => (),
                Ok(_) => {
                    return Err(format!(
                        "non-directory or aliased publication scope: {}",
                        path.display()
                    ))
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
                Err(e) => return Err(format!("{}: {e}", path.display())),
            }
            if path == upper.join(scope) {
                visit(upper, &path, &mut found)?;
            }
        }
    }
    Ok(found)
}

fn assert_prepared(root: &Path, inventory: &str) -> Result<(), String> {
    use sha2::{Digest, Sha256};
    use std::os::unix::fs::MetadataExt;
    let dirs = QumaDirs::from_root(root.to_owned());
    let upper = dirs.headless_upper(1);
    let expected = BTreeSet::from([
        std::path::PathBuf::from(DESTINATION),
        std::path::PathBuf::from("BepInEx/config/player.cfg"), // independent preserved-client allowlist
    ]);
    let found = private_publication_paths(&upper)?;
    if found != expected {
        return Err(format!(
            "private publication membership mismatch: expected {expected:?}, found {found:?}"
        ));
    }
    if std::fs::read(upper.join("BepInEx/config/player.cfg")).map_err(|e| e.to_string())?
        != b"player settings"
    {
        return Err("preserved client config changed".into());
    }
    let target = upper.join(DESTINATION);
    let bytes = std::fs::read(&target).map_err(|e| format!("private payload: {e}"))?;
    if bytes != PAYLOAD
        || bytes.len() != PAYLOAD.len()
        || format!("{:x}", Sha256::digest(&bytes)) != format!("{:x}", Sha256::digest(PAYLOAD))
    {
        return Err("private payload bytes/hash/size mismatch".into());
    }
    let receipt: serde_json::Value = serde_json::from_slice(
        &std::fs::read(root.join("headless-policy/client-1/preparation.json"))
            .map_err(|e| format!("receipt: {e}"))?,
    )
    .map_err(|e| format!("receipt JSON: {e}"))?;
    let metadata = std::fs::metadata(&upper).map_err(|e| e.to_string())?;
    let files = receipt["files"]
        .as_object()
        .ok_or("receipt files missing")?;
    if receipt["version"] != 2
        || receipt["inventory"] != inventory
        || receipt["upper_dev"] != metadata.dev()
        || receipt["upper_ino"] != metadata.ino()
        || files.len() != 1
        || !files.contains_key(DESTINATION)
        || files[DESTINATION]["digest"] != format!("{:x}", Sha256::digest(PAYLOAD))
        || files[DESTINATION]["size"] != PAYLOAD.len() as u64
    {
        return Err(format!("receipt identity/membership mismatch: {receipt}"));
    }
    Ok(())
}

#[test]
fn lifecycle_private_membership_oracle_sensitivity() {
    use sha2::{Digest, Sha256};
    use std::os::unix::fs::MetadataExt;
    let mut missed = Vec::new();
    for (case, scope) in [
        ("extra-private-BepInEx-plugins", "BepInEx/plugins"),
        ("extra-private-BepInEx-patchers", "BepInEx/patchers"),
        ("extra-private-BepInEx-config", "BepInEx/config"),
        (
            "extra-private-SPT_Runtime-user-cache-bundles",
            "SPT_Runtime/user/cache/bundles",
        ),
    ] {
        // Synthetic oracle INPUT only: this test does not execute preparation.
        let tmp = tempfile::tempdir().unwrap();
        let dirs = QumaDirs::from_root(tmp.path().to_owned());
        let upper = dirs.headless_upper(1);
        let target = upper.join(DESTINATION);
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        std::fs::write(&target, PAYLOAD).unwrap();
        let preserved = upper.join("BepInEx/config/player.cfg");
        std::fs::create_dir_all(preserved.parent().unwrap()).unwrap();
        std::fs::write(preserved, b"player settings").unwrap();
        let meta = std::fs::metadata(&upper).unwrap();
        let mut files = serde_json::Map::new();
        files.insert(
            DESTINATION.into(),
            serde_json::json!({
                "digest": format!("{:x}", Sha256::digest(PAYLOAD)), "size": PAYLOAD.len()
            }),
        );
        let receipt = serde_json::json!({
            "version": 2, "inventory": expected_inventory(),
            "upper_dev": meta.dev(), "upper_ino": meta.ino(), "files": files
        });
        let receipt_path = dirs.root.join("headless-policy/client-1/preparation.json");
        std::fs::create_dir_all(receipt_path.parent().unwrap()).unwrap();
        std::fs::write(receipt_path, serde_json::to_vec(&receipt).unwrap()).unwrap();
        let baseline = assert_prepared(tmp.path(), &expected_inventory());
        let extra = upper.join(scope).join("unexpected.dat");
        std::fs::create_dir_all(extra.parent().unwrap()).unwrap();
        std::fs::write(extra, b"owned unexpected fixture file").unwrap();
        let injected = assert_prepared(tmp.path(), &expected_inventory());
        let detected = injected.is_err();
        println!("ORACLE case={case} synthetic=true baseline={baseline:?} injected={injected:?} detected={detected}");
        let removed = tmp.close();
        assert!(removed.is_ok(), "{case} fixture removal: {removed:?}");
        if baseline.is_err() || !detected {
            missed.push(case);
        }
    }
    assert!(
        missed.is_empty(),
        "private membership oracle misses {missed:?}"
    );
}

fn append_trace(path: &Path, line: &str) -> std::io::Result<()> {
    writeln!(
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)?,
        "{line}"
    )
}

fn trace(path: &Path) -> Vec<String> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect()
}

struct OwnedManifest {
    port: u16,
    requests: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    thread: std::thread::JoinHandle<Result<(), String>>,
}

impl OwnedManifest {
    fn start(trace_path: std::path::PathBuf) -> Self {
        use rustls::pki_types::PrivatePkcs8KeyDer;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let cert = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
        let config = Arc::new(
            rustls::ServerConfig::builder()
                .with_no_client_auth()
                .with_single_cert(
                    vec![cert.cert.der().clone()],
                    PrivatePkcs8KeyDer::from(cert.signing_key.serialize_der()).into(),
                )
                .unwrap(),
        );
        let stop = Arc::new(AtomicBool::new(false));
        let requests = Arc::new(AtomicUsize::new(0));
        let (ending, count) = (stop.clone(), requests.clone());
        let thread = std::thread::spawn(move || -> Result<(), String> {
            while !ending.load(Ordering::SeqCst) {
                let (socket, _) = match listener.accept() {
                    Ok(pair) => pair,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(2));
                        continue;
                    }
                    Err(e) => return Err(format!("HTTPS accept: {e}")),
                };
                socket
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .map_err(|e| e.to_string())?;
                socket
                    .set_write_timeout(Some(Duration::from_secs(5)))
                    .map_err(|e| e.to_string())?;
                let mut stream = rustls::StreamOwned::new(
                    rustls::ServerConnection::new(config.clone()).map_err(|e| e.to_string())?,
                    socket,
                );
                let mut bytes = Vec::new();
                let mut buf = [0; 1024];
                while !bytes.windows(4).any(|w| w == b"\r\n\r\n") {
                    let n = stream
                        .read(&mut buf)
                        .map_err(|e| format!("HTTPS read: {e}"))?;
                    if n == 0 {
                        break;
                    }
                    bytes.extend_from_slice(&buf[..n]);
                    if bytes.len() > 16384 {
                        return Err("oversized HTTPS request".into());
                    }
                }
                let line = String::from_utf8_lossy(&bytes)
                    .lines()
                    .next()
                    .unwrap_or("")
                    .to_owned();
                append_trace(&trace_path, &line).map_err(|e| e.to_string())?;
                if line == "GET /singleplayer/bundles HTTP/1.1"
                    && String::from_utf8_lossy(&bytes)
                        .to_ascii_lowercase()
                        .contains("responsecompressed: 0")
                {
                    count.fetch_add(1, Ordering::SeqCst);
                    write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{MANIFEST}", MANIFEST.len()).map_err(|e| e.to_string())?;
                } else {
                    write!(
                        stream,
                        "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    )
                    .map_err(|e| e.to_string())?;
                }
                stream.flush().map_err(|e| e.to_string())?;
            }
            Ok(())
        });
        Self {
            port,
            requests,
            stop,
            thread,
        }
    }

    fn stop_join(self) -> Result<(usize, bool), String> {
        self.stop.store(true, Ordering::SeqCst);
        self.thread
            .join()
            .map_err(|_| "HTTPS actor panicked".to_owned())??;
        let closed = TcpListener::bind(("127.0.0.1", self.port)).is_ok();
        Ok((self.requests.load(Ordering::SeqCst), closed))
    }
}

#[test]
fn explicit_lifecycle_enforces_current_policy_before_start() {
    if let Some(root) = std::env::var_os("QUMA_LIFECYCLE_ROOT") {
        let dirs = Arc::new(QumaDirs::from_root(root.into()));
        let db = Arc::new(parking_lot::Mutex::new(
            Database::open(&dirs.db_path()).unwrap(),
        ));
        let case = std::env::var("QUMA_LIFECYCLE_CASE").unwrap();
        if case.contains("invalid") {
            db.lock()
                .conn()
                .execute("DROP TABLE mod_groups", [])
                .unwrap();
        }
        let states = Arc::new(tokio::sync::RwLock::new(vec![ClientState {
            index: 1,
            container_name: "fika-headless-1".into(),
            container_status: ContainerStatus::Stopped,
            fika_status: None,
            players: vec![],
            cpu_percent: None,
            memory_mb: None,
            restart_count: 0,
            last_restart: None,
            health: ClientHealth::Down,
            restarting: false,
            consecutive_failures: 0,
            first_seen: chrono::Utc::now(),
            manually_stopped: true,
            profile_id: Some("profile".into()),
            prev_fika_status: None,
        }]));
        let loaded_config = Config::load(&dirs.config_path()).unwrap();
        let owned_port: u16 = std::env::var("QUMA_LIFECYCLE_MANIFEST_PORT")
            .unwrap()
            .parse()
            .unwrap();
        assert_ne!(owned_port, 0, "owned manifest listener must have a port");
        assert_eq!(
            spt_quartermaster::server_detect::resolve_server_addr(&loaded_config, &dirs),
            ("127.0.0.1".into(), owned_port),
            "service config must resolve to the owned manifest listener",
        );
        let (events, _) = tokio::sync::broadcast::channel(8);
        let svc = HeadlessService::new(
            ContainerManager::new(1).unwrap(),
            Arc::new(parking_lot::RwLock::new(loaded_config)),
            dirs.config_path(),
            Arc::new(parking_lot::Mutex::new(())),
            dirs.clone(),
            db.clone(),
            Arc::new(AtomicBool::new(false)),
            states.clone(),
            None,
            Arc::new(parking_lot::Mutex::new(())),
            ForgeClient::new().unwrap(),
            events,
        );
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let action = if case.starts_with("restart-") {
                LifecycleAction::Restart
            } else {
                LifecycleAction::Start
            };
            let result = svc.client_lifecycle(1, action).await;
            eprintln!("case={case} baseline_result={result:?}");
            if case.contains("invalid") {
                let err = result.expect_err("invalid policy must prevent start");
                assert!(err.to_string().contains("mod_groups"), "wrong refusal: {err}");
                assert!(states.read().await[0].manually_stopped);
            } else {
                result.unwrap_or_else(|e| panic!("case={case} baseline failure: {e}"));
                assert!(!states.read().await[0].manually_stopped);
            }
            let docker = trace(&dirs.root.join("docker-trace"));
            let manifest = trace(&dirs.root.join("manifest-trace"));
            println!("CASE={case} PHASE=baseline docker={docker:?} manifest={manifest:?} manual={}", states.read().await[0].manually_stopped);
            if case == "current" {
                let receipt_before = std::fs::read(dirs.root.join("headless-policy/client-1/preparation.json")).unwrap();
                let private_before = std::fs::read(dirs.headless_upper(1).join(DESTINATION)).unwrap();
                svc.client_lifecycle(1, LifecycleAction::Stop)
                    .await
                    .unwrap();
                assert!(states.read().await[0].manually_stopped);
                db.lock()
                    .conn()
                    .execute("DROP TABLE mod_groups", [])
                    .unwrap();
                let refusal = svc.client_lifecycle(1, LifecycleAction::Start).await
                    .expect_err("changed policy must refuse a second start");
                eprintln!("case=current refusal_result={refusal:?}");
                assert!(refusal.to_string().contains("mod_groups"), "wrong refusal: {refusal}");
                assert!(states.read().await[0].manually_stopped);
                assert_eq!(std::fs::read(dirs.root.join("headless-policy/client-1/preparation.json")).unwrap(), receipt_before);
                assert_eq!(std::fs::read(dirs.headless_upper(1).join(DESTINATION)).unwrap(), private_before);
                let docker = trace(&dirs.root.join("docker-trace"));
                let manifest = trace(&dirs.root.join("manifest-trace"));
                assert_eq!(manifest.len(), 1, "refusal must not fetch inventory");
                assert_eq!(docker.iter().filter(|line| line.contains("/start")).count(), 1);
                println!("CASE=current PHASE=refusal docker={docker:?} manifest={manifest:?} manual=true");
            }
        });
        return;
    }
    let mut failures = Vec::new();
    for case in [
        "invalid",
        "valid",
        "restart-invalid",
        "restart-valid",
        "current",
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let dirs = QumaDirs::from_root(tmp.path().to_owned());
        for p in [
            dirs.headless_base.clone(),
            dirs.headless_upper(1),
            dirs.headless_work(1),
            dirs.mod_overlay(),
        ] {
            std::fs::create_dir_all(p).unwrap();
        }
        let source = dirs.mod_overlay().join(SOURCE);
        std::fs::create_dir_all(source.parent().unwrap()).unwrap();
        std::fs::write(&source, PAYLOAD).unwrap();
        for (name, bytes) in [
            (
                dirs.headless_upper(1).join("BepInEx/config/player.cfg"),
                b"player settings".as_slice(),
            ),
            (
                dirs.headless_upper(1).join("user/profiles/profile.json"),
                b"player profile",
            ),
            (
                dirs.headless_overlay(1).join("wine-prefix/user.reg"),
                b"wine settings",
            ),
            (dirs.root.join("queue/queued.txt"), b"queued"),
            (dirs.spt_server.join("shared.txt"), b"shared"),
        ] {
            std::fs::create_dir_all(name.parent().unwrap()).unwrap();
            std::fs::write(name, bytes).unwrap();
        }
        let inventory = expected_inventory();
        assert!(!dirs.headless_upper(1).join(DESTINATION).exists());
        assert!(!dirs
            .root
            .join("headless-policy/client-1/preparation.json")
            .exists());
        let manifest = OwnedManifest::start(tmp.path().join("manifest-trace"));
        let mut config = Config::default();
        config.server_host = Some("127.0.0.1".into());
        config.server_port = Some(manifest.port);
        config.save(&dirs.config_path()).unwrap();
        drop(Database::open(&dirs.db_path()).unwrap());
        let socket = tmp.path().join("docker.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        let done = Arc::new(AtomicBool::new(false));
        let stop = done.clone();
        let root = tmp.path().to_owned();
        let docker_errors = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let recorded_errors = docker_errors.clone();
        let expected = inventory.clone();
        let join = std::thread::spawn(move || -> Result<(), String> {
            let mut running = case.starts_with("restart-");
            while !stop.load(Ordering::SeqCst) {
                let (mut stream, _) = match listener.accept() {
                    Ok(s) => s,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(std::time::Duration::from_millis(2));
                        continue;
                    }
                    Err(e) => return Err(format!("Docker accept: {e}")),
                };
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .map_err(|e| e.to_string())?;
                stream
                    .set_write_timeout(Some(Duration::from_secs(5)))
                    .map_err(|e| e.to_string())?;
                let mut bytes = Vec::new();
                let mut buf = [0; 4096];
                while !bytes.windows(4).any(|b| b == b"\r\n\r\n") {
                    let n = stream
                        .read(&mut buf)
                        .map_err(|e| format!("Docker read: {e}"))?;
                    if n == 0 {
                        break;
                    }
                    bytes.extend_from_slice(&buf[..n]);
                    if bytes.len() > 16384 {
                        return Err("oversized Docker request".into());
                    }
                }
                let request = String::from_utf8(bytes).map_err(|e| e.to_string())?;
                let line = request.lines().next().unwrap_or("").to_owned();
                append_trace(&root.join("docker-trace"), &line).map_err(|e| e.to_string())?;
                let (code, body) = if line == "GET /containers/fika-headless-1/json HTTP/1.1" {
                    (200,serde_json::json!({"Id":"owned-id","Name":"/fika-headless-1","Config":{"Labels":{"managed-by":"quma","quma.managed-by":"quartermaster-clients","quma.client.index":"1"}},"State":{"Status":if running{"running"}else{"exited"},"Running":running,"Paused":false,"Restarting":false,"Pid":if running{123}else{0}},"HostConfig":{"Binds":[format!("{}:/opt/tarkov:O,upperdir={},workdir={}",root.join("headless").display(),root.join("overlays/headless/client-1/upper").display(),root.join("overlays/headless/client-1/work").display())]}}).to_string())
                } else if line == "POST /containers/fika-headless-1/start HTTP/1.1"
                    || line == "POST /containers/fika-headless-1/stop?t=1 HTTP/1.1"
                {
                    let starting = line.contains("/start");
                    let guarded =
                        spt_quartermaster::headless::exclusions::PolicyOperationGuard::acquire(
                            &QumaDirs::from_root(root.clone()),
                            1,
                        )
                        .is_err();
                    let checked = if !guarded {
                        Err("control request outside operation guard".to_owned())
                    } else if starting {
                        assert_prepared(&root, &expected)
                    } else {
                        Ok(())
                    };
                    if let Err(error) = checked {
                        recorded_errors
                            .lock()
                            .unwrap()
                            .push(format!("{line}: {error}"));
                        (500, "{\"message\":\"fixture oracle failed\"}".into())
                    } else {
                        running = starting;
                        (204, String::new())
                    }
                } else {
                    recorded_errors
                        .lock()
                        .unwrap()
                        .push(format!("unexpected Docker request: {line}"));
                    (500, "{\"message\":\"unexpected lifecycle request\"}".into())
                };
                write!(stream,"HTTP/1.1 {code} Result\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len()).map_err(|e| format!("Docker write: {e}"))?;
            }
            Ok(())
        });
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "explicit_lifecycle_enforces_current_policy_before_start",
                "--nocapture",
            ])
            .env("QUMA_LIFECYCLE_ROOT", tmp.path())
            .env("QUMA_LIFECYCLE_CASE", case)
            .env("QUMA_LIFECYCLE_MANIFEST_PORT", manifest.port.to_string())
            .env("DOCKER_HOST", format!("unix://{}", socket.display()))
            .env_remove("QUMA_SERVER_HOST")
            .env_remove("QUMA_SERVER_PORT")
            .env_remove("QUMA_TASK2_ROOT")
            .env("NO_PROXY", "127.0.0.1,localhost")
            .env("no_proxy", "127.0.0.1,localhost")
            .output();
        done.store(true, Ordering::SeqCst);
        let docker_join = join.join();
        let tls_join = manifest.stop_join();
        let docker = trace(&tmp.path().join("docker-trace"));
        let https = trace(&tmp.path().join("manifest-trace"));
        let mut case_errors = docker_errors.lock().unwrap().clone();
        if docker_join.as_ref().is_err() || docker_join.as_ref().is_ok_and(|r| r.is_err()) {
            case_errors.push(format!("Docker join: {docker_join:?}"));
        }
        if tls_join.as_ref().is_err() {
            case_errors.push(format!("HTTPS join: {tls_join:?}"));
        }
        let expected_manifests = usize::from(!case.contains("invalid"));
        if tls_join
            .as_ref()
            .is_ok_and(|(count, closed)| *count != expected_manifests || !closed)
            || https.len() != expected_manifests
            || https
                .iter()
                .any(|s| s != "GET /singleplayer/bundles HTTP/1.1")
        {
            case_errors.push(format!("HTTPS count/trace: {tls_join:?} {https:?}"));
        }
        let starts = docker.iter().filter(|s| s.contains("/start")).count();
        let stops = docker.iter().filter(|s| s.contains("/stop")).count();
        let expected_stops = usize::from(case == "current" || case.starts_with("restart-"));
        if starts != expected_manifests
            || (case != "restart-invalid" && stops != expected_stops)
            || (case == "restart-invalid" && stops > 1)
            || docker.iter().any(|s| {
                s != "GET /containers/fika-headless-1/json HTTP/1.1"
                    && s != "POST /containers/fika-headless-1/start HTTP/1.1"
                    && s != "POST /containers/fika-headless-1/stop?t=1 HTTP/1.1"
            })
        {
            case_errors.push(format!(
                "Docker count/trace starts={starts} stops={stops}: {docker:?}"
            ));
        }
        let (status, stdout, stderr) = match &output {
            Ok(out) => (
                out.status.to_string(),
                String::from_utf8_lossy(&out.stdout).into_owned(),
                String::from_utf8_lossy(&out.stderr).into_owned(),
            ),
            Err(e) => {
                case_errors.push(format!("child spawn/wait/reap failed: {e}"));
                ("unavailable".into(), String::new(), String::new())
            }
        };
        if !output.as_ref().is_ok_and(|out| out.status.success())
            || !stdout.contains(&format!("CASE={case} PHASE=baseline"))
            || (case == "current" && !stdout.contains("CASE=current PHASE=refusal"))
        {
            case_errors.push(format!(
                "child status={status}: stdout={stdout} stderr={stderr}"
            ));
        }
        if expected_manifests == 1 {
            if let Err(e) = assert_prepared(tmp.path(), &inventory) {
                case_errors.push(format!("final private state: {e}"));
            }
        } else if dirs.headless_upper(1).join(DESTINATION).exists()
            || dirs
                .root
                .join("headless-policy/client-1/preparation.json")
                .exists()
        {
            case_errors.push("refusal created private payload or receipt".into());
        }
        for (name, bytes) in [
            (
                dirs.headless_upper(1).join("BepInEx/config/player.cfg"),
                b"player settings".as_slice(),
            ),
            (
                dirs.headless_upper(1).join("user/profiles/profile.json"),
                b"player profile",
            ),
            (
                dirs.headless_overlay(1).join("wine-prefix/user.reg"),
                b"wine settings",
            ),
            (dirs.root.join("queue/queued.txt"), b"queued"),
            (dirs.spt_server.join("shared.txt"), b"shared"),
        ] {
            if !std::fs::read(&name).is_ok_and(|actual| actual == bytes) {
                case_errors.push(format!("sentinel changed: {}", name.display()));
            }
        }
        drop(docker_errors);
        let close = tmp.close();
        if let Err(e) = close {
            case_errors.push(format!("temporary state removal: {e}"));
        }
        println!("CASE={case} status={status} starts={starts} stops={stops} manifests={} docker_join={docker_join:?} tls_join={tls_join:?} temp_removed={} docker={docker:?} https={https:?} child_stdout={stdout:?} child_stderr={stderr:?}", https.len(), case_errors.iter().all(|s| !s.starts_with("temporary state removal")));
        failures.extend(case_errors.into_iter().map(|s| format!("{case}: {s}")));
    }
    assert!(
        failures.is_empty(),
        "lifecycle fixture failures: {failures:#?}"
    );
}

#[cfg(test)]
mod b1_cutover_isolation_checker {
    use std::{fs, process::Command};

    const LEFT: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const RIGHT: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    fn report(
        host: &str,
        uid: u32,
        socket: &str,
        ids: &[&str],
        peers: &[&str],
        state: &str,
    ) -> String {
        let ids = ids
            .iter()
            .map(|id| format!("\"{id}\""))
            .collect::<Vec<_>>()
            .join(",");
        let peers = peers
            .iter()
            .map(|id| format!("\"{id}\":\"{state}\""))
            .collect::<Vec<_>>()
            .join(",");
        format!(
            r#"{{"host_id":"{host}","uid":{uid},"socket":"{socket}","graphroot":"/run/user/{uid}/graph","runroot":"/run/user/{uid}/run","managed_ids":[{ids}],"local_inspect_ok":true,"peer_inspect":{{{peers}}}}}"#
        )
    }

    fn invoke(left: &str, right: &str) -> bool {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.json");
        let b = dir.path().join("b.json");
        fs::write(&a, left).unwrap();
        fs::write(&b, right).unwrap();
        let checker =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/check-headless-isolation.py");
        Command::new("python3")
            .arg(checker)
            .arg(a)
            .arg(b)
            .output()
            .unwrap()
            .status
            .success()
    }

    use std::path::Path;

    #[test]
    fn b1_cutover_accepts_separate_same_host_rootless_isolation() {
        assert!(invoke(
            &report(
                "host",
                1001,
                "/run/user/1001/podman.sock",
                &[LEFT],
                &[RIGHT],
                "not_found"
            ),
            &report(
                "host",
                1002,
                "/run/user/1002/podman.sock",
                &[RIGHT],
                &[LEFT],
                "not_found"
            )
        ));
    }

    #[test]
    fn b1_cutover_accepts_different_hosts() {
        assert!(invoke(
            &report("host-a", 1001, "sock-a", &[LEFT], &[RIGHT], "not_found"),
            &report("host-b", 1001, "sock-b", &[RIGHT], &[LEFT], "not_found")
        ));
    }

    #[test]
    fn b1_cutover_rejects_ambiguous_storage_and_duplicate_fields() {
        let a = report("host", 1001, "/a", &[LEFT], &[RIGHT], "not_found");
        let b = report("host", 1002, "/b", &[RIGHT], &[LEFT], "not_found");
        assert!(!invoke(
            &a,
            &b.replace("/run/user/1002/graph", "/run/user/1001/run/sub")
        ));
        assert!(!invoke(
            &a,
            &b.replace("\"uid\":1002", "\"uid\":1001,\"uid\":1002")
        ));
    }

    #[test]
    fn b1_cutover_rejects_shared_inventory() {
        assert!(!invoke(
            &report("a", 1, "a", &[LEFT], &[RIGHT], "not_found"),
            &report("b", 2, "b", &[LEFT], &[LEFT], "not_found")
        ));
    }

    #[test]
    fn b1_cutover_rejects_failed_or_missing_peer_inspection() {
        assert!(!invoke(
            &report("a", 1, "a", &[LEFT], &[RIGHT], "transport_error"),
            &report("b", 2, "b", &[RIGHT], &[LEFT], "not_found")
        ));
        assert!(!invoke(
            &report("a", 1, "a", &[LEFT], &[], "not_found"),
            &report("b", 2, "b", &[RIGHT], &[LEFT], "not_found")
        ));
    }

    #[test]
    fn b1_cutover_rejects_same_host_uid_endpoint_and_storage_collisions() {
        for (uid, socket) in [
            (0, "/run/root.sock"),
            (1001, "/run/user/1001/other.sock"),
            (1001, "/run/user/1001/podman.sock"),
            (1002, "/run/user/1001/podman.sock"),
        ] {
            assert!(!invoke(
                &report(
                    "host",
                    1001,
                    "/run/user/1001/podman.sock",
                    &[LEFT],
                    &[RIGHT],
                    "not_found"
                ),
                &report("host", uid, socket, &[RIGHT], &[LEFT], "not_found")
            ));
        }
    }
}
