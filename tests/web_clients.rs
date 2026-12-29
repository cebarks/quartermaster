mod common;

use actix_web::http::StatusCode;
use common::{TestApp, TestAppBuilder};
use serde_json::json;
use spt_quartermaster::client::{ClientHealth, ClientState, ContainerStatus};
use spt_quartermaster::fika::client::FikaClient;
use spt_quartermaster::spt::headless::EHeadlessStatus;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

async fn start_raid_app(role: &str, response: ResponseTemplate, expected_calls: u64) -> TestApp {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/fika/raid/headless/start"))
        .and(header("requestcompressed", "0"))
        .and(header("responsecompressed", "0"))
        .respond_with(response)
        .expect(expected_calls)
        .mount(&server)
        .await;

    let client = FikaClient::new(&server.uri(), "test-key".into()).unwrap();
    let mut app = TestAppBuilder::new()
        .with_user("testuser", "password", role)
        .with_fika_client(client)
        .with_api_token("test-api-token")
        .with_mock_server(server)
        .with_headless_service()
        .build()
        .await;
    let states = app.app_state.headless_service().unwrap().client_states();
    states.write().await.push(ClientState {
        index: 1,
        container_name: "fika-headless-1".into(),
        container_status: ContainerStatus::Running,
        fika_status: Some(EHeadlessStatus::Ready),
        players: vec![],
        cpu_percent: None,
        memory_mb: None,
        restart_count: 0,
        last_restart: None,
        health: ClientHealth::Healthy,
        restarting: false,
        consecutive_failures: 0,
        first_seen: chrono::Utc::now(),
        manually_stopped: false,
        profile_id: Some("aaaaaaaaaaaaaaaaaaaaaaaa".into()),
        prev_fika_status: None,
    });
    app.login_as("testuser", "password").await;
    app
}

#[actix_web::test]
async fn start_raid_shows_wrapped_fika_rejection_instead_of_success() {
    let mut app = start_raid_app(
        "admin",
        ResponseTemplate::new(200).set_body_json(json!({
            "Result": {"matchId": null, "error": "This headless client is not available."},
            "Id": 1,
            "Status": 5,
            "IsCanceled": false,
            "IsCompleted": true,
            "IsCompletedSuccessfully": true,
            "CreationOptions": 0,
            "IsFaulted": false
        })),
        1,
    )
    .await;
    let csrf = app.csrf_token_from("/quma/headless/1").await;

    let response = app
        .post_form(
            "/quma/headless/1/start-raid",
            &format!("csrf_token={csrf}&location_id=bigmap&time=1"),
        )
        .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        response.headers().get("Location").unwrap(),
        "/quma/headless/1"
    );

    let response = app.get("/quma/headless/1").await;
    let html = String::from_utf8(actix_web::test::read_body(response).await.to_vec()).unwrap();
    assert!(
        html.contains("This headless client is not available."),
        "{html}"
    );
    assert!(!html.contains("Raid started on client"), "{html}");
    assert!(!html.contains("Raid start requested on client"), "{html}");
}

#[actix_web::test]
async fn start_raid_reports_request_acceptance_without_claiming_raid_loaded() {
    let direct = json!({"matchId": "aaaaaaaaaaaaaaaaaaaaaaaa", "error": null});
    for body in [
        direct.clone(),
        json!({
            "Result": direct,
            "Id": 1,
            "Status": 5,
            "IsCanceled": false,
            "IsCompleted": true,
            "IsCompletedSuccessfully": true,
            "CreationOptions": 0,
            "IsFaulted": false
        }),
    ] {
        let mut app =
            start_raid_app("admin", ResponseTemplate::new(200).set_body_json(body), 1).await;
        let csrf = app.csrf_token_from("/quma/headless/1").await;

        let response = app
            .post_form(
                "/quma/headless/1/start-raid",
                &format!("csrf_token={csrf}&location_id=bigmap&time=1"),
            )
            .await;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        let response = app.get("/quma/headless/1").await;
        let html = String::from_utf8(actix_web::test::read_body(response).await.to_vec()).unwrap();
        assert!(html.contains("Raid start requested on client 1"), "{html}");
        assert!(!html.contains("Raid started on client"), "{html}");
        let states = app.app_state.headless_service().unwrap().client_states();
        assert_eq!(
            states.read().await[0].fika_status,
            Some(EHeadlessStatus::Ready)
        );
    }
}

#[actix_web::test]
async fn start_raid_preserves_permission_and_csrf_checks_before_contacting_fika() {
    for (role, valid_csrf) in [("player", true), ("admin", false)] {
        let mut app = start_raid_app(
            role,
            ResponseTemplate::new(200).set_body_json(json!({
                "matchId": "aaaaaaaaaaaaaaaaaaaaaaaa",
                "error": null
            })),
            0,
        )
        .await;
        let csrf = if valid_csrf {
            app.csrf_token_from("/quma/").await
        } else {
            "invalid-token".into()
        };
        let response = app
            .post_form(
                "/quma/headless/1/start-raid",
                &format!("csrf_token={csrf}&location_id=bigmap&time=1"),
            )
            .await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }
}

#[actix_web::test]
async fn api_start_raid_requires_headless_manage_before_contacting_fika() {
    let mut app = start_raid_app(
        "player",
        ResponseTemplate::new(200).set_body_json(json!({
            "matchId": "aaaaaaaaaaaaaaaaaaaaaaaa", "error": null
        })),
        0,
    )
    .await;
    let response = app
        .post_json(
            "/quma/api/headless/1/start-raid",
            &json!({"location_id": "bigmap", "time": 1, "use_event": false}),
        )
        .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
}

#[actix_web::test]
async fn api_start_raid_accepts_admin_sessions() {
    let mut app = start_raid_app(
        "admin",
        ResponseTemplate::new(200).set_body_json(json!({
            "matchId": "aaaaaaaaaaaaaaaaaaaaaaaa", "error": null
        })),
        1,
    )
    .await;
    let response = app
        .post_json(
            "/quma/api/headless/1/start-raid",
            &json!({"location_id": "bigmap", "time": 1, "use_event": false}),
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        actix_web::test::read_body_json::<serde_json::Value, _>(response).await,
        json!({"ok": true})
    );
}

#[actix_web::test]
async fn api_start_raid_preserves_api_token_administration() {
    let mut app = start_raid_app(
        "player",
        ResponseTemplate::new(200).set_body_json(json!({
            "matchId": "aaaaaaaaaaaaaaaaaaaaaaaa", "error": null
        })),
        1,
    )
    .await;
    let response = app
        .send_raw(
            actix_web::test::TestRequest::post()
                .uri("/quma/api/headless/1/start-raid")
                .insert_header(("X-Quma-Token", "test-api-token"))
                .set_json(json!({"location_id": "bigmap", "time": 1, "use_event": false}))
                .to_request(),
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        actix_web::test::read_body_json::<serde_json::Value, _>(response).await,
        json!({"ok": true})
    );
}

#[actix_web::test]
async fn start_raid_large_upstream_errors_keep_a_working_error_flash() {
    for (upstream, expected_error) in [
        (
            ResponseTemplate::new(502).set_body_string("oversized-upstream-detail".repeat(512)),
            "502 Bad Gateway",
        ),
        (
            ResponseTemplate::new(200).set_body_json(json!({
                "Result": {"matchId": null, "error": "oversized-upstream-detail".repeat(512)}
            })),
            "rejected",
        ),
    ] {
        let mut app = start_raid_app("admin", upstream, 1).await;
        let csrf = app.csrf_token_from("/quma/headless/1").await;
        let response = app
            .post_form(
                "/quma/headless/1/start-raid",
                &format!("csrf_token={csrf}&location_id=bigmap&time=1"),
            )
            .await;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        let response = app.get("/quma/headless/1").await;
        assert_eq!(response.status(), StatusCode::OK);
        let html = String::from_utf8(actix_web::test::read_body(response).await.to_vec()).unwrap();
        assert!(html.contains(expected_error), "{html}");
        assert!(!html.contains("oversized-upstream-detail"), "{html}");
        assert!(!html.contains("Raid start requested on client"), "{html}");
    }
}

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

#[actix_web::test]
async fn b1_review_delete_confirmation_discloses_suffix_rebuild_and_profile_retention() {
    use spt_quartermaster::{
        client::{ClientHealth, ClientState, ContainerStatus},
        config::{HeadlessClientDef, HeadlessConfig},
    };
    // ContainerManager discovery is process-global. As in the status fixture,
    // isolate it before construction and never connect to a developer daemon.
    if std::env::var_os("QUMA_B1_REVIEW_DELETE_UI").is_none() {
        let tmp = tempfile::tempdir().unwrap();
        let socket = tmp.path().join("offline.sock");
        let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let outcome = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "b1_review_delete_confirmation_discloses_suffix_rebuild_and_profile_retention",
                "--nocapture",
            ])
            .env("QUMA_B1_REVIEW_DELETE_UI", "1")
            .env("DOCKER_HOST", format!("unix://{}", socket.display()))
            .env("XDG_RUNTIME_DIR", tmp.path())
            .status()
            .unwrap();
        assert!(outcome.success(), "rendered delete disclosure child failed");
        return;
    }
    let mut app = TestAppBuilder::new()
        .with_nested_layout()
        .with_user("admin", "pass", "admin")
        .with_headless_service()
        .build()
        .await;
    {
        let mut config = app.app_state.config.write();
        config.headless = Some(HeadlessConfig {
            immutable_generations: true,
            clients: vec![HeadlessClientDef::default(); 3],
            ..Default::default()
        });
        config.save(&app.dirs().config_path()).unwrap();
    }
    let service = app.app_state.headless_service().unwrap();
    for index in 1..=3 {
        service.client_states().write().await.push(ClientState {
            index,
            container_name: format!("fika-headless-{index}"),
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
            profile_id: Some(format!("profile-{index}")),
            prev_fika_status: None,
        });
    }
    app.login_as("admin", "pass").await;
    let response = app.get("/quma/headless/2").await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = String::from_utf8(actix_web::test::read_body(response).await.to_vec()).unwrap();
    // Inspect the actual rendered confirmation attached to the destructive
    // action, not documentation elsewhere or source/template ordering.
    let delete_form = body
        .split("<form")
        .find(|form| form.contains("action=\"/quma/headless/2/delete\""))
        .and_then(|form| form.split("</form>").next())
        .expect("client detail must expose its delete action")
        .to_ascii_lowercase();
    assert!(delete_form.contains("csrf_token"));
    for effect in [
        "client 2", "client 3", "archiv", "rebuild", "profile", "preserv",
    ] {
        assert!(delete_form.contains(effect),
            "delete confirmation omits {effect:?}; operators must see suffix/private-state/profile effects before submitting: {delete_form}");
    }
    assert!(
        delete_form.contains("bootstrap"),
        "fresh private roots require disclosure of bootstrap before delete"
    );
    assert!(
        delete_form.contains("client 1"),
        "confirmation must identify the lower client that remains untouched"
    );
    assert!(
        !delete_form.contains("/private/") && !delete_form.contains("view.json"),
        "disclosure must describe effects without exposing private evidence paths"
    );
}
