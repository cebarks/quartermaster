mod common;

use actix_web::http::StatusCode;
use common::{TestApp, TestAppBuilder};
use serde_json::{json, Value};
use spt_quartermaster::db::rbac::Permission;
use spt_quartermaster::db::{
    queue_review::ReviewPolicy,
    users::{InsertPendingOp, QueueAction},
};
use spt_quartermaster::fika::client::FikaClient;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn seed_overview_queue(app: &common::TestApp) {
    let archive = app.dirs().root.join("overview-fixture.zip");
    std::fs::write(&archive, b"synthetic fingerprint fixture").unwrap();
    let db = app.db.lock();
    for (id, policy) in [
        (81, ReviewPolicy::ReviewRequired),
        (82, ReviewPolicy::ReviewRequired),
        (83, ReviewPolicy::CliAutomatic),
    ] {
        db.insert_pending_op(&InsertPendingOp {
            origin: if policy == ReviewPolicy::ReviewRequired {
                "web"
            } else {
                "cli"
            },
            review_policy: policy,
            action: QueueAction::Install,
            forge_mod_id: Some(id),
            forge_version_id: Some(1),
            mod_name: "Hidden batch fixture",
            metadata: None,
            queued_by: Some("host"),
            item_type: "mod",
            forge_addon_id: None,
            archive_path: archive.to_str(),
            source: "forge",
            source_url: None,
        })
        .unwrap();
    }
    std::fs::remove_file(archive).unwrap();
}

async fn html(app: &mut common::TestApp, path: &str) -> String {
    let response = app.get(path).await;
    assert_eq!(response.status(), StatusCode::OK, "{path}");
    String::from_utf8(actix_web::test::read_body(response).await.to_vec()).unwrap()
}

#[actix_web::test]
async fn workbench_overview_host_actions() {
    let mut app = TestAppBuilder::new()
        .with_user("host", "pass", "admin")
        .with_user("limited", "pass", "player")
        .with_user("resolver", "pass", "player")
        .with_fika_installed()
        .build()
        .await;
    {
        let db = app.db.lock();
        db.create_role("queue-only", "Queue only", &[Permission::QueueManage])
            .unwrap();
        let limited = db.get_user_by_username("limited").unwrap().unwrap();
        db.update_user_role(limited.id, "queue-only").unwrap();
        db.create_role(
            "resolve-only",
            "Resolve only",
            &[Permission::RequestsResolve],
        )
        .unwrap();
        let resolver = db.get_user_by_username("resolver").unwrap().unwrap();
        db.update_user_role(resolver.id, "resolve-only").unwrap();
        db.create_mod_request(
            limited.id,
            987,
            "Private decision fixture",
            None,
            None,
            "unknown",
            None,
        )
        .unwrap();
        let approved = db
            .create_mod_request(
                limited.id,
                988,
                "Legacy approved",
                None,
                None,
                "unknown",
                None,
            )
            .unwrap();
        use spt_quartermaster::db::requests::RequestStatus;
        assert!(db
            .transition_request_status(
                approved,
                &[RequestStatus::Pending],
                RequestStatus::Approved,
                None,
                None,
            )
            .unwrap());
    }
    app.app_state.config.write().headless = Some(Default::default());
    seed_overview_queue(&app);
    app.login_as("host", "pass").await;
    let overview = html(&mut app, "/quma/").await;
    assert!(overview.contains("<h1>Overview</h1>"));
    assert!(overview.contains("tab=staged") && overview.contains("/quma/logs"));
    assert!(overview.contains("/quma/metrics") && overview.contains("/quma/headless"));
    let runtime = overview.find("id=\"server-status\"").unwrap();
    let progress = overview.find("id=\"my-progress-heading\"").unwrap();
    let summary = overview.find("id=\"overview-mod-summary\"");
    assert!(
        summary.is_some_and(|summary| runtime < summary && summary < progress),
        "host runtime and review work should precede personal progress"
    );
    assert_eq!(
        overview
            .matches("hx-get=\"/quma/api/dashboard/mods\"")
            .count(),
        1
    );
    assert!(!overview.contains("action=\"/quma/queue/apply\""));
    let mods = html(&mut app, "/quma/api/dashboard/mods").await;
    assert!(
        mods.contains("Requests to review: <strong>1</strong>") && mods.contains("tab=requests")
    );
    assert!(mods.contains("id=\"overview-review-work\"") && !mods.contains("Legacy approved"));
    assert!(mods.contains("tab=staged") && mods.contains("Staged changes: <strong>2</strong>"));
    assert!(!mods.contains("Hidden batch fixture") && !mods.contains("overview-fixture.zip"));
    let server = html(&mut app, "/quma/api/dashboard/server").await;
    assert!(server.contains("Unavailable") && !server.contains("> Down"));
    let clients = html(&mut app, "/quma/api/dashboard/headless-status").await;
    assert!(clients.contains("Headless status unavailable") && !clients.contains("No clients"));

    app.login_as("limited", "pass").await;
    let overview = html(&mut app, "/quma/").await;
    assert!(overview.contains("tab=staged"));
    assert!(!overview.contains("/quma/logs") && !overview.contains("/quma/metrics"));
    assert!(!overview.contains("hx-get=\"/quma/api/dashboard/headless-status\""));
    let mods = html(&mut app, "/quma/api/dashboard/mods").await;
    assert!(!mods.contains("overview-request-decisions"));
    assert!(!mods.contains("action=\"/quma/queue/apply\""));
    assert_eq!(
        app.get("/quma/api/dashboard/headless-status")
            .await
            .status(),
        StatusCode::FORBIDDEN
    );
    app.login_as("resolver", "pass").await;
    let mods = html(&mut app, "/quma/api/dashboard/mods").await;
    assert!(
        mods.contains("Requests to review: <strong>1</strong>")
            && !mods.contains("overview-staged-changes")
    );
    let overview = html(&mut app, "/quma/").await;
    assert!(overview.contains("Review requests") && !overview.contains("tab=staged"));
}

#[actix_web::test]
async fn workbench_overview_player_actions() {
    let mut app = TestAppBuilder::new()
        .with_user("alice", "pass", "player")
        .with_user("bob", "pass", "player")
        .with_user("unlinked", "pass", "player")
        .build()
        .await;
    seed_overview_queue(&app);
    let (alice_raid, bob_raid) = {
        let db = app.db.lock();
        let mut ids = Vec::new();
        for (name, map, request) in [
            ("alice", "Alice-map", "Alice-request"),
            ("bob", "Bob-map", "Bob-request"),
        ] {
            let user = db.get_user_by_username(name).unwrap().unwrap();
            db.update_user_spt_profile_id(user.id, Some(&format!("{name}-profile")))
                .unwrap();
            let raid = db
                .insert_raid(
                    user.id,
                    &format!("{name}-profile"),
                    None,
                    "pmc",
                    None,
                    map,
                    None,
                    "2026-12-03T12:00:00Z",
                    None,
                    None,
                    None,
                )
                .unwrap();
            db.finish_raid(
                raid,
                "2026-12-03T12:10:00Z",
                Some(600),
                "Survived",
                None,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            db.create_mod_request(user.id, 700 + user.id, request, None, None, "unknown", None)
                .unwrap();
            ids.push(raid);
        }
        (ids[0], ids[1])
    };
    for (name, other, own_raid, other_raid) in [
        ("alice", "Bob", alice_raid, bob_raid),
        ("bob", "Alice", bob_raid, alice_raid),
    ] {
        app.login_as(name, "pass").await;
        let overview = html(&mut app, "/quma/?username=unlinked").await;
        assert!(
            overview.contains("My latest raid")
                && overview.contains(&format!("/quma/raids/{own_raid}"))
        );
        assert!(overview.contains(&format!("/quma/profiles/{name}")));
        assert!(overview.contains("/quma/setup") && !overview.contains("tab=staged"));
        let runtime = overview.find("id=\"server-status\"").unwrap();
        let progress = overview.find("id=\"my-progress-heading\"").unwrap();
        assert!(
            runtime < progress
                && overview
                    .find("id=\"overview-player-setup\"")
                    .is_some_and(|setup| setup < progress)
                && overview
                    .find("id=\"overview-mod-summary\"")
                    .is_some_and(|summary| progress < summary),
            "player connection, setup and own activity must read in that order"
        );
        assert!(
            !overview.contains(other) && !overview.contains(&format!("/quma/raids/{other_raid}\""))
        );
        let mods = html(&mut app, "/quma/api/dashboard/mods?username=unlinked").await;
        assert!(mods.contains("My requests") && mods.contains("Pending"));
        assert!(mods.contains(if name == "alice" {
            "Alice-request"
        } else {
            "Bob-request"
        }));
        assert!(
            !mods.contains(other)
                && !mods.contains("tab=staged")
                && !mods.contains("overview-review-work")
                && !mods.contains("overview-request-decisions")
        );
        let server = html(&mut app, "/quma/api/dashboard/server").await;
        assert!(server.contains("Unavailable") && !server.contains("error sending request"));
        let players = html(&mut app, "/quma/api/dashboard/players").await;
        assert!(players.contains("unavailable") && !players.contains("No players online"));
        assert_eq!(
            app.get(&format!("/quma/raids/{other_raid}")).await.status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            app.get(&format!("/quma/profiles/{}", other.to_lowercase()))
                .await
                .status(),
            StatusCode::FORBIDDEN
        );
    }
    app.login_as("alice", "pass").await;
    for part in ["quests", "traders", "hideout", "stash"] {
        assert_eq!(
            app.get(&format!("/quma/api/profiles/bob/{part}"))
                .await
                .status(),
            StatusCode::FORBIDDEN
        );
    }
    assert_eq!(
        app.get("/quma/profiles/bob/raids").await.status(),
        StatusCode::FORBIDDEN
    );
    app.login_as("unlinked", "pass").await;
    let overview = html(&mut app, "/quma/").await;
    assert!(
        overview.contains("No SPT profile linked") && overview.contains("No raids recorded yet")
    );
    assert!(!overview.contains("Alice-map") && !overview.contains("Bob-map"));
    let mods = html(&mut app, "/quma/api/dashboard/mods").await;
    assert!(
        mods.contains("No requests yet")
            && !mods.contains("Alice-request")
            && !mods.contains("Bob-request")
    );
}

#[actix_web::test]
async fn workbench_play_deep_links() {
    let mut app = TestAppBuilder::new()
        .with_user("player", "pass", "player")
        .build()
        .await;
    app.login_as("player", "pass").await;
    for (path, heading) in [
        ("/quma/stats", "Raid stats"),
        ("/quma/setup", "Player setup"),
        ("/quma/notes", "Notes"),
        ("/quma/profiles/player", "player"),
        ("/quma/profiles/player/raids", "player — Raids"),
        ("/quma/raids", "All Raids"),
    ] {
        let page = html(&mut app, path).await;
        assert!(page.contains(&format!("<h1>{heading}</h1>")), "{path}");
        assert!(page.contains("aria-label=\"Play destinations\""), "{path}");
        assert!(page.contains("class=\"page-heading\""), "{path}");
        assert!(
            !page.contains("onclick=\"window.location="),
            "Keyboard users need actual raid links"
        );
    }
}

#[actix_web::test]
async fn workbench_overview_request_history_is_bounded_and_truthful() {
    let mut app = TestAppBuilder::new()
        .with_user("player", "pass", "player")
        .build()
        .await;
    {
        let db = app.db.lock();
        let user = db.get_user_by_username("player").unwrap().unwrap();
        for n in 0..7 {
            let id = db
                .create_mod_request(
                    user.id,
                    900 + n,
                    &format!("Request-{n}"),
                    None,
                    None,
                    "unknown",
                    None,
                )
                .unwrap();
            if n == 6 {
                db.conn()
                    .execute(
                        "UPDATE mod_requests SET status='installed' WHERE id=?1",
                        [id],
                    )
                    .unwrap();
            }
            if n == 5 {
                db.conn().execute("UPDATE mod_requests SET stage_failed=1, stage_failure_kind='fetch' WHERE id=?1", [id]).unwrap();
            }
        }
    }
    app.login_as("player", "pass").await;
    let summary = html(&mut app, "/quma/api/dashboard/mods").await;
    assert!(!summary.contains("Request-0") && !summary.contains("Request-1"));
    for n in 2..7 {
        assert!(summary.contains(&format!("Request-{n}")));
    }
    assert!(summary.contains("Previously fulfilled · no longer installed"));
    assert!(summary.contains("Staging failed · could not fetch a compatible target"));
    assert!(!summary.contains("tab=staged"));
}

#[actix_web::test]
async fn workbench_overview_presence_states_and_messaging() {
    use wiremock::{
        matchers::{method, path},
        Mock, ResponseTemplate,
    };
    let server = wiremock::MockServer::start().await;
    let mut app = TestAppBuilder::new()
        .with_user("host", "pass", "admin")
        .with_user("player", "pass", "player")
        .with_mock_fika()
        .with_mock_server(server)
        .build()
        .await;
    app.login_as("host", "pass").await;
    let failed = html(&mut app, "/quma/api/dashboard/players").await;
    assert!(failed.contains("unavailable") && !failed.contains("No players online"));
    let mock = Mock::given(method("POST"))
        .and(path("/fika/presence/get"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
        .mount_as_scoped(&app._mock_server)
        .await;
    let empty = html(&mut app, "/quma/api/dashboard/players").await;
    assert!(empty.contains("No players online") && !empty.contains("unavailable"));
    drop(mock);
    Mock::given(method("POST"))
        .and(path("/fika/presence/get"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!([{
                "profileId":"fixture-profile", "nickname":"Online fixture", "level":9,
                "activity":0, "activityStartedTimestamp":0, "raidInformation":null
            }])),
        )
        .mount(&app._mock_server)
        .await;
    let populated = html(&mut app, "/quma/api/dashboard/players").await;
    assert!(populated.contains("Online fixture") && populated.contains("/message"));
    assert!(populated.contains("aria-label=\"Message to Online fixture\""));
    assert!(html(&mut app, "/quma/")
        .await
        .contains("action=\"/quma/broadcast\""));
    app.login_as("player", "pass").await;
    let populated = html(&mut app, "/quma/api/dashboard/players").await;
    assert!(populated.contains("Online fixture") && !populated.contains("/message"));
    assert!(!html(&mut app, "/quma/")
        .await
        .contains("action=\"/quma/broadcast\""));
}

#[actix_web::test]
#[ignore = "private loopback browser fixture; controlled by Task 7 evidence markers"]
async fn workbench_overview_browser_fixture() {
    use wiremock::{
        matchers::{method, path},
        Mock, ResponseTemplate,
    };
    let app = TestAppBuilder::new()
        .with_user("host", "fixture-only", "admin")
        .with_user("alice", "fixture-only", "player")
        .with_user("bob", "fixture-only", "player")
        .with_user("unlinked", "fixture-only", "player")
        .with_external_url("https://fixture.invalid")
        .with_mock_fika()
        .build()
        .await;
    Mock::given(method("POST"))
        .and(path("/fika/presence/get"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
        .mount(&app._mock_server)
        .await;
    seed_overview_queue(&app);
    {
        let db = app.db.lock();
        for name in ["alice", "bob"] {
            let user = db.get_user_by_username(name).unwrap().unwrap();
            db.update_user_spt_profile_id(user.id, Some(&format!("{name}-profile")))
                .unwrap();
            db.create_mod_request(
                user.id,
                500 + user.id,
                &format!("{name}-request"),
                None,
                None,
                "unknown",
                None,
            )
            .unwrap();
        }
    }
    let (handle, port) = app.serve_loopback().await;
    let evidence = std::path::Path::new(".superpowers/sdd/2026-12-03-dashboard-workbench");
    let stop = evidence.join("task-7-browser.stop");
    let raid = evidence.join("task-7-browser.raid");
    let refresh = evidence.join("task-7-browser.refresh");
    assert!(!stop.exists() && !raid.exists() && !refresh.exists());
    std::fs::write(
        evidence.join("task-7-browser-ready.json"),
        serde_json::json!({"url":format!("http://127.0.0.1:{port}")}).to_string(),
    )
    .unwrap();
    println!("PRIVATE FIXTURE READY http://127.0.0.1:{port}");
    for _ in 0..1800 {
        if stop.exists() {
            break;
        }
        if raid.exists() {
            std::fs::remove_file(&raid).unwrap();
            let db = app.db.lock();
            let user = db.get_user_by_username("alice").unwrap().unwrap();
            let id = db
                .insert_raid(
                    user.id,
                    "alice-profile",
                    None,
                    "pmc",
                    None,
                    "Alice completed raid",
                    None,
                    "2026-12-03T12:00:00Z",
                    None,
                    None,
                    None,
                )
                .unwrap();
            db.finish_raid(
                id,
                "2026-12-03T12:10:00Z",
                Some(600),
                "Survived",
                None,
                None,
                None,
                None,
                None,
            )
            .unwrap();
        }
        if refresh.exists() {
            std::fs::remove_file(&refresh).unwrap();
            let _ = app
                .app_state
                .events
                .send(spt_quartermaster::web::sse::ServerEvent::ModsChanged);
        }
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    }
    handle.stop(true).await;
    assert!(stop.exists(), "fixture timed out");
    std::fs::remove_file(stop).unwrap();
    assert_eq!(app.db.lock().list_pending_ops().unwrap().len(), 3);
    assert!(app.db.lock().list_mods().unwrap().is_empty());
}

#[actix_web::test]
async fn workbench_overview_action_identities_follow_permissions() {
    let mut app = TestAppBuilder::new()
        .with_user("host", "pass", "admin")
        .with_user("player", "pass", "player")
        .with_user("queue-only", "pass", "player")
        .with_user("resolve-only", "pass", "player")
        .build()
        .await;
    {
        let db = app.db.lock();
        for (name, permission) in [
            ("queue-only", Permission::QueueManage),
            ("resolve-only", Permission::RequestsResolve),
        ] {
            db.create_role(name, name, &[permission]).unwrap();
            let user = db.get_user_by_username(name).unwrap().unwrap();
            assert_eq!(db.update_user_role(user.id, name).unwrap(), 1);
        }
    }
    for (name, staged, decisions) in [
        ("host", true, true),
        ("player", false, false),
        ("queue-only", true, false),
        ("resolve-only", false, true),
    ] {
        app.login_as(name, "pass").await;
        for _ in 0..2 {
            let fragment = html(&mut app, "/quma/api/dashboard/mods").await;
            for (id, href, allowed) in [
                ("overview-open-library", "/quma/mods", true),
                ("overview-staged-changes", "/quma/mods?tab=staged", staged),
                (
                    "overview-request-decisions",
                    "/quma/mods?tab=requests",
                    decisions,
                ),
                ("overview-view-requests", "/quma/mods?tab=requests", true),
            ] {
                assert_eq!(
                    fragment.matches(&format!("id=\"{id}\"")).count(),
                    usize::from(allowed),
                    "{name}: {id}"
                );
                if allowed {
                    assert!(fragment.contains(&format!("id=\"{id}\" href=\"{href}\"")));
                }
            }
            assert!(!fragment.contains("action=\"/quma/queue/apply\""));
        }
        let page = html(&mut app, "/quma/").await;
        assert!(
            !page.contains("id=\"overview-open-library\""),
            "Identities belong only to the local partial, not the outer shell"
        );
    }
}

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
        assert!(
            !html.contains("Player status unavailable — Fika did not provide presence"),
            "{html}"
        );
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
#[ignore = "private loopback overview focus fixture; requires browser driver and stop marker"]
async fn workbench_overview_focus_browser_fixture() {
    let phase = std::env::var("QUMA_FIX1_PHASE").unwrap_or_else(|_| "manual".into());
    assert!(["red", "green", "manual"].contains(&phase.as_str()));
    let app = TestAppBuilder::new()
        .with_user("host", "fixture-only", "admin")
        .with_user("player", "fixture-only", "player")
        .with_user("queue-only", "fixture-only", "player")
        .with_user("resolve-only", "fixture-only", "player")
        .build()
        .await;
    {
        let db = app.db.lock();
        for (name, permission) in [
            ("queue-only", Permission::QueueManage),
            ("resolve-only", Permission::RequestsResolve),
        ] {
            db.create_role(name, name, &[permission]).unwrap();
            let id = db.get_user_by_username(name).unwrap().unwrap().id;
            assert_eq!(db.update_user_role(id, name).unwrap(), 1);
        }
    }
    let evidence = std::path::Path::new(".superpowers/sdd/2026-12-03-dashboard-workbench");
    let prefix = format!("task-7-fix1-{phase}");
    let stop = evidence.join(format!("{prefix}.stop"));
    let refresh = evidence.join(format!("{prefix}.refresh"));
    assert!(!stop.exists() && !refresh.exists());
    let (handle, port) = app.serve_loopback().await;
    std::fs::write(
        evidence.join(format!("{prefix}-ready.json")),
        serde_json::json!({"url":format!("http://127.0.0.1:{port}")}).to_string(),
    )
    .unwrap();
    println!("PRIVATE FOCUS FIXTURE READY http://127.0.0.1:{port}");
    for _ in 0..1200 {
        if stop.exists() {
            break;
        }
        if refresh.exists() {
            std::fs::remove_file(&refresh).unwrap();
            app.app_state
                .events
                .send(spt_quartermaster::web::sse::ServerEvent::ModsChanged)
                .unwrap();
        }
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    }
    handle.stop(true).await;
    assert!(stop.exists(), "fixture timed out");
    std::fs::remove_file(stop).unwrap();
    assert!(app.db.lock().list_pending_ops().unwrap().is_empty());
    assert!(app.db.lock().list_mods().unwrap().is_empty());
}

#[actix_web::test]
async fn dashboard_players_distinguish_empty_presence_from_backend_failure() {
    let empty = "No players online";
    let unavailable = "Player status unavailable — Fika did not provide presence";
    for (status, expected, absent) in [(200, empty, unavailable), (500, unavailable, empty)] {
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
    assert!(admin_html.contains(">Server</p>") && admin_html.contains("aria-current=\"page\""));
    assert!(
        admin_html.contains("href=\"/quma/admin\"")
            && admin_html.contains("href=\"/quma/settings\"")
    );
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
