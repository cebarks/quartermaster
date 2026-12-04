mod common;

use actix_web::http::StatusCode;
use common::TestAppBuilder;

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
async fn workbench_one_shell() {
    let mut admin = TestAppBuilder::new()
        .with_user("admin", "pass", "admin")
        .build()
        .await;
    admin.login_as("admin", "pass").await;

    let admin_response = admin.get("/quma/").await;
    assert_eq!(admin_response.status(), StatusCode::OK);
    let admin_html =
        String::from_utf8(actix_web::test::read_body(admin_response).await.to_vec()).unwrap();
    assert!(admin_html.contains("Manage server") && admin_html.contains("aria-current=\"page\""));
    assert!(admin_html.contains("signed-in-sidebar"));

    let mut public = TestAppBuilder::new()
        .with_invite("workbench-join", None)
        .build()
        .await;
    for path in ["/quma/login", "/quma/join?code=workbench-join"] {
        let response = public.get(path).await;
        assert_eq!(response.status(), StatusCode::OK);
        let html = String::from_utf8(actix_web::test::read_body(response).await.to_vec()).unwrap();
        assert!(!html.contains("signed-in-sidebar"));
    }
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
