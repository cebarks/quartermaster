use spt_quartermaster::{
    db::{
        queue_review::ReviewPolicy,
        users::{InsertPendingOp, QueueAction},
        Database,
    },
    dirs::QumaDirs,
};
use std::{
    io::Write,
    process::{Command, Stdio},
};

fn fixture() -> (tempfile::TempDir, QumaDirs, i64) {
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
    let db = Database::open(&dirs.db_path()).unwrap();
    let id = db
        .insert_pending_op(&InsertPendingOp {
            action: QueueAction::Install,
            forge_mod_id: Some(42),
            forge_version_id: Some(43),
            mod_name: "protected fixture",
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
    (root, dirs, id)
}

#[path = "common/queue_inspection.rs"]
mod queue_inspection;

#[test]
fn reviewed_queue_cli_confirmation_interactive() {
    queue_inspection::inspected("reviewed_queue_cli_confirmation_interactive", || {
        let (_root, dirs, id) = fixture();
        let archive = dirs.root.join("payload.zip");
        let mut zip = zip::ZipWriter::new(std::fs::File::create(&archive).unwrap());
        zip.start_file(
            "SPT/user/mods/fixture/payload",
            zip::write::SimpleFileOptions::default(),
        )
        .unwrap();
        zip.write_all(b"interactive payload").unwrap();
        zip.finish().unwrap();
        let db = Database::open(&dirs.db_path()).unwrap();
        db.delete_pending_op(id).unwrap();
        db.insert_pending_op(&InsertPendingOp {
            action: QueueAction::Install,
            forge_mod_id: Some(42),
            forge_version_id: Some(43),
            mod_name: "protected fixture",
            metadata: Some(r#"{"version":"2.0","dependencies":[]}"#),
            queued_by: None,
            item_type: "mod",
            forge_addon_id: None,
            archive_path: archive.to_str(),
            source: "forge",
            source_url: None,
            origin: "web",
            review_policy: ReviewPolicy::ReviewRequired,
        })
        .unwrap();
        let container =
            std::env::var("QUMA_OPERATOR_REAL_CONTAINER").unwrap_or_else(|_| "stopped".into());
        let config = spt_quartermaster::config::Config {
            server_container: Some(container),
            ..Default::default()
        };
        std::fs::write(
            dirs.root.join("quartermaster.toml"),
            toml::to_string(&config).unwrap(),
        )
        .unwrap();
        // A real PTY drives the actual binary; no test-only confirmation command.
        for answer in ["no", "", "EOF", "stale", "yes"] {
            let output = Command::new("python3").arg("-c").arg(r#"
import os, pty, select, subprocess, sys, time
master, slave = pty.openpty()
p = subprocess.Popen([sys.argv[1], '--quma-dir', sys.argv[2], 'apply'], stdin=slave, stdout=slave, stderr=slave)
os.close(slave)
text = b''; answered = False; deadline = time.monotonic() + 30
try:
    while time.monotonic() < deadline:
        if select.select([master], [], [], 0.1)[0]:
            try: part = os.read(master, 65536)
            except OSError: break
            if not part: break
            text += part
            if b'[y/N]' in text and not answered:
                # Input wait must not own the installation transition guard.
                import fcntl
                lock = os.open(os.path.join(sys.argv[2], '.quma-server-transition.lock'), os.O_RDWR | os.O_CREAT, 0o600)
                fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
                fcntl.flock(lock, fcntl.LOCK_UN); os.close(lock)
                answer = sys.argv[3]
                if answer == 'stale':
                    import sqlite3
                    db = sqlite3.connect(os.path.join(sys.argv[2], 'quartermaster.db'))
                    db.execute('UPDATE pending_operations SET metadata=? WHERE forge_mod_id=42', ('{"version":"3.0","dependencies":[]}',))
                    db.commit(); db.close(); answer = 'yes'
                os.write(master, b'\x04' if answer == 'EOF' else (answer+'\n').encode()); answered = True
        if p.poll() is not None: break
    # PTY EOF can precede process reaping; wait within the original deadline.
    try: p.wait(timeout=max(0, deadline - time.monotonic()))
    except subprocess.TimeoutExpired:
        p.kill(); p.wait(); raise RuntimeError('confirmation timed out: ' + text.decode(errors='replace'))
    assert answered, text.decode(errors='replace')
    print(text.decode(errors='replace'))
    sys.exit(p.wait())
finally:
    if p.poll() is None: p.kill(); p.wait()
    os.close(master)
"#).arg(env!("CARGO_BIN_EXE_quma")).arg(&dirs.root).arg(answer).output().unwrap();
            assert_eq!(
                output.status.success(),
                answer != "stale",
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            if answer == "stale" {
                assert!(String::from_utf8_lossy(&output.stdout).contains("fresh decision"));
                db.conn()
                    .execute(
                        "UPDATE pending_operations SET metadata=?1 WHERE forge_mod_id=42",
                        [r#"{"version":"2.0","dependencies":[]}"#],
                    )
                    .unwrap();
            }
            assert_eq!(
                db.get_mod_by_forge_id(42).unwrap().is_some(),
                answer == "yes"
            );
        }
        assert_eq!(
            std::fs::read(dirs.mod_overlay().join("SPT/user/mods/fixture/payload")).unwrap(),
            b"interactive payload"
        );
        let installed = db.get_mod_by_forge_id(42).unwrap().unwrap();
        assert_eq!(installed.forge_version_id, Some(43));
        assert_eq!(installed.version, "2.0");
        assert!(db.list_pending_ops().unwrap().is_empty());
    });
}

#[test]
fn reviewed_queue_cli_lifecycle_dispatch() {
    queue_inspection::inspected("reviewed_queue_cli_lifecycle_dispatch", || {
        actix_web::rt::System::new().block_on(async {
            let socket = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let port = socket.local_addr().unwrap().port();
            let cert = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
            let tls = rustls::ServerConfig::builder()
                .with_no_client_auth()
                .with_single_cert(
                    vec![cert.cert.der().clone()],
                    rustls::pki_types::PrivatePkcs8KeyDer::from(cert.signing_key.serialize_der())
                        .into(),
                )
                .unwrap();
            let server = actix_web::HttpServer::new(|| {
                actix_web::App::new().route(
                    "/launcher/v2/ping",
                    actix_web::web::get().to(|| async {
                        actix_web::web::Json(serde_json::json!({"Response":"Pong!"}))
                    }),
                )
            })
            .workers(1)
            .disable_signals()
            .listen_rustls_0_23(socket, tls)
            .unwrap()
            .run();
            let handle = server.handle();
            let task = actix_web::rt::spawn(server);
            for action in ["stop", "restart"] {
                for container in ["lifecycle-stopped", "lifecycle-failed"] {
                    let (_root, dirs, protected) = fixture();
                    let path = dirs.root.join("automatic.zip");
                    let mut zip = zip::ZipWriter::new(std::fs::File::create(&path).unwrap());
                    zip.start_file(
                        "SPT/user/mods/automatic/payload",
                        zip::write::SimpleFileOptions::default(),
                    )
                    .unwrap();
                    zip.write_all(b"automatic bytes").unwrap();
                    zip.finish().unwrap();
                    let db = Database::open(&dirs.db_path()).unwrap();
                    db.insert_pending_op(&InsertPendingOp {
                        action: QueueAction::Install,
                        forge_mod_id: Some(200),
                        forge_version_id: Some(201),
                        mod_name: "automatic",
                        metadata: Some(r#"{"version":"2"}"#),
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
                    let config = spt_quartermaster::config::Config {
                        server_container: Some(container.into()),
                        auto_drain_on_lifecycle: action == "stop",
                        server_host: Some("127.0.0.1".into()),
                        server_port: Some(port),
                        ..Default::default()
                    };
                    std::fs::write(
                        dirs.root.join("quartermaster.toml"),
                        toml::to_string(&config).unwrap(),
                    )
                    .unwrap();
                    let root = dirs.root.clone();
                    let result = tokio::task::spawn_blocking(move || {
                        let mut command = Command::new(env!("CARGO_BIN_EXE_quma"));
                        command
                            .arg("--quma-dir")
                            .arg(root)
                            .args(["server", action])
                            .stdin(Stdio::null());
                        if action == "restart" {
                            command.arg("--drain");
                        }
                        command.output().unwrap()
                    })
                    .await
                    .unwrap();
                    let success = container == "lifecycle-stopped";
                    assert_eq!(
                        result.status.success(),
                        success,
                        "{}",
                        String::from_utf8_lossy(&result.stderr)
                    );
                    assert!(db
                        .list_pending_ops()
                        .unwrap()
                        .iter()
                        .any(|op| op.id == protected));
                    assert!(db.get_mod_by_forge_id(42).unwrap().is_none());
                    assert_eq!(db.get_mod_by_forge_id(200).unwrap().is_some(), success);
                    if success {
                        assert_eq!(
                            std::fs::read(
                                dirs.mod_overlay().join("SPT/user/mods/automatic/payload")
                            )
                            .unwrap(),
                            b"automatic bytes"
                        );
                    }
                }
            }
            handle.stop(true).await;
            task.await.unwrap().unwrap();
        });
    });
}

#[test]
fn reviewed_queue_cli_update_uses_automatic_only() {
    queue_inspection::inspected("reviewed_queue_cli_update_uses_automatic_only", || {
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            use wiremock::{Mock, MockServer, ResponseTemplate, matchers::{method, path}};
            let forge = MockServer::start().await;
            Mock::given(method("GET")).and(path("/mods/updates")).respond_with(ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"data":{"spt_version":"3.10.0","updates":[],"blocked_updates":[],"up_to_date":[],"incompatible_with_spt":[]}})))
                .mount(&forge).await;
            for container in ["stopped", "failed"] {
                let (_root, dirs, protected) = fixture();
                let path = dirs.root.join("automatic.zip");
                let mut zip = zip::ZipWriter::new(std::fs::File::create(&path).unwrap());
                zip.start_file("SPT/user/mods/automatic/payload", zip::write::SimpleFileOptions::default()).unwrap();
                zip.write_all(b"update drain bytes").unwrap(); zip.finish().unwrap();
                let db = Database::open(&dirs.db_path()).unwrap();
                db.insert_pending_op(&InsertPendingOp {
                    action:QueueAction::Install, forge_mod_id:Some(200), forge_version_id:Some(201), mod_name:"automatic",
                    metadata:Some(r#"{"version":"2"}"#), queued_by:None, item_type:"mod", forge_addon_id:None,
                    archive_path:path.to_str(), source:"forge", source_url:None, origin:"cli", review_policy:ReviewPolicy::CliAutomatic,
                }).unwrap();
                let ctx = spt_quartermaster::cli::common::CliContext {
                    spt_info:spt_quartermaster::spt::detect::SptInfo { root:dirs.spt_server.clone(), spt_version:"3.10.0".into(), tarkov_version:"fixture".into() },
                    dirs, db, config:spt_quartermaster::config::Config { server_container:Some(container.into()), ..Default::default() },
                    forge:spt_quartermaster::forge::client::ForgeClient::with_base_url(forge.uri()).unwrap(),
                    container_mgr:Some(spt_quartermaster::container::ContainerManager::new(10).unwrap()),
                };
                let result = spt_quartermaster::cli::update::run(None, false, false, &ctx).await;
                assert_eq!(result.is_ok(), container=="stopped", "{result:?}");
                assert!(ctx.db.list_pending_ops().unwrap().iter().any(|op| op.id==protected));
                assert!(ctx.db.get_mod_by_forge_id(42).unwrap().is_none());
                assert_eq!(ctx.db.get_mod_by_forge_id(200).unwrap().is_some(), container=="stopped");
                if container=="stopped" { assert_eq!(std::fs::read(ctx.dirs.mod_overlay().join("SPT/user/mods/automatic/payload")).unwrap(), b"update drain bytes"); }
            }
        });
    });
}

#[test]
fn reviewed_queue_cli_confirmation_help() {
    let output = Command::new(env!("CARGO_BIN_EXE_quma"))
        .args(["apply", "--help"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let help = String::from_utf8(output.stdout).unwrap();
    assert!(help.contains("review"));
    for option in ["--yes", "--force"] {
        assert!(!Command::new(env!("CARGO_BIN_EXE_quma"))
            .args(["apply", option])
            .status()
            .unwrap()
            .success());
    }
}

#[test]
fn reviewed_queue_cli_confirmation_noninteractive_is_preview_only() {
    let (_root, dirs, id) = fixture();
    for input in ["", "yes\n"] {
        let mut child = Command::new(env!("CARGO_BIN_EXE_quma"))
            .arg("--quma-dir")
            .arg(&dirs.root)
            .arg("apply")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let text = String::from_utf8(output.stdout).unwrap();
        for expected in [
            "Protected review",
            "Automatic review",
            "protected fixture",
            "blocked",
            "preview only",
            "remain",
        ] {
            assert!(text.contains(expected), "missing {expected}: {text}");
        }
        let db = Database::open(&dirs.db_path()).unwrap();
        assert_eq!(db.list_pending_ops().unwrap()[0].id, id);
        assert!(db.list_mods().unwrap().is_empty());
        assert_eq!(
            db.conn()
                .query_row("SELECT count(*) FROM queue_attempts", [], |r| r
                    .get::<_, i64>(0))
                .unwrap(),
            0
        );
    }
}
