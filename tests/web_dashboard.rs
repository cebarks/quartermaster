mod common;

use actix_web::http::StatusCode;
use common::{TestApp, TestAppBuilder};
use serde_json::{json, Value};
use spt_quartermaster::fika::client::FikaClient;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn current_presence_record() -> Value {
    json!({
        "nickname": "OnlinePlayer",
        "level": 24,
        "activity": 0,
        "activityStartedTimestamp": 1700000000_i64,
        "raidInformation": null
    })
}

async fn dashboard_with_presence(role: &str, response: ResponseTemplate) -> TestApp {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/fika/presence/get"))
        .and(header("requestcompressed", "0"))
        .and(header("responsecompressed", "0"))
        .respond_with(response)
        .expect(1)
        .mount(&server)
        .await;

    let client = FikaClient::new(&server.uri(), "test-key".into()).unwrap();
    let mut app = TestAppBuilder::new()
        .with_user("testuser", "password", role)
        .with_fika_client(client)
        .with_mock_server(server)
        .build()
        .await;
    app.login_as("testuser", "password").await;
    app
}

#[actix_web::test]
async fn dashboard_players_show_presence_without_identity_or_message_actions() {
    for profile_id in [None, Some(Value::Null), Some(json!("")), Some(json!("  "))] {
        let mut record = current_presence_record();
        if let Some(id) = profile_id {
            record["profileId"] = id;
        }
        let mut app = dashboard_with_presence(
            "admin",
            ResponseTemplate::new(200).set_body_json(json!([record])),
        )
        .await;

        let response = app.get("/quma/api/dashboard/players").await;
        assert_eq!(response.status(), StatusCode::OK);
        let html = String::from_utf8(actix_web::test::read_body(response).await.to_vec()).unwrap();
        assert!(html.contains("OnlinePlayer"), "{html}");
        assert!(html.contains("24"), "{html}");
        assert!(!html.contains("Fika integration not available"), "{html}");
        assert!(!html.contains("/quma/players/"), "{html}");
    }
}

#[actix_web::test]
async fn dashboard_players_keep_message_actions_only_for_authorized_identified_players() {
    for (role, can_message) in [("admin", true), ("player", false)] {
        let mut record = current_presence_record();
        record["profileId"] = json!("bbbbbbbbbbbbbbbbbbbbbbbb");
        let mut app = dashboard_with_presence(
            role,
            ResponseTemplate::new(200).set_body_json(json!([record])),
        )
        .await;

        let response = app.get("/quma/api/dashboard/players").await;
        assert_eq!(response.status(), StatusCode::OK);
        let html = String::from_utf8(actix_web::test::read_body(response).await.to_vec()).unwrap();
        assert!(html.contains("OnlinePlayer"), "{html}");
        assert_eq!(
            html.contains("/quma/players/bbbbbbbbbbbbbbbbbbbbbbbb/message"),
            can_message,
            "{html}"
        );
    }
}

#[actix_web::test]
async fn dashboard_players_distinguish_empty_presence_from_backend_failure() {
    for (status, expected, absent) in [
        (200, "No players online", "Fika integration not available"),
        (500, "Fika integration not available", "No players online"),
    ] {
        let mut app = dashboard_with_presence(
            "player",
            ResponseTemplate::new(status).set_body_json(json!([])),
        )
        .await;

        let response = app.get("/quma/api/dashboard/players").await;
        assert_eq!(response.status(), StatusCode::OK);
        let html = String::from_utf8(actix_web::test::read_body(response).await.to_vec()).unwrap();
        assert!(html.contains(expected), "{html}");
        assert!(!html.contains(absent), "{html}");
    }
}

#[actix_web::test]
async fn dashboard_requires_auth() {
    let mut app = TestAppBuilder::new().build().await;

    let response = app.get("/quma/").await;

    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let location = response
        .headers()
        .get("Location")
        .expect("redirect should have Location header");
    assert_eq!(location, "/quma/login");
}

#[actix_web::test]
async fn dashboard_loads_for_authenticated_user() {
    let mut app = TestAppBuilder::new()
        .with_user("testuser", "password", "player")
        .build()
        .await;

    app.login_as("testuser", "password").await;

    let response = app.get("/quma/").await;

    assert_eq!(response.status(), StatusCode::OK);
}

#[actix_web::test]
async fn dashboard_server_partial_requires_auth() {
    let mut app = TestAppBuilder::new().build().await;

    let response = app.get("/quma/api/dashboard/server").await;

    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let location = response
        .headers()
        .get("Location")
        .expect("redirect should have Location header");
    assert_eq!(location, "/quma/login");
}

#[actix_web::test]
async fn dashboard_partials_load() {
    let mut app = TestAppBuilder::new()
        .with_user("testuser", "password", "player")
        .build()
        .await;

    app.login_as("testuser", "password").await;

    let server_response = app.get("/quma/api/dashboard/server").await;
    assert_eq!(server_response.status(), StatusCode::OK);

    let mods_response = app.get("/quma/api/dashboard/mods").await;
    assert_eq!(mods_response.status(), StatusCode::OK);
}

#[actix_web::test]
async fn root_redirects_to_quma() {
    let mut app = TestAppBuilder::new().build().await;

    let response = app.get("/").await;

    assert_eq!(response.status(), StatusCode::FOUND);
    let location = response
        .headers()
        .get("Location")
        .expect("redirect should have Location header");
    assert_eq!(location, "/quma/");
}
