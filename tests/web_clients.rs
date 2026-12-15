mod common;

use actix_web::http::StatusCode;
use common::TestAppBuilder;

#[actix_web::test]
async fn headless_list_requires_auth() {
    let mut app = TestAppBuilder::new().build().await;

    let resp = app.get("/quma/headless").await;
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
}

#[actix_web::test]
async fn headless_list_loads() {
    let mut app = TestAppBuilder::new()
        .with_user("admin", "pass", "admin")
        .build()
        .await;

    app.login_as("admin", "pass").await;

    let resp = app.get("/quma/headless").await;
    assert_eq!(resp.status(), StatusCode::OK);
}

#[actix_web::test]
async fn b1_status_ui_reports_retry_without_exposing_private_evidence() {
    use spt_quartermaster::client::{ClientHealth, ClientState, ContainerStatus};
    if std::env::var_os("QUMA_B1_STATUS_FIXTURE").is_none() {
        let tmp = tempfile::tempdir().unwrap();
        let socket = tmp.path().join("offline.sock");
        let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let outcome = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "b1_status_ui_reports_retry_without_exposing_private_evidence",
            ])
            .env("QUMA_B1_STATUS_FIXTURE", "1")
            .env("DOCKER_HOST", format!("unix://{}", socket.display()))
            .env("XDG_RUNTIME_DIR", tmp.path())
            .status()
            .unwrap();
        assert!(outcome.success());
        return;
    }
    let mut app = TestAppBuilder::new()
        .with_nested_layout()
        .with_user("admin", "pass", "admin")
        .with_headless_service()
        .build()
        .await;
    app.login_as("admin", "pass").await;
    let service = app.app_state.headless_service().unwrap();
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
    let policy = app.dirs().root.join("headless-policy/client-1");
    std::fs::create_dir_all(&policy).unwrap();
    std::fs::write(policy.join("sync-status.json"),
        br#"{"state":"retrying","reason":"storage_pressure","retry_secs":37,"token":"private-token-123","host":"/private/host"}"#).unwrap();
    let response = app.get("/quma/api/headless/status-partial").await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = String::from_utf8(actix_web::test::read_body(response).await.to_vec()).unwrap();
    assert!(body.contains("retrying") && body.contains("storage_pressure"));
    assert!(body.contains("37s"), "retry timing missing from status");
    assert!(!body.contains("private-token-123") && !body.contains("/private/host"));
}
