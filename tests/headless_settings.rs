mod common;

use actix_web::http::StatusCode;
use common::TestAppBuilder;
use spt_quartermaster::client::{ClientHealth, ClientState, ContainerStatus};
use spt_quartermaster::config::{Config, HeadlessClientDef, HeadlessConfig, RestartPolicy};
use spt_quartermaster::headless::service::LifecycleAction;
use std::io::{Read, Write};
use std::os::unix::net::UnixListener;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

const ROUTE: &str = "/quma/settings/headless";

fn form(csrf: &str, deprecated_path: Option<&str>) -> String {
    let mut body = format!(
        "csrf_token={}&restart_policy=manual&max_restart_attempts=9&restart_backoff_cap=42&server_ready_timeout=180&base_udp_port=25800&image=example.test%2Fheadless%3Av2&numa_policy=none&use_upnp=on",
        urlencoding::encode(csrf)
    );
    if let Some(path) = deprecated_path {
        body.push_str("&install_dir=");
        body.push_str(&urlencoding::encode(path));
    }
    body
}

#[allow(deprecated)]
fn configured_headless() -> HeadlessConfig {
    HeadlessConfig {
        install_dir: "/legacy/client-location".into(),
        force_ip: Some("192.0.2.42".into()),
        ntsync: false,
        esync: true,
        fsync: true,
        memory_restart_threshold: 17000,
        numa_pin_memory: true,
        clients: vec![
            HeadlessClientDef {
                image: Some("example.test/first:custom".into()),
                numa_node: Some(1),
                ..Default::default()
            },
            HeadlessClientDef {
                cpuset_cpus: Some("2-3".into()),
                cpuset_mems: Some("0".into()),
                ..Default::default()
            },
        ],
        ..HeadlessConfig::default()
    }
}

fn b1_configured_headless() -> HeadlessConfig {
    let mut headless = configured_headless();
    headless.immutable_generations = true;
    headless.clients[0].profile_id = Some("profile-alpha".into());
    headless.clients[1].profile_id = Some("profile-bravo".into());
    headless
}

fn expected_after_save(mut headless: HeadlessConfig) -> HeadlessConfig {
    headless.restart_policy = RestartPolicy::Manual;
    headless.max_restart_attempts = 9;
    headless.restart_backoff_cap = 42;
    headless.server_ready_timeout = 180;
    headless.base_udp_port = 25800;
    headless.image = "example.test/headless:v2".into();
    headless.numa_auto = false;
    headless.numa_node = None;
    headless.use_upnp = true;
    headless.physical_cores_only = false;
    headless
}

async fn seeded_app() -> common::TestApp {
    let app = TestAppBuilder::new()
        .with_nested_layout()
        .with_user("admin", "fixture-password", "admin")
        .with_user("player", "fixture-password", "player")
        .build()
        .await;
    let mut config = Config::load(&app.app_state.config_path).unwrap();
    config.headless = Some(configured_headless());
    std::fs::write(
        &app.app_state.config_path,
        toml::to_string(&config).unwrap(),
    )
    .unwrap();
    *app.app_state.config.write() = config;
    app
}

fn assert_saved(app: &common::TestApp, expected: &HeadlessConfig) {
    let disk = Config::load(&app.app_state.config_path).unwrap();
    assert_eq!(disk.headless.as_ref(), Some(expected));
    assert_eq!(
        app.app_state.config.read().headless.as_ref(),
        Some(expected)
    );
}

async fn seeded_b1_app() -> common::TestApp {
    let app = seeded_app().await;
    let mut config = Config::load(&app.app_state.config_path).unwrap();
    config.headless = Some(b1_configured_headless());
    std::fs::write(
        &app.app_state.config_path,
        toml::to_string(&config).unwrap(),
    )
    .unwrap();
    *app.app_state.config.write() = config;
    app
}

fn write_pending_b1_retirement(
    app: &common::TestApp,
    original: &HeadlessConfig,
) -> std::path::PathBuf {
    let mut updated = original.clone();
    updated.clients.truncate(1);
    let plan = serde_json::json!({
        "original": original,
        "updated": updated,
        "indices": [2],
        "survivors": [1],
        "views": [{
            "schema": 1,
            "index": 2,
            "instance": "0123456789abcdef0123456789abcdef",
            "selected": null,
            "pending": null,
            "start_id": null,
            "binding": {
                "id": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
            },
            "mount": null,
            "bootstrap": null,
            "baseline": {},
            "private": null,
            "roots": {"profile_id": "profile-bravo"}
        }]
    });
    let path = app
        .dirs()
        .root
        .join("headless-policy/retirement-operation.json");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, serde_json::to_vec_pretty(&plan).unwrap()).unwrap();
    path
}

#[actix_web::test]
async fn b1_review_settings_pending_retirement_blocks_save_without_mutation() {
    let mut app = seeded_b1_app().await;
    let original = b1_configured_headless();
    let plan_path = write_pending_b1_retirement(&app, &original);
    let config_before = std::fs::read(&app.app_state.config_path).unwrap();
    let plan_before = std::fs::read(&plan_path).unwrap();
    let handle_before = app.app_state.config.read().clone();

    app.login_as("admin", "fixture-password").await;
    let csrf = app.csrf_token_from("/quma/headless").await;
    let response = app.post_form(ROUTE, &form(&csrf, None)).await;

    assert_eq!(response.status(), StatusCode::CONFLICT);
    assert_eq!(
        std::fs::read(&app.app_state.config_path).unwrap(),
        config_before
    );
    assert_eq!(*app.app_state.config.read(), handle_before);
    assert_eq!(std::fs::read(&plan_path).unwrap(), plan_before);
    assert_saved(&app, &original);
}

#[actix_web::test]
async fn b1_review_settings_normal_save_preserves_mode_and_profile_pins() {
    let mut app = seeded_b1_app().await;
    app.login_as("admin", "fixture-password").await;
    let csrf = app.csrf_token_from("/quma/headless").await;
    let response = app.post_form(ROUTE, &form(&csrf, None)).await;

    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let expected = expected_after_save(b1_configured_headless());
    assert!(expected.immutable_generations);
    assert_eq!(
        expected.clients[0].profile_id.as_deref(),
        Some("profile-alpha")
    );
    assert_eq!(
        expected.clients[1].profile_id.as_deref(),
        Some("profile-bravo")
    );
    assert_saved(&app, &expected);
}

#[actix_web::test]
async fn blank_deprecated_install_dir_preserves_headless_definition() {
    let mut app = seeded_app().await;
    app.login_as("admin", "fixture-password").await;
    let csrf = app.csrf_token_from("/quma/headless").await;
    let response = app.post_form(ROUTE, &form(&csrf, Some(""))).await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        response.headers().get("location").unwrap(),
        "/quma/headless"
    );
    assert_saved(&app, &expected_after_save(configured_headless()));
}

#[actix_web::test]
async fn legacy_headless_form_without_path_preserves_clients() {
    let mut app = seeded_app().await;
    app.login_as("admin", "fixture-password").await;
    let csrf = app.csrf_token_from("/quma/headless").await;
    let response = app.post_form(ROUTE, &form(&csrf, None)).await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_saved(&app, &expected_after_save(configured_headless()));
}

#[actix_web::test]
async fn headless_save_refuses_permission_and_bad_csrf_without_mutation() {
    let mut app = seeded_app().await;
    let before = std::fs::read(&app.app_state.config_path).unwrap();
    let in_memory = app.app_state.config.read().clone();
    app.login_as("player", "fixture-password").await;
    // This token must be valid for the player session: an invalid token would
    // hide a missing SettingsManage check behind the CSRF rejection.
    let player_csrf = app.csrf_token_from("/quma/").await;
    let response = app.post_form(ROUTE, &form(&player_csrf, Some(""))).await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_eq!(std::fs::read(&app.app_state.config_path).unwrap(), before);
    assert_eq!(*app.app_state.config.read(), in_memory);

    app.login_as("admin", "fixture-password").await;
    let csrf = app.csrf_token_from("/quma/headless").await;
    let response = app.post_form(ROUTE, &form("invalid", None)).await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_eq!(std::fs::read(&app.app_state.config_path).unwrap(), before);
    assert_eq!(*app.app_state.config.read(), in_memory);
    let response = app.post_form(ROUTE, &form(&csrf, None)).await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
}

#[actix_web::test]
async fn fresh_definition_save_does_not_start_or_stop_clients() {
    if let Some(log) = std::env::var_os("QUMA_TASK2_LIFECYCLE_LOG") {
        let log = std::path::PathBuf::from(log);
        let mut app = TestAppBuilder::new()
            .with_nested_layout()
            .with_user("admin", "fixture-password", "admin")
            .with_headless_service()
            .build()
            .await;
        assert!(app.app_state.config.read().headless.is_none());
        assert!(app.app_state.container_mgr.is_some());
        let state = app.app_state.clone();
        let service = state.headless_service().unwrap();
        service.client_states().write().await.push(ClientState {
            index: 1,
            container_name: "quma-task2-disposable-client".into(),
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
            profile_id: None,
            prev_fika_status: None,
        });
        app.login_as("admin", "fixture-password").await;
        let csrf = app.csrf_token_from("/quma/headless").await;
        let response = app.post_form(ROUTE, &form(&csrf, None)).await;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_saved(&app, &expected_after_save(HeadlessConfig::default()));
        assert_eq!(service.client_states().read().await.len(), 1);
        assert_eq!(
            std::fs::read(&log).unwrap(),
            b"",
            "save contacted container API"
        );
        assert!(!app.dirs().headless_base.exists());
        assert!(!app.dirs().root.join("headless-policy").exists());

        // Positive control: the SAME available service and stopped client can
        // issue a stop through the disposable socket. The pre-stop zero count
        // would fail for an implicit stop during the settings request.
        service
            .client_lifecycle(1, LifecycleAction::Stop)
            .await
            .unwrap();
        assert!(std::fs::read_to_string(&log).unwrap().contains("/stop"));
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let socket = tmp.path().join("docker.sock");
    let log = tmp.path().join("requests.log");
    std::fs::write(&log, b"").unwrap();
    let listener = UnixListener::bind(&socket).unwrap();
    listener.set_nonblocking(true).unwrap();
    let done = Arc::new(AtomicBool::new(false));
    let stop = Arc::clone(&done);
    let recorded = log.clone();
    let join = std::thread::spawn(move || {
        while !stop.load(Ordering::SeqCst) {
            let (mut stream, _) = match listener.accept() {
                Ok(connection) => connection,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(std::time::Duration::from_millis(2));
                    continue;
                }
                Err(e) => panic!("disposable socket: {e}"),
            };
            stream
                .set_read_timeout(Some(std::time::Duration::from_secs(5)))
                .unwrap();
            let mut bytes = Vec::new();
            let mut buf = [0; 4096];
            while !bytes.windows(4).any(|part| part == b"\r\n\r\n") {
                let count = stream.read(&mut buf).unwrap();
                if count == 0 {
                    break;
                }
                bytes.extend_from_slice(&buf[..count]);
            }
            let line = String::from_utf8(bytes)
                .unwrap()
                .lines()
                .next()
                .unwrap()
                .to_owned();
            std::fs::OpenOptions::new()
                .append(true)
                .open(&recorded)
                .unwrap()
                .write_all(format!("{line}\n").as_bytes())
                .unwrap();
            write!(
                stream,
                "HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            )
            .unwrap();
        }
    });
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "fresh_definition_save_does_not_start_or_stop_clients",
            "--nocapture",
        ])
        .env("QUMA_TASK2_LIFECYCLE_LOG", &log)
        .env("DOCKER_HOST", format!("unix://{}", socket.display()))
        .env("XDG_RUNTIME_DIR", tmp.path())
        .output()
        .unwrap();
    done.store(true, Ordering::SeqCst);
    join.join().unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let calls = std::fs::read_to_string(&log).unwrap();
    assert_eq!(
        calls.lines().count(),
        1,
        "only positive control may use the socket"
    );
    assert!(calls.contains("POST ") && calls.contains("/stop"));
}

#[actix_web::test]
async fn headless_page_shows_derived_location_without_editable_path() {
    let mut app = seeded_app().await;
    app.login_as("admin", "fixture-password").await;
    let response = app.get("/quma/headless").await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = actix_web::test::read_body(response).await;
    let html = std::str::from_utf8(&body).unwrap();
    assert!(html.contains("Headless data location"));
    assert!(html.contains(&app.dirs().headless_base.display().to_string()));
    assert!(!html.contains("name=\"install_dir\""));
    assert!(!html.contains("/legacy/client-location"));
}
