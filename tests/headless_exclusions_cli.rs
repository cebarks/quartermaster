//! Real CLI + fake inspect-only Docker endpoint + real filesystem/FUSE engine.
#![allow(clippy::unwrap_used)]
use spt_quartermaster::{db::Database, dirs::QumaDirs};
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::os::unix::net::UnixListener;
use std::path::Path;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};

struct Server {
    _tmp: tempfile::TempDir,
    socket: std::path::PathBuf,
    calls: Arc<Mutex<Vec<String>>>,
    done: Arc<AtomicBool>,
    join: Option<std::thread::JoinHandle<()>>,
}
impl Server {
    fn new(status: u16, body: serde_json::Value) -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let socket = tmp.path().join("docker.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let done = Arc::new(AtomicBool::new(false));
        let (c, d) = (calls.clone(), done.clone());
        let join = std::thread::spawn(move || {
            while !d.load(Ordering::SeqCst) {
                let (mut stream, _) = match listener.accept() {
                    Ok(s) => s,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(std::time::Duration::from_millis(5));
                        continue;
                    }
                    Err(e) => panic!("{e}"),
                };
                stream
                    .set_read_timeout(Some(std::time::Duration::from_secs(3)))
                    .unwrap();
                let mut request = Vec::new();
                let mut b = [0; 1024];
                while !request.windows(4).any(|x| x == b"\r\n\r\n") {
                    let n = stream.read(&mut b).unwrap();
                    if n == 0 {
                        break;
                    }
                    request.extend_from_slice(&b[..n]);
                }
                let text = String::from_utf8(request).unwrap();
                let line = text.lines().next().unwrap_or("").to_owned();
                let mut recorded = c.lock().unwrap();
                let call_index = recorded.len();
                recorded.push(line.clone());
                drop(recorded);
                let client_call =
                    line.starts_with("GET ") && line.contains("/containers/fika-headless-1/json");
                let server_call = line.starts_with("GET ")
                    && line.contains("/containers/selected-spt/json")
                    && body.get("server").is_some();
                let allowed = client_call || server_call;
                let selected = if server_call {
                    &body["server"]
                } else {
                    body.get("client").unwrap_or(&body)
                };
                let code = if allowed && !selected.is_null() {
                    status
                } else if server_call {
                    404
                } else {
                    500
                };
                let payload = if allowed {
                    if let Some(responses) = selected.as_array() {
                        let ordinal = if server_call {
                            c.lock()
                                .unwrap()
                                .iter()
                                .filter(|s| s.contains("/containers/selected-spt/json"))
                                .count()
                                - 1
                        } else {
                            call_index
                        };
                        responses[ordinal.min(responses.len() - 1)].to_string()
                    } else {
                        selected.to_string()
                    }
                } else {
                    "{\"message\":\"unexpected control/API call\"}".into()
                };
                write!(stream,"HTTP/1.1 {code} Result\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",payload.len()).unwrap();
            }
        });
        Self {
            _tmp: tmp,
            socket,
            calls,
            done,
            join: Some(join),
        }
    }
}
impl Drop for Server {
    fn drop(&mut self) {
        self.done.store(true, Ordering::SeqCst);
        self.join.take().unwrap().join().unwrap();
    }
}

#[test]
fn b1_verify_cli_bogus_id_does_not_create_database_or_touch_runtime() {
    let tmp = tempfile::tempdir().unwrap();
    let dirs = QumaDirs::from_root(tmp.path().join("quma"));
    std::fs::create_dir_all(&dirs.spt_server).unwrap();
    std::fs::write(dirs.config_path(), "not needed for verify").unwrap();
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_quma"))
        .env_remove("QUMA_DIR")
        .env_remove("QUMA_SPT_DIR")
        .args([
            "--quma-dir",
            dirs.root.to_str().unwrap(),
            "headless",
            "verify-publication",
            "missing-write-id-123",
        ])
        .output()
        .expect("quma binary should be available to integration tests");
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("verify-publication never creates it"),
        "unexpected CLI refusal: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!dirs.db_path().exists(), "bogus verify created a database");
    assert!(!dirs.headless_policy_publication_dir().exists());
    assert!(!dirs.staging_dir().exists());
}

#[test]
fn b1_verify_cli_does_not_upgrade_pre_26_database() {
    let tmp = tempfile::tempdir().unwrap();
    let dirs = QumaDirs::from_root(tmp.path().join("quma"));
    std::fs::create_dir_all(&dirs.spt_server).unwrap();
    std::fs::write(dirs.config_path(), "not needed for verify").unwrap();
    let conn = rusqlite::Connection::open(dirs.db_path()).unwrap();
    conn.pragma_update(None, "user_version", 25).unwrap();
    drop(conn);

    let output = std::process::Command::new(env!("CARGO_BIN_EXE_quma"))
        .env_remove("QUMA_DIR")
        .env_remove("QUMA_SPT_DIR")
        .args([
            "--quma-dir",
            dirs.root.to_str().unwrap(),
            "headless",
            "verify-publication",
            "missing-write-id-123",
        ])
        .output()
        .expect("quma binary should be available to integration tests");

    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("requires database migration 026"));
    let conn = rusqlite::Connection::open(dirs.db_path()).unwrap();
    let version: i32 = conn
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .unwrap();
    assert_eq!(version, 25);
    let has_publication_table: i64 = conn
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = 'headless_publication'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(has_publication_table, 0);
}

#[test]
fn b1_verify_cli_exposes_only_an_opaque_write_id() {
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_quma"))
        .args(["headless", "verify-publication", "--help"])
        .output()
        .expect("quma binary should be available to integration tests");
    assert!(output.status.success());
    let help = String::from_utf8(output.stdout).unwrap();
    assert!(help.contains("WRITE_ID") || help.contains("write-id") || help.contains("write id"));
    assert!(!help.contains("--force"));
    assert!(!help.contains("--path"));
}

fn snapshot(root: &Path) -> BTreeMap<std::path::PathBuf, Vec<u8>> {
    fn walk(root: &Path, p: &Path, out: &mut BTreeMap<std::path::PathBuf, Vec<u8>>) {
        for e in std::fs::read_dir(p).unwrap() {
            let e = e.unwrap();
            let p = e.path();
            if p.is_dir() {
                out.insert(p.strip_prefix(root).unwrap().to_owned(), vec![]);
                walk(root, &p, out);
            } else {
                out.insert(
                    p.strip_prefix(root).unwrap().to_owned(),
                    std::fs::read(p).unwrap(),
                );
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(root, root, &mut out);
    out
}
struct Fixture {
    _tmp: tempfile::TempDir,
    dirs: QumaDirs,
}
impl Fixture {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let dirs = QumaDirs::from_root(tmp.path().to_owned());
        for p in [
            dirs.spt_server.clone(),
            dirs.headless_base.clone(),
            dirs.headless_upper(1),
            dirs.headless_work(1),
            dirs.mod_overlay(),
        ] {
            std::fs::create_dir_all(p).unwrap();
        }
        let runtime = dirs.spt_server.join("SPT_Runtime");
        let core = runtime.join("SPT_Data/configs/core.json");
        std::fs::create_dir_all(core.parent().unwrap()).unwrap();
        std::fs::write(&core, r#"{"compatibleTarkovVersion":"0.16.9-40743"}"#).unwrap();
        std::fs::write(
            runtime.join("SPT.Server.deps.json"),
            r#"{"libraries":{"SPT.Server/4.1.6-RELEASE":{}}}"#,
        )
        .unwrap();
        let db = Database::open(&dirs.db_path()).unwrap();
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
        let bytes = b"published";
        let hash = format!("{:032x}", xxhash_rust::xxh3::xxh3_128(bytes));
        db.insert_file(
            id,
            "BepInEx/plugins/Excluded.dll",
            Some(&hash),
            Some(bytes.len() as i64),
        )
        .unwrap();
        db.conn()
            .pragma_update(None, "journal_mode", "DELETE")
            .unwrap();
        drop(db);
        for root in [dirs.headless_upper(1), dirs.mod_overlay()] {
            std::fs::create_dir_all(root.join("BepInEx/plugins")).unwrap();
            std::fs::write(root.join("BepInEx/plugins/Excluded.dll"), bytes).unwrap();
        }
        std::fs::write(
            dirs.config_path(),
            b"intentionally invalid TOML; command must not read config",
        )
        .unwrap();
        Self { _tmp: tmp, dirs }
    }
    fn inspect(&self) -> serde_json::Value {
        serde_json::json!({"Id":"original-id","Name":"/fika-headless-1","Config":{"Labels":{"managed-by":"quma","quma.managed-by":"quartermaster-clients","quma.client.index":"1"},"Env":["PROFILE_ID=must-not-print"]},"State":{"Status":"exited","Running":false,"Paused":false,"Restarting":false,"Pid":0},"HostConfig":{"Binds":[format!("{}:/opt/tarkov:lowerdir={},upperdir={},workdir={},private,userxattr",self.dirs.root.join("storage/overlay-containers/original-id/userdata/overlay/123/merge").display(),self.dirs.headless_base.display(),self.dirs.headless_upper(1).display(),self.dirs.headless_work(1).display())]}})
    }
    fn run(&self, server: &Server, check: bool) -> std::process::Output {
        let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_quma"));
        cmd.env_remove("QUMA_DIR").env_remove("QUMA_SPT_DIR");
        cmd.current_dir(self.dirs.root.parent().unwrap());
        cmd.args([
            "--quma-dir",
            self.dirs.root.to_str().unwrap(),
            "headless",
            "reconcile-exclusions",
            "1",
        ]);
        if check {
            cmd.arg("--check");
        }
        cmd.env("DOCKER_HOST", format!("unix://{}", server.socket.display()))
            .output()
            .unwrap()
    }
}

// Only fixture-owned loopback HTTPS sockets are used by the preparation checks.
struct ManifestServer {
    port: u16,
    calls: Arc<Mutex<Vec<String>>>,
    done: Arc<AtomicBool>,
    join: Option<std::thread::JoinHandle<()>>,
}
impl ManifestServer {
    fn new() -> Self {
        Self::with_body("[]")
    }

    fn with_body(body: &'static str) -> Self {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let cert = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
        let config = Arc::new(
            rustls::ServerConfig::builder()
                .with_no_client_auth()
                .with_single_cert(
                    vec![cert.cert.der().clone()],
                    rustls::pki_types::PrivatePkcs8KeyDer::from(cert.signing_key.serialize_der())
                        .into(),
                )
                .unwrap(),
        );
        let calls = Arc::new(Mutex::new(Vec::new()));
        let done = Arc::new(AtomicBool::new(false));
        let (recorded, ending) = (calls.clone(), done.clone());
        let join = std::thread::spawn(move || {
            while !ending.load(Ordering::SeqCst) {
                let (socket, _) = match listener.accept() {
                    Ok(socket) => socket,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(std::time::Duration::from_millis(5));
                        continue;
                    }
                    Err(e) => panic!("manifest listener: {e}"),
                };
                socket
                    .set_read_timeout(Some(std::time::Duration::from_secs(3)))
                    .unwrap();
                socket
                    .set_write_timeout(Some(std::time::Duration::from_secs(3)))
                    .unwrap();
                let connection = rustls::ServerConnection::new(config.clone()).unwrap();
                let mut stream = rustls::StreamOwned::new(connection, socket);
                let mut request = Vec::new();
                let mut buf = [0; 1024];
                while !request.windows(4).any(|part| part == b"\r\n\r\n") {
                    let n = stream.read(&mut buf).unwrap();
                    if n == 0 {
                        break;
                    }
                    request.extend_from_slice(&buf[..n]);
                }
                let line = String::from_utf8(request)
                    .unwrap()
                    .lines()
                    .next()
                    .unwrap_or("")
                    .to_owned();
                let selected = match line.as_str() {
                    "GET /singleplayer/bundles HTTP/1.1" => Some(body),
                    "GET /launcher/v2/ping HTTP/1.1" => Some(r#"{"Response":"Pong!"}"#),
                    "GET /launcher/v2/mods HTTP/1.1" => {
                        Some(r#"{"Response":{"bundle-probe":{"ModGuid":"BundleProbe"}}}"#)
                    }
                    _ => None,
                };
                recorded.lock().unwrap().push(line);
                let (status, body) =
                    selected.map_or((500, "unexpected API/control call"), |body| (200, body));
                write!(stream, "HTTP/1.1 {status} Result\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
                stream.flush().unwrap();
            }
        });
        Self {
            port,
            calls,
            done,
            join: Some(join),
        }
    }
}
impl Drop for ManifestServer {
    fn drop(&mut self) {
        self.done.store(true, Ordering::SeqCst);
        self.join.take().unwrap().join().unwrap();
    }
}

impl Fixture {
    fn run_prepare(
        &self,
        server: &Server,
        config: Option<&Path>,
        env_config: Option<&Path>,
    ) -> std::process::Output {
        self.run_prepare_with_mode(server, config, env_config, false)
    }

    fn run_prepare_with_mode(
        &self,
        server: &Server,
        config: Option<&Path>,
        env_config: Option<&Path>,
        full: bool,
    ) -> std::process::Output {
        self.prepare_command(server, config, env_config, full)
            .output()
            .unwrap()
    }

    fn prepare_command(
        &self,
        server: &Server,
        config: Option<&Path>,
        env_config: Option<&Path>,
        full: bool,
    ) -> std::process::Command {
        let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_quma"));
        // Child-only isolation: inherited endpoint/config overrides must not escape
        // the fixture or interfere with the precedence witness.
        for (key, _) in std::env::vars_os() {
            if key.to_string_lossy().starts_with("QUMA_") {
                cmd.env_remove(key);
            }
        }
        for key in [
            "HTTP_PROXY",
            "HTTPS_PROXY",
            "ALL_PROXY",
            "http_proxy",
            "https_proxy",
            "all_proxy",
        ] {
            cmd.env_remove(key);
        }
        cmd.env("NO_PROXY", "127.0.0.1,localhost")
            .env("no_proxy", "127.0.0.1,localhost")
            .env("DOCKER_HOST", format!("unix://{}", server.socket.display()))
            .current_dir(&self.dirs.root)
            .arg("--quma-dir")
            .arg(&self.dirs.root);
        if let Some(config) = config {
            cmd.arg("--config").arg(config);
        }
        if let Some(config) = env_config {
            cmd.env("QUMA_CONFIG", config);
        }
        cmd.args(["headless", "prepare", "1", "--check"]);
        if full {
            cmd.arg("--full");
        }
        cmd
    }

    fn assert_prepare_read_only(
        &self,
        server: &Server,
        manifest: &ManifestServer,
        before: &BTreeMap<std::path::PathBuf, Vec<u8>>,
        output: &std::process::Output,
    ) {
        assert!(
            output.status.success(),
            "stdout: {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let _: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(before, &snapshot(&self.dirs.root));
        let calls = manifest.calls.lock().unwrap();
        assert!(
            !calls.is_empty(),
            "selected manifest endpoint was not observed"
        );
        let full = calls
            .iter()
            .any(|call| call == "GET /launcher/v2/mods HTTP/1.1");
        if full {
            assert_eq!(
                *calls,
                [
                    "GET /launcher/v2/mods HTTP/1.1",
                    "GET /singleplayer/bundles HTTP/1.1",
                    "GET /singleplayer/bundles HTTP/1.1",
                    "GET /launcher/v2/mods HTTP/1.1"
                ]
            );
        } else {
            assert!(calls
                .iter()
                .all(|call| call == "GET /singleplayer/bundles HTTP/1.1"));
        }
        let calls = server.calls.lock().unwrap();
        assert_eq!(calls.len(), if full { 5 } else { 3 });
        assert!(calls.iter().all(|call| call.starts_with("GET ")
            && (call.contains("/containers/fika-headless-1/json")
                || (full && call.contains("/containers/selected-spt/json")))));
        assert!(!String::from_utf8_lossy(&output.stdout).contains("must-not-print"));
        assert!(!String::from_utf8_lossy(&output.stderr).contains("must-not-print"));
        assert!(!self.dirs.root.join("headless-policy").exists());
    }
}

#[test]
fn b1_check_no_effects_missing_managed_evidence() {
    let f = Fixture::new();
    let manifest = ManifestServer::new();
    std::fs::write(
        f.dirs.config_path(),
        format!(
            "server_host = '127.0.0.1'\nserver_port = {}\n",
            manifest.port
        ),
    )
    .unwrap();
    let server = Server::new(200, f.inspect());
    let before = snapshot(&f.dirs.root);
    let output = f.run_prepare_with_mode(&server, None, None, true);
    assert_eq!(snapshot(&f.dirs.root), before);
    assert!(server
        .calls
        .lock()
        .unwrap()
        .iter()
        .all(|call| call.starts_with("GET ")));
    assert!(
        !output.status.success(),
        "full diagnostic accepted an HTTP endpoint without managed boot evidence"
    );
}

fn b1_review_schema_fixture(version: i32) -> Fixture {
    let f = Fixture::new();
    std::fs::write(
        f.dirs.config_path(),
        "server_host = '127.0.0.1'\nserver_port = 1\n[headless]\nimmutable_generations = true\n",
    )
    .unwrap();
    if version == 25 {
        for suffix in ["", "-wal", "-shm", "-journal"] {
            let mut path = f.dirs.db_path().into_os_string();
            path.push(suffix);
            let path = std::path::PathBuf::from(path);
            if path.exists() {
                std::fs::remove_file(path).unwrap();
            }
        }
        let conn = rusqlite::Connection::open(f.dirs.db_path()).unwrap();
        conn.pragma_update(None, "journal_mode", "DELETE").unwrap();
        conn.pragma_update(None, "user_version", version).unwrap();
    } else {
        let db = Database::open(&f.dirs.db_path()).unwrap();
        db.conn()
            .pragma_update(None, "journal_mode", "DELETE")
            .unwrap();
        db.conn()
            .pragma_update(None, "user_version", version)
            .unwrap();
    }
    f
}

fn b1_review_schema_prepare_command(f: &Fixture, check: bool) -> std::process::Command {
    let runtime_dir = f.dirs.root.join("private-runtime");
    std::fs::create_dir_all(&runtime_dir).unwrap();
    let socket = f.dirs.root.join("unreachable-docker.sock");
    let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_quma"));
    command
        .env_remove("QUMA_DIR")
        .env_remove("QUMA_SPT_DIR")
        .env("DOCKER_HOST", format!("unix://{}", socket.display()))
        .env("XDG_RUNTIME_DIR", runtime_dir)
        .args([
            "--quma-dir",
            f.dirs.root.to_str().unwrap(),
            "headless",
            "prepare",
            "1",
        ]);
    if check {
        command.arg("--check");
    }
    command
}

fn b1_review_schema_assert_pre_026_unchanged(
    f: &Fixture,
    before: &BTreeMap<std::path::PathBuf, Vec<u8>>,
) {
    assert_eq!(
        snapshot(&f.dirs.root),
        *before,
        "B1 action changed fixture state"
    );
    let conn = rusqlite::Connection::open(f.dirs.db_path()).unwrap();
    let version: i32 = conn
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .unwrap();
    assert_eq!(version, 25);
    let journal_mode: String = conn
        .pragma_query_value(None, "journal_mode", |row| row.get(0))
        .unwrap();
    assert_eq!(journal_mode.to_ascii_lowercase(), "delete");
    let publication_tables: i64 = conn
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = 'headless_publication'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(publication_tables, 0, "B1 action ran migration 026");
}

#[test]
fn b1_review_schema_025_b1_prepare_check_reports_upgrade_before_engine() {
    let f = b1_review_schema_fixture(25);
    let mut command = b1_review_schema_prepare_command(&f, true);
    let before = snapshot(&f.dirs.root);
    let output = command.output().unwrap();

    assert!(!output.status.success());
    let diagnostics = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        diagnostics.contains("requires database migration 026"),
        "expected pre-026 diagnostic, got: {diagnostics}"
    );
    b1_review_schema_assert_pre_026_unchanged(&f, &before);
}

#[test]
fn b1_review_schema_025_b1_prepare_mutation_refuses_before_engine() {
    let f = b1_review_schema_fixture(25);
    let mut command = b1_review_schema_prepare_command(&f, false);
    let before = snapshot(&f.dirs.root);
    let output = command.output().unwrap();

    assert!(!output.status.success());
    let diagnostics = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        diagnostics.contains("requires database migration 026"),
        "expected pre-026 refusal before engine work, got: {diagnostics}"
    );
    b1_review_schema_assert_pre_026_unchanged(&f, &before);
}

#[test]
fn b1_review_schema_027_selects_generation_backend_without_pre_026_refusal() {
    let f = b1_review_schema_fixture(27);
    let mut command = b1_review_schema_prepare_command(&f, true);
    let before = snapshot(&f.dirs.root);
    let output = command.output().unwrap();

    assert!(!output.status.success());
    let diagnostics = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        !diagnostics.contains("requires database migration 026"),
        "schema 027 was classified as pre-026: {diagnostics}"
    );
    assert!(
        diagnostics.contains("No container runtime found"),
        "schema 027 did not proceed through B1 generation dispatch: {diagnostics}"
    );
    assert_eq!(
        snapshot(&f.dirs.root),
        before,
        "check changed fixture state"
    );
    let conn = rusqlite::Connection::open(f.dirs.db_path()).unwrap();
    let version: i32 = conn
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .unwrap();
    assert_eq!(version, 27);
}

#[test]
fn b1_check_no_effects_pre_026_reports_upgrade_without_migration() {
    let f = Fixture::new();
    std::fs::write(
        f.dirs.config_path(),
        "server_host = '127.0.0.1'\nserver_port = 1\n",
    )
    .unwrap();
    let conn = rusqlite::Connection::open(f.dirs.db_path()).unwrap();
    conn.pragma_update(None, "journal_mode", "DELETE").unwrap();
    conn.pragma_update(None, "user_version", 25).unwrap();
    drop(conn);
    let server = Server::new(200, serde_json::json!({"client":f.inspect()}));
    let before = snapshot(&f.dirs.root);
    let output = f.run_prepare_with_mode(&server, None, None, true);
    assert!(!output.status.success());
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(report["publication"]["unavailable"][0]
        .as_str()
        .unwrap()
        .contains("requires database migration 026"));
    assert_eq!(snapshot(&f.dirs.root), before);
    assert!(
        server.calls.lock().unwrap().is_empty(),
        "pre-026 diagnostic inspected host containers"
    );
    let conn = rusqlite::Connection::open(f.dirs.db_path()).unwrap();
    let version: i32 = conn
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .unwrap();
    assert_eq!(version, 25);
}

#[test]
fn b1_check_no_effects_missing_declaration() {
    let f = Fixture::new();
    let manifest = ManifestServer::with_body(include_str!(
        "fixtures/spt/bundle-manifest-real-contract.json"
    ));
    std::fs::write(
        f.dirs.config_path(),
        format!(
            "server_host = '127.0.0.1'\nserver_port = {}\nserver_container = 'selected-spt'\n",
            manifest.port
        ),
    )
    .unwrap();
    for key in [
        "leaf.bundle",
        "assets/example.bundle",
        "other/example.bundle",
    ] {
        let file = f
            .dirs
            .mod_overlay()
            .join("SPT_Runtime/user/mods/BundleProbe/bundles")
            .join(key);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, b"abc").unwrap();
    }
    let server = Server::new(
        200,
        serde_json::json!({"client":f.inspect(), "server":managed_boot(&f.dirs)}),
    );
    let before = snapshot(&f.dirs.root);
    let output = f.run_prepare_with_mode(&server, None, None, true);
    assert!(!output.status.success());
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["publication"]["complete"], false);
    assert!(report["publication"]["unavailable"]
        .as_array()
        .unwrap()
        .iter()
        .any(|value| value.as_str().unwrap().contains("undeclared")));
    assert_eq!(snapshot(&f.dirs.root), before);
    assert!(server
        .calls
        .lock()
        .unwrap()
        .iter()
        .all(|call| call.starts_with("GET ")));
}

#[test]
fn b1_check_no_effects_dirty_source_is_reported_by_full_verdict() {
    let f = Fixture::new();
    let manifest = ManifestServer::with_body(include_str!(
        "fixtures/spt/bundle-manifest-real-contract.json"
    ));
    std::fs::write(
        f.dirs.config_path(),
        format!(
            "server_host = '127.0.0.1'\nserver_port = {}\nserver_container = 'selected-spt'\n",
            manifest.port
        ),
    )
    .unwrap();
    let declaration = f
        .dirs
        .mod_overlay()
        .join("SPT_Runtime/user/mods/BundleProbe/bundles.json");
    std::fs::create_dir_all(declaration.parent().unwrap()).unwrap();
    std::fs::write(declaration, r#"{"manifest":[{"key":"leaf.bundle"},{"key":"assets/example.bundle"},{"key":"other/example.bundle"}]}"#).unwrap();
    for root in [f.dirs.mod_overlay(), f.dirs.headless_upper(1)] {
        let plugins = root.join("BepInEx/plugins/Fika");
        std::fs::create_dir_all(&plugins).unwrap();
        std::fs::write(plugins.join("Fika.Core.dll"), b"core fixture").unwrap();
        std::fs::write(plugins.join("Fika.Headless.dll"), b"headless fixture").unwrap();
    }
    for name in [
        "leaf.bundle",
        "assets/example.bundle",
        "other/example.bundle",
    ] {
        let source = f
            .dirs
            .mod_overlay()
            .join("SPT_Runtime/user/mods/BundleProbe/bundles")
            .join(name);
        let destination = f
            .dirs
            .headless_upper(1)
            .join("SPT_Runtime/user/cache/bundles/352441C2")
            .join(name);
        for path in [source, destination] {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, b"abc").unwrap();
        }
    }
    let server = Server::new(
        200,
        serde_json::json!({"client":f.inspect(), "server":managed_boot(&f.dirs)}),
    );
    let conn = rusqlite::Connection::open(f.dirs.db_path()).unwrap();
    conn.pragma_update(None, "journal_mode", "DELETE").unwrap();
    conn.execute(
        "UPDATE headless_publication SET active_id = 'dirty-test', active_kind = 'source' WHERE id = 1",
        [],
    )
    .unwrap();
    drop(conn);
    let before = snapshot(&f.dirs.root);
    let output = f.run_prepare_with_mode(&server, None, None, true);
    assert!(
        !output.status.success(),
        "full check accepted a dirty source"
    );
    let report: serde_json::Value =
        serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
            panic!(
                "invalid diagnostic JSON ({error}); stdout={:?}; stderr={}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            )
        });
    assert_eq!(report["publication"]["complete"], false);
    assert!(report["publication"]["unavailable"]
        .as_array()
        .unwrap()
        .iter()
        .any(|value| value.as_str().unwrap().contains("active")));
    assert_eq!(
        snapshot(&f.dirs.root),
        before,
        "diagnostic changed source state"
    );
    assert!(server
        .calls
        .lock()
        .unwrap()
        .iter()
        .all(|call| call.starts_with("GET ")));
    assert!(
        manifest.calls.lock().unwrap().is_empty(),
        "dirty full-check contacted SPT"
    );
}

#[test]
fn prepare_full_check_accepts_nonempty_real_contract_without_mutation() {
    let f = Fixture::new();
    let runtime = f.dirs.spt_server.join("SPT_Runtime");
    let core = runtime.join("SPT_Data/configs/core.json");
    std::fs::create_dir_all(core.parent().unwrap()).unwrap();
    std::fs::write(&core, r#"{"compatibleTarkovVersion":"0.16.9-40743"}"#).unwrap();
    std::fs::write(
        runtime.join("SPT.Server.deps.json"),
        r#"{"libraries":{"SPT.Server/4.1.6-RELEASE":{}}}"#,
    )
    .unwrap();
    let manifest = ManifestServer::with_body(include_str!(
        "fixtures/spt/bundle-manifest-real-contract.json"
    ));
    std::fs::write(
        f.dirs.config_path(),
        format!(
            "server_host = '127.0.0.1'\nserver_port = {}\nserver_container = 'selected-spt'\n",
            manifest.port
        ),
    )
    .unwrap();
    let declaration = f
        .dirs
        .mod_overlay()
        .join("SPT_Runtime/user/mods/BundleProbe/bundles.json");
    std::fs::create_dir_all(declaration.parent().unwrap()).unwrap();
    std::fs::write(declaration, r#"{"manifest":[{"key":"leaf.bundle"},{"key":"assets/example.bundle"},{"key":"other/example.bundle"}]}"#).unwrap();
    for root in [f.dirs.mod_overlay(), f.dirs.headless_upper(1)] {
        let plugins = root.join("BepInEx/plugins/Fika");
        std::fs::create_dir_all(&plugins).unwrap();
        std::fs::write(plugins.join("Fika.Core.dll"), b"core fixture").unwrap();
        std::fs::write(plugins.join("Fika.Headless.dll"), b"headless fixture").unwrap();
    }
    for name in [
        "leaf.bundle",
        "assets/example.bundle",
        "other/example.bundle",
    ] {
        let source = f
            .dirs
            .mod_overlay()
            .join("SPT_Runtime/user/mods/BundleProbe/bundles")
            .join(name);
        let destination = f
            .dirs
            .headless_upper(1)
            .join("SPT_Runtime/user/cache/bundles/352441C2")
            .join(name);
        for path in [source, destination] {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, b"abc").unwrap();
        }
    }
    let server = Server::new(
        200,
        serde_json::json!({"client":f.inspect(), "server":managed_boot(&f.dirs)}),
    );
    let before = snapshot(&f.dirs.root);
    let output = f.run_prepare_with_mode(&server, None, None, true);
    f.assert_prepare_read_only(&server, &manifest, &before, &output);
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["pending"], 0);
    assert_eq!(report["conflicting"], serde_json::json!([]));
    assert!(report["completed"].as_u64().unwrap() >= 3);
    assert_eq!(report["publication"]["complete"], true);
    assert_eq!(report["publication"]["launch_eligible"], true);
    assert_eq!(report["publication"]["live_reads"], 2);

    let conn = rusqlite::Connection::open(f.dirs.db_path()).unwrap();
    conn.pragma_update(None, "journal_mode", "DELETE").unwrap();
    let same_boot = serde_json::json!({"Previous": {
        "id": "a".repeat(64),
        "started_at": "2026-12-13T10:00:00Z"
    }})
    .to_string();
    conn.execute(
        "UPDATE headless_publication SET boot_fence = ?1 WHERE id = 1",
        [same_boot],
    )
    .unwrap();
    drop(conn);
    let before_stale_check = snapshot(&f.dirs.root);
    let stale = f.run_prepare_with_mode(&server, None, None, true);
    assert!(
        !stale.status.success(),
        "full check accepted the fenced server boot"
    );
    let stale_report: serde_json::Value = serde_json::from_slice(&stale.stdout).unwrap();
    assert!(stale_report["publication"]["unavailable"]
        .as_array()
        .unwrap()
        .iter()
        .any(|item| item.as_str().unwrap().contains("boot fence")));
    assert_eq!(snapshot(&f.dirs.root), before_stale_check);
}

#[test]
fn b1_fix_server_role_and_installation() {
    for layout in ["SPT", "SPT_Runtime"] {
        for case in [
            "valid",
            "headless",
            "unrelated",
            "contradictory-state",
            "read-only",
            "conflicting-mount",
        ] {
            let f = Fixture::new();
            std::fs::create_dir_all(f.dirs.spt_server.join(layout)).unwrap();
            let manifest = ManifestServer::new();
            std::fs::write(f.dirs.config_path(), format!("server_host = '127.0.0.1'\nserver_port = {}\nserver_container = 'selected-spt'\n", manifest.port)).unwrap();
            let mut evidence = managed_boot(&f.dirs);
            evidence["State"]["Status"] = "running".into();
            evidence["HostConfig"] = serde_json::json!({"Binds":[format!("{}:/opt/server:rw,Z",f.dirs.spt_runtime().display())]});
            match case {
                "headless" => {
                    evidence["Config"]["Labels"]["quma.managed-by"] =
                        "quartermaster-clients".into();
                    evidence["Config"]["Labels"]["quma.client.index"] = "1".into();
                    evidence["HostConfig"]["Binds"]
                        .as_array_mut()
                        .unwrap()
                        .push(format!("{}:/opt/tarkov:O", f.dirs.headless_base.display()).into());
                }
                "unrelated" => {
                    evidence["HostConfig"]["Binds"][0] = format!(
                        "{}:/opt/server:rw,Z",
                        f.dirs.root.join("unrelated-installation").display()
                    )
                    .into()
                }
                "contradictory-state" => evidence["State"]["Status"] = "exited".into(),
                "read-only" => {
                    evidence["HostConfig"]["Binds"][0] =
                        format!("{}:/opt/server:ro,Z", f.dirs.spt_runtime().display()).into()
                }
                "conflicting-mount" => {
                    evidence["Mounts"] = serde_json::json!([{"Type":"bind","Source":f.dirs.root.join("foreign"),"Destination":"/opt/server","RW":true}])
                }
                _ => (),
            }
            let server = Server::new(
                200,
                serde_json::json!({"client":f.inspect(),"server":evidence}),
            );
            let rt = tokio::runtime::Runtime::new().unwrap();
            let spt =
                spt_quartermaster::spt::server::SptClient::new("127.0.0.1", manifest.port).unwrap();
            assert!(rt.block_on(spt.ping()).unwrap().ok);
            drop(rt);
            let before = snapshot(&f.dirs.root);
            let output = f.run_prepare_with_mode(&server, None, None, true);
            let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(
                output.status.success(),
                case == "valid",
                "{layout} {case}: unrelated/client evidence certified an SPT server"
            );
            assert_eq!(
                report["publication"]["boot_verified"],
                case == "valid",
                "{layout} {case}"
            );
            assert_eq!(snapshot(&f.dirs.root), before);
            assert!(server
                .calls
                .lock()
                .unwrap()
                .iter()
                .all(|line| line.starts_with("GET ")));
        }
    }
}

fn managed_boot(dirs: &QumaDirs) -> serde_json::Value {
    serde_json::json!({"Id":"a".repeat(64),"Config":{"Labels":{"managed-by":"quma"}},"State":{"Status":"running","Running":true,"Paused":false,"Restarting":false,"StartedAt":"2026-12-13T10:00:00Z"},"HostConfig":{"Binds":[format!("{}:/opt/server:rw,Z", dirs.spt_runtime().display())]},"Mounts":[]})
}

#[test]
fn b1_check_no_effects_configured_boot() {
    for case in [
        "valid",
        "missing",
        "identity",
        "boot",
        "unmanaged",
        "no-id",
        "no-start",
    ] {
        let f = Fixture::new();
        let manifest = ManifestServer::new();
        std::fs::write(
            f.dirs.config_path(),
            "server_container = 'default-must-not-be-inspected'\n",
        )
        .unwrap();
        let config = f.dirs.root.join("selected.toml");
        std::fs::write(
            &config,
            format!(
                "server_host = '127.0.0.1'\nserver_port = {}\nserver_container = 'selected-spt'\n",
                manifest.port
            ),
        )
        .unwrap();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let spt =
            spt_quartermaster::spt::server::SptClient::new("127.0.0.1", manifest.port).unwrap();
        assert!(
            runtime.block_on(spt.ping()).unwrap().ok,
            "fixture must have a successful ping independent of boot evidence"
        );
        drop(runtime);
        let mut changed = managed_boot(&f.dirs);
        match case {
            "identity" => changed["Id"] = "b".repeat(64).into(),
            "boot" => changed["State"]["StartedAt"] = "2026-12-13T11:00:00Z".into(),
            "unmanaged" => changed["Config"]["Labels"]["managed-by"] = "foreign".into(),
            "no-id" => changed["Id"] = serde_json::Value::Null,
            "no-start" => changed["State"]["StartedAt"] = serde_json::Value::Null,
            _ => (),
        }
        let evidence = if case == "missing" {
            serde_json::Value::Null
        } else if case == "identity" || case == "boot" {
            serde_json::json!([managed_boot(&f.dirs), changed])
        } else {
            changed
        };
        let server = Server::new(
            200,
            serde_json::json!({"client":f.inspect(),"server":evidence}),
        );
        let before = snapshot(&f.dirs.root);
        let output = f.run_prepare_with_mode(&server, Some(&config), None, true);
        assert_eq!(snapshot(&f.dirs.root), before, "{case}");
        assert_eq!(
            output.status.success(),
            case == "valid",
            "{case}: {} {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(report["publication"]["complete"], case == "valid", "{case}");
        assert_eq!(
            report["publication"]["launch_eligible"], false,
            "empty is not launch eligible"
        );
        let calls = server.calls.lock().unwrap();
        assert!(
            calls
                .iter()
                .any(|s| s.contains("/containers/selected-spt/json")),
            "{case}"
        );
        assert!(
            calls
                .iter()
                .all(|s| s.starts_with("GET ") && !s.contains("default-must-not-be-inspected")),
            "{case}: {calls:?}"
        );
        assert!(!f.dirs.root.join("headless-policy").exists());
    }
}

#[test]
fn b1_check_no_effects_effective_environment_source() {
    let f = Fixture::new();
    let manifest = ManifestServer::new();
    std::fs::write(f.dirs.config_path(), "server_host = 'unselected.invalid'\nserver_port = 1\nserver_container = 'default-must-not-be-inspected'\n").unwrap();
    let server = Server::new(
        200,
        serde_json::json!({"client":f.inspect(), "server":managed_boot(&f.dirs)}),
    );
    let before = snapshot(&f.dirs.root);
    let output = f
        .prepare_command(&server, None, None, true)
        .env("QUMA_SERVER_CONTAINER", "selected-spt")
        .env("QUMA_SERVER_HOST", "127.0.0.1")
        .env("QUMA_SERVER_PORT", manifest.port.to_string())
        .output()
        .unwrap();
    f.assert_prepare_read_only(&server, &manifest, &before, &output);
    assert!(server
        .calls
        .lock()
        .unwrap()
        .iter()
        .any(|s| s.contains("/containers/selected-spt/json")));
}

#[test]
fn b1_check_wal_fixture_child() {
    if let Some(path) = std::env::var_os("QUMA_B1_WAL_PRIME") {
        let reader = Database::open_read_only(Path::new(&path)).unwrap();
        spt_quartermaster::headless::exclusions::PolicySnapshot::load(&reader).unwrap();
        return;
    }
    if let Some(path) = std::env::var_os("QUMA_B1_WAL_FIXTURE") {
        let path = Path::new(&path);
        let writer = Database::open(path).unwrap();
        writer
            .conn()
            .execute("CREATE TABLE b1_wal_probe(value INTEGER)", [])
            .unwrap();
        writer
            .conn()
            .execute("INSERT INTO b1_wal_probe VALUES (19)", [])
            .unwrap();
        let reader = Database::open_read_only(path).unwrap();
        spt_quartermaster::headless::exclusions::PolicySnapshot::load(&reader).unwrap();
        std::process::exit(0); // Retain authentic committed WAL/SHM, with no live parent connection.
    }
}

#[test]
fn b1_check_no_effects_existing_wal_sidecars() {
    let f = Fixture::new();
    let child = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "b1_check_wal_fixture_child"])
        .env("QUMA_B1_WAL_FIXTURE", f.dirs.db_path())
        .output()
        .unwrap();
    assert!(
        child.status.success(),
        "{}",
        String::from_utf8_lossy(&child.stderr)
    );
    // A crashed writer's first read may rebuild native SHM bookkeeping (the
    // read-only Database contract permits that). Establish a stable reader index
    // before taking the complete, byte-exact diagnostic baseline.
    let main_before = std::fs::read(f.dirs.db_path()).unwrap();
    let wal_path = f.dirs.root.join("quartermaster.db-wal");
    let wal_before = std::fs::read(&wal_path).unwrap();
    let prime = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "b1_check_wal_fixture_child"])
        .env("QUMA_B1_WAL_PRIME", f.dirs.db_path())
        .output()
        .unwrap();
    assert!(
        prime.status.success(),
        "{}",
        String::from_utf8_lossy(&prime.stderr)
    );
    assert_eq!(std::fs::read(f.dirs.db_path()).unwrap(), main_before);
    assert_eq!(std::fs::read(wal_path).unwrap(), wal_before);
    let manifest = ManifestServer::new();
    std::fs::write(
        f.dirs.config_path(),
        format!(
            "server_host = '127.0.0.1'\nserver_port = {}\nserver_container = 'selected-spt'\n",
            manifest.port
        ),
    )
    .unwrap();
    let server = Server::new(
        200,
        serde_json::json!({"client":f.inspect(), "server":managed_boot(&f.dirs)}),
    );
    let before = snapshot(&f.dirs.root);
    assert!(before.contains_key(Path::new("quartermaster.db-wal")));
    assert!(before.contains_key(Path::new("quartermaster.db-shm")));
    let output = f.run_prepare_with_mode(&server, None, None, true);
    assert!(
        output.status.success(),
        "{} {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(snapshot(&f.dirs.root), before);
    let unavailable = Server::new(
        200,
        serde_json::json!({"client":f.inspect(), "server":null}),
    );
    let output = f.run_prepare_with_mode(&unavailable, None, None, true);
    assert!(!output.status.success());
    assert_eq!(snapshot(&f.dirs.root), before);
    for server in [&server, &unavailable] {
        assert!(server
            .calls
            .lock()
            .unwrap()
            .iter()
            .all(|call| call.starts_with("GET ")));
    }
}

#[test]
fn prepare_check_respects_explicit_config() {
    let f = Fixture::new();
    let selected = ManifestServer::new();
    let unselected = ManifestServer::new();
    std::fs::write(
        f.dirs.config_path(),
        format!(
            "server_host = '127.0.0.1'\nserver_port = {}\n",
            unselected.port
        ),
    )
    .unwrap();
    let config = f.dirs.root.join("selected.toml");
    std::fs::write(
        &config,
        format!(
            "server_host = '127.0.0.1'\nserver_port = {}\n",
            selected.port
        ),
    )
    .unwrap();
    let server = Server::new(200, f.inspect());
    let before = snapshot(&f.dirs.root);
    // CLI --config must beat both QUMA_CONFIG and the root default.
    let output = f.run_prepare(&server, Some(&config), Some(&f.dirs.config_path()));
    f.assert_prepare_read_only(&server, &selected, &before, &output);
    assert!(unselected.calls.lock().unwrap().is_empty());
}

#[test]
fn prepare_check_respects_quma_config() {
    let f = Fixture::new();
    let selected = ManifestServer::new();
    let unselected = ManifestServer::new();
    std::fs::write(
        f.dirs.config_path(),
        format!(
            "server_host = '127.0.0.1'\nserver_port = {}\n",
            unselected.port
        ),
    )
    .unwrap();
    let config = f.dirs.root.join("selected.toml");
    std::fs::write(
        &config,
        format!(
            "server_host = '127.0.0.1'\nserver_port = {}\n",
            selected.port
        ),
    )
    .unwrap();
    let server = Server::new(200, f.inspect());
    let before = snapshot(&f.dirs.root);
    let output = f.run_prepare(&server, None, Some(&config));
    f.assert_prepare_read_only(&server, &selected, &before, &output);
    assert!(unselected.calls.lock().unwrap().is_empty());
}

#[test]
fn prepare_check_does_not_migrate_legacy_config() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let f = Fixture::new();
    let manifest = ManifestServer::new();
    let path = f.dirs.config_path();
    std::fs::write(
        &path,
        format!("server_host = '127.0.0.1'\nserver_port = {}\n\n[modsync]\nextra_sync_paths = ['BepInEx/config']\n", manifest.port),
    )
    .unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
    let metadata = std::fs::metadata(&path).unwrap();
    let before = snapshot(&f.dirs.root);
    let server = Server::new(200, f.inspect());
    let output = f.run_prepare(&server, None, None);
    f.assert_prepare_read_only(&server, &manifest, &before, &output);
    let after = std::fs::metadata(&path).unwrap();
    assert_eq!(metadata.mode(), after.mode());
    assert_eq!((metadata.dev(), metadata.ino()), (after.dev(), after.ino()));
    assert_eq!(metadata.modified().unwrap(), after.modified().unwrap());
}

// GREEN-only: never execute on the old loader, which ignores http.json and
// could contact an unrelated localhost default service instead of this fixture.
#[test]
fn prepare_check_resolves_http_json_endpoint() {
    let f = Fixture::new();
    let manifest = ManifestServer::new();
    std::fs::write(f.dirs.config_path(), "").unwrap();
    let configs = f
        .dirs
        .server_runtime_dir()
        .expect("fixture runtime layout is unambiguous")
        .join("SPT_Data/configs");
    std::fs::create_dir_all(&configs).unwrap();
    std::fs::write(
        configs.join("http.json"),
        serde_json::json!({"ip":"0.0.0.0", "port":manifest.port}).to_string(),
    )
    .unwrap();
    assert_eq!(
        spt_quartermaster::server_detect::resolve_server_addr(
            &spt_quartermaster::config::Config::default(),
            &f.dirs,
        ),
        ("127.0.0.1".to_owned(), manifest.port),
        "fallback fixture must resolve only its owned endpoint",
    );
    let server = Server::new(200, f.inspect());
    let before = snapshot(&f.dirs.root);
    let output = f.run_prepare(&server, None, None);
    f.assert_prepare_read_only(&server, &manifest, &before, &output);
}

// GREEN-only for the same default-endpoint risk as the fallback test above.
#[test]
fn prepare_check_does_not_create_missing_config() {
    let f = Fixture::new();
    let manifest = ManifestServer::new();
    std::fs::remove_file(f.dirs.config_path()).unwrap();
    let configs = f
        .dirs
        .server_runtime_dir()
        .expect("fixture runtime layout is unambiguous")
        .join("SPT_Data/configs");
    std::fs::create_dir_all(&configs).unwrap();
    std::fs::write(
        configs.join("http.json"),
        serde_json::json!({"ip":"0.0.0.0", "port":manifest.port}).to_string(),
    )
    .unwrap();
    assert_eq!(
        spt_quartermaster::server_detect::resolve_server_addr(
            &spt_quartermaster::config::Config::default(),
            &f.dirs,
        ),
        ("127.0.0.1".to_owned(), manifest.port),
        "missing-config fixture must resolve only its owned endpoint",
    );
    let server = Server::new(200, f.inspect());
    let before = snapshot(&f.dirs.root);
    let output = f.run_prepare(&server, None, None);
    f.assert_prepare_read_only(&server, &manifest, &before, &output);
    assert!(!f.dirs.config_path().exists());
}

#[test]
fn offline_cli_check_is_read_only_and_bypasses_fika_and_tokens() {
    let f = Fixture::new();
    let server = Server::new(200, f.inspect());
    let before = snapshot(&f.dirs.root);
    let output = f.run(&server, true);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["check_only"], true);
    assert_eq!(report["changed"], 1);
    assert_eq!(before, snapshot(&f.dirs.root));
    assert!(!String::from_utf8_lossy(&output.stdout).contains("must-not-print"));
    assert_eq!(server.calls.lock().unwrap().len(), 2);
}

#[test]
fn offline_cli_requires_stop_and_inspection_errors_fail_without_writes() {
    for code in [200, 404, 500] {
        let f = Fixture::new();
        let mut info = f.inspect();
        info["State"]["Running"] = true.into();
        info["State"]["Status"] = "running".into();
        let server = Server::new(code, info);
        let before = snapshot(&f.dirs.root);
        let output = f.run(&server, true);
        assert!(!output.status.success());
        assert_eq!(before, snapshot(&f.dirs.root));
        assert_eq!(server.calls.lock().unwrap().len(), 1);
    }
}

#[test]
fn offline_cli_applies_real_upper_exclusion_without_any_control_calls() {
    let f = Fixture::new();
    let server = Server::new(200, f.inspect());
    let original_db = std::fs::read(f.dirs.db_path()).unwrap();
    let output = f.run(&server, false);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["check_only"], false);
    assert_eq!(report["changed"], 1);
    assert!(!f
        .dirs
        .headless_upper(1)
        .join("BepInEx/plugins/Excluded.dll")
        .exists());
    assert_eq!(
        std::fs::read(f.dirs.mod_overlay().join("BepInEx/plugins/Excluded.dll")).unwrap(),
        b"published"
    );
    assert_eq!(std::fs::read(f.dirs.db_path()).unwrap(), original_db);
    assert!(f
        .dirs
        .root
        .join("headless-policy/client-1/journal.json")
        .is_file());
    assert_eq!(server.calls.lock().unwrap().len(), 2);
}

#[test]
fn offline_cli_rechecks_original_container_identity() {
    let f = Fixture::new();
    let mut replacement = f.inspect();
    replacement["Id"] = "replacement-container".into();
    let server = Server::new(200, serde_json::json!([f.inspect(), replacement]));
    let before = snapshot(&f.dirs.root);
    let output = f.run(&server, true);
    assert!(!output.status.success());
    assert_eq!(before, snapshot(&f.dirs.root));
    assert_eq!(server.calls.lock().unwrap().len(), 2);
}

#[test]
fn offline_cli_mutation_rechecks_original_container_identity() {
    let f = Fixture::new();
    let mut replacement = f.inspect();
    replacement["Id"] = "replacement-container".into();
    let server = Server::new(200, serde_json::json!([f.inspect(), replacement]));
    let output = f.run(&server, false);
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("resolved merge descriptor does not belong to original container"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let calls = server.calls.lock().unwrap();
    assert_eq!(calls.len(), 2);
    assert!(calls.iter().all(|call| {
        call.starts_with("GET ") && call.contains("/containers/fika-headless-1/json")
    }));
}

#[test]
fn offline_cli_engine_error_returns_nonzero_without_start() {
    let f = Fixture::new();
    std::fs::write(
        f.dirs
            .headless_upper(1)
            .join("BepInEx/plugins/Excluded.dll"),
        b"custom operator data",
    )
    .unwrap();
    let server = Server::new(200, f.inspect());
    let output = f.run(&server, false);
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("modified/unverifiable upper"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        std::fs::read(
            f.dirs
                .headless_upper(1)
                .join("BepInEx/plugins/Excluded.dll")
        )
        .unwrap(),
        b"custom operator data"
    );
    assert_eq!(server.calls.lock().unwrap().len(), 1);
}

#[test]
fn offline_cli_rejects_zero_and_exposes_help() {
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_quma"))
        .args(["headless", "reconcile-exclusions", "0", "--check"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    let help = std::process::Command::new(env!("CARGO_BIN_EXE_quma"))
        .args(["headless", "reconcile-exclusions", "--help"])
        .output()
        .unwrap();
    assert!(help.status.success());
    assert!(String::from_utf8_lossy(&help.stdout).contains("--check"));
}
