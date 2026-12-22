mod common;

use actix_web::http::StatusCode;
use common::{TestApp, TestAppBuilder};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

async fn nested_config_fixture() -> (TestApp, PathBuf, PathBuf) {
    let app = TestAppBuilder::new()
        .with_nested_layout()
        .with_user("admin", "password", "admin")
        .with_mod(777, "TestMod", "1.0.0")
        .build()
        .await;
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let mut config = app.app_state.config_cloned();
    config.server_container = None;
    config.server_host = Some("127.0.0.1".to_owned());
    config.server_port = Some(port);
    std::fs::write(
        &app.app_state.config_path,
        toml::to_string(&config).unwrap(),
    )
    .unwrap();
    *app.app_state.config.write() = config;
    let dirs = app.dirs().clone();
    std::fs::create_dir_all(dirs.spt_runtime()).unwrap();
    let relative = dirs
        .server_runtime_dir()
        .unwrap()
        .strip_prefix(&dirs.spt_server)
        .unwrap()
        .join("user/mods/TestMod/config/settings.json");
    let effective = dirs.mod_overlay().join(&relative);
    let installed = dirs.spt_server.join(&relative);
    std::fs::create_dir_all(effective.parent().unwrap()).unwrap();
    std::fs::create_dir_all(installed.parent().unwrap()).unwrap();
    std::fs::write(&effective, r#"{"value":1}"#).unwrap();
    std::fs::write(&installed, r#"{"value":0}"#).unwrap();
    (app, effective, installed)
}

async fn post_save(app: &mut TestApp, content: &str) -> actix_web::dev::ServiceResponse {
    app.login_as("admin", "password").await;
    let csrf = app
        .csrf_token_from("/quma/mods/1/config/settings.json")
        .await;
    app.post_form(
        "/quma/mods/1/config/settings.json",
        &format!(
            "csrf_token={}&content={}",
            urlencoding::encode(&csrf),
            urlencoding::encode(content)
        ),
    )
    .await
}

#[actix_web::test]
async fn config_save_noop_and_history_restore_use_the_effective_nested_layer() {
    let (mut app, effective, installed) = nested_config_fixture().await;

    let response = post_save(&mut app, r#"{"value":2}"#).await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        std::fs::read_to_string(&effective).unwrap(),
        r#"{"value":2}"#
    );
    assert_eq!(
        std::fs::read_to_string(&installed).unwrap(),
        r#"{"value":0}"#
    );
    let initial_history_len = app
        .app_state
        .config_mgmt
        .history
        .history(Path::new("user/mods/TestMod/config/settings.json"))
        .unwrap()
        .len();
    let after_save: i64 = app
        .db
        .lock()
        .conn()
        .query_row(
            "SELECT revision FROM headless_publication WHERE id = 1",
            [],
            |row| row.get(0),
        )
        .unwrap();

    let csrf = app
        .csrf_token_from("/quma/mods/1/config/settings.json")
        .await;
    let response = app
        .post_form(
            "/quma/mods/1/config/settings.json",
            &format!(
                "csrf_token={}&content=%7B%22value%22%3A2%7D",
                urlencoding::encode(&csrf)
            ),
        )
        .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let after_noop: i64 = app
        .db
        .lock()
        .conn()
        .query_row(
            "SELECT revision FROM headless_publication WHERE id = 1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(after_noop, after_save);
    assert_eq!(
        app.app_state
            .config_mgmt
            .history
            .history(Path::new("user/mods/TestMod/config/settings.json"))
            .unwrap()
            .len(),
        initial_history_len
    );
    assert_eq!(
        std::fs::read_to_string(&effective).unwrap(),
        r#"{"value":2}"#
    );

    let history_path = Path::new("user/mods/TestMod/config/settings.json");
    let history = app
        .app_state
        .config_mgmt
        .history
        .history(history_path)
        .unwrap();
    let original_rev = history.last().expect("initial snapshot exists").rev.clone();
    let csrf = app
        .csrf_token_from("/quma/mods/1/config/settings.json")
        .await;
    let response = app
        .post_form(
            "/quma/mods/1/config/settings.json/restore",
            &format!(
                "csrf_token={}&rev={}",
                urlencoding::encode(&csrf),
                urlencoding::encode(&original_rev)
            ),
        )
        .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        std::fs::read_to_string(&effective).unwrap(),
        r#"{"value":1}"#
    );
    assert_eq!(
        app.app_state
            .config_mgmt
            .history
            .history(history_path)
            .unwrap()[0]
            .author,
        "admin"
    );
    assert_eq!(
        std::fs::read_to_string(&installed).unwrap(),
        r#"{"value":0}"#
    );
}

#[actix_web::test]
async fn tracked_config_save_twice_and_restore_tracks_exact_publication_metadata() {
    let (mut app, effective, installed) = nested_config_fixture().await;
    let old_content = r#"{"value":1}"#;
    let second_content = r#"{"value":2}"#;
    let third_content = r#"{"value":3}"#;
    let file_path = app
        .dirs()
        .server_runtime_dir()
        .unwrap()
        .strip_prefix(&app.dirs().spt_server)
        .unwrap()
        .join("user/mods/TestMod/config/settings.json")
        .to_str()
        .unwrap()
        .to_owned();
    let old_hash = spt_quartermaster::spt::mods::compute_hash_public(old_content.as_bytes());
    app.db
        .lock()
        .insert_file(
            1,
            &file_path,
            Some(&old_hash),
            Some(old_content.len() as i64),
        )
        .unwrap();
    let first = post_save(&mut app, second_content).await;
    assert_eq!(first.status(), StatusCode::SEE_OTHER);
    assert_eq!(std::fs::read_to_string(&effective).unwrap(), second_content);
    assert_eq!(
        std::fs::read_to_string(&installed).unwrap(),
        r#"{"value":0}"#
    );
    let original_rev = app
        .app_state
        .config_mgmt
        .history
        .history(Path::new("user/mods/TestMod/config/settings.json"))
        .unwrap()
        .last()
        .expect("the initial state is captured in history")
        .rev
        .clone();

    for content in [third_content] {
        let response = post_save(&mut app, content).await;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(std::fs::read_to_string(&effective).unwrap(), content);
        assert_eq!(
            std::fs::read_to_string(&installed).unwrap(),
            r#"{"value":0}"#
        );
        let expected_hash = spt_quartermaster::spt::mods::compute_hash_public(content.as_bytes());
        let row: (Option<String>, Option<i64>) = app
            .db
            .lock()
            .conn()
            .query_row(
                "SELECT file_hash, file_size FROM installed_files WHERE mod_id = 1 AND file_path = ?1",
                [&file_path],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(row, (Some(expected_hash), Some(content.len() as i64)));
    }

    let history = app
        .app_state
        .config_mgmt
        .history
        .history(Path::new("user/mods/TestMod/config/settings.json"))
        .unwrap();
    assert_eq!(history.len(), 3);
    let csrf = app
        .csrf_token_from("/quma/mods/1/config/settings.json")
        .await;
    let restored = app
        .post_form(
            "/quma/mods/1/config/settings.json/restore",
            &format!(
                "csrf_token={}&rev={}",
                urlencoding::encode(&csrf),
                urlencoding::encode(&original_rev)
            ),
        )
        .await;
    assert_eq!(restored.status(), StatusCode::SEE_OTHER);
    assert_eq!(std::fs::read_to_string(&effective).unwrap(), old_content);
    assert_eq!(
        app.app_state
            .config_mgmt
            .history
            .history(Path::new("user/mods/TestMod/config/settings.json"))
            .unwrap()
            .len(),
        4
    );
    assert_eq!(
        std::fs::read_to_string(&installed).unwrap(),
        r#"{"value":0}"#
    );
    let restored_hash = spt_quartermaster::spt::mods::compute_hash_public(old_content.as_bytes());
    let restored_row: (Option<String>, Option<i64>) = app
        .db
        .lock()
        .conn()
        .query_row(
            "SELECT file_hash, file_size FROM installed_files WHERE mod_id = 1 AND file_path = ?1",
            [&file_path],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(
        restored_row,
        (Some(restored_hash.clone()), Some(old_content.len() as i64))
    );

    let receipts: Vec<(String, String)> = {
        let db = app.db.lock();
        let mut statement = db.conn().prepare(
            "SELECT metadata_before, metadata_after FROM headless_publication_intents WHERE phase = 'sealed' AND target_kind = 'source' ORDER BY rowid",
        ).unwrap();
        statement
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };
    assert_eq!(receipts.len(), 3);
    for (before, after) in receipts {
        let before: serde_json::Value = serde_json::from_str(&before).unwrap();
        let after: serde_json::Value = serde_json::from_str(&after).unwrap();
        let before_owner = &before["Present"];
        let after_owner = &after["Present"];
        let before_file = &before_owner["files"][0];
        let after_file = &after_owner["files"][0];
        assert_eq!(before_owner["id"], after_owner["id"]);
        assert_eq!(before_owner["name"], after_owner["name"]);
        assert_eq!(before_file["path"], file_path);
        assert_eq!(after_file["path"], file_path);
        assert_ne!(before_file["hash"], after_file["hash"]);
    }
    let state: (Option<String>, Option<String>) = app
        .db
        .lock()
        .conn()
        .query_row(
            "SELECT active_id, active_kind FROM headless_publication WHERE id = 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(state, (None, None));
}

#[actix_web::test]
async fn tracked_config_external_drift_is_refused_without_rebaselining() {
    let (mut app, effective, _) = nested_config_fixture().await;
    let old_content = r#"{"value":1}"#;
    let relative = app
        .dirs()
        .server_runtime_dir()
        .unwrap()
        .strip_prefix(&app.dirs().spt_server)
        .unwrap()
        .join("user/mods/TestMod/config/settings.json")
        .to_str()
        .unwrap()
        .to_owned();
    let old_hash = spt_quartermaster::spt::mods::compute_hash_public(old_content.as_bytes());
    app.db
        .lock()
        .insert_file(
            1,
            &relative,
            Some(&old_hash),
            Some(old_content.len() as i64),
        )
        .unwrap();
    std::fs::write(&effective, r#"{"value":8}"#).unwrap();
    let response = post_save(&mut app, r#"{"value":9}"#).await;
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        std::fs::read_to_string(&effective).unwrap(),
        r#"{"value":8}"#
    );
    let row: (Option<String>, Option<i64>) = app
        .db
        .lock()
        .conn()
        .query_row(
            "SELECT file_hash, file_size FROM installed_files WHERE mod_id = 1 AND file_path = ?1",
            [&relative],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(row, (Some(old_hash), Some(old_content.len() as i64)));
    let (active, intents): (Option<String>, i64) = app
        .db
        .lock()
        .conn()
        .query_row(
            "SELECT active_id, (SELECT COUNT(*) FROM headless_publication_intents WHERE phase <> 'sealed') FROM headless_publication WHERE id = 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(active, None);
    assert_eq!(intents, 0);
}

#[actix_web::test]
async fn tracked_config_sql_completion_failure_retains_dirty_publication() {
    let (mut app, effective, _) = nested_config_fixture().await;
    let old_content = r#"{"value":1}"#;
    let relative = app
        .dirs()
        .server_runtime_dir()
        .unwrap()
        .strip_prefix(&app.dirs().spt_server)
        .unwrap()
        .join("user/mods/TestMod/config/settings.json")
        .to_str()
        .unwrap()
        .to_owned();
    let old_hash = spt_quartermaster::spt::mods::compute_hash_public(old_content.as_bytes());
    app.db
        .lock()
        .insert_file(
            1,
            &relative,
            Some(&old_hash),
            Some(old_content.len() as i64),
        )
        .unwrap();
    app.db
        .lock()
        .conn()
        .execute_batch(
            "CREATE TRIGGER refuse_config_checksum_update
             BEFORE UPDATE OF file_hash, file_size ON installed_files
             BEGIN SELECT RAISE(ABORT, 'injected checksum update failure'); END;",
        )
        .unwrap();

    let response = post_save(&mut app, r#"{"value":2}"#).await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        std::fs::read_to_string(&effective).unwrap(),
        r#"{"value":2}"#
    );
    let row: (Option<String>, Option<i64>) = app
        .db
        .lock()
        .conn()
        .query_row(
            "SELECT file_hash, file_size FROM installed_files WHERE mod_id = 1 AND file_path = ?1",
            [&relative],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(row, (Some(old_hash), Some(old_content.len() as i64)));
    let (active, phase): (Option<String>, Option<String>) = app
        .db
        .lock()
        .conn()
        .query_row(
            "SELECT active_id, (SELECT phase FROM headless_publication_intents ORDER BY rowid DESC LIMIT 1) FROM headless_publication WHERE id = 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert!(active.is_some());
    assert_eq!(phase.as_deref(), Some("active"));
}

#[actix_web::test]
async fn config_save_publishes_to_the_canonical_legacy_layer() {
    if b1_review_with_disposable_podman(stringify!(
        config_save_publishes_to_the_canonical_legacy_layer
    )) {
        return;
    }
    let mut app = TestAppBuilder::new()
        .with_user("admin", "password", "admin")
        .with_mod(777, "TestMod", "1.0.0")
        .with_headless_service()
        .build()
        .await;
    let mut config = app.app_state.config_cloned();
    config.server_container = Some("stopped-server".to_owned());
    std::fs::write(
        &app.app_state.config_path,
        toml::to_string(&config).unwrap(),
    )
    .unwrap();
    *app.app_state.config.write() = config;
    let runtime = app.dirs().server_runtime_dir().unwrap();
    let target = runtime.join("user/mods/TestMod/config/settings.json");
    std::fs::create_dir_all(target.parent().unwrap()).unwrap();
    std::fs::write(&target, r#"{"value":1}"#).unwrap();

    let response = post_save(&mut app, r#"{"value":2}"#).await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(std::fs::read_to_string(target).unwrap(), r#"{"value":2}"#);
}

#[actix_web::test]
async fn config_save_updates_runtime_upper_before_lower_overlay() {
    let (mut app, overlay, installed) = nested_config_fixture().await;
    let dirs = app.dirs().clone();
    let relative = overlay
        .strip_prefix(dirs.mod_overlay())
        .unwrap()
        .to_path_buf();
    let runtime = dirs.runtime_upper().join(relative);
    std::fs::create_dir_all(runtime.parent().unwrap()).unwrap();
    std::fs::write(&runtime, r#"{"value":5}"#).unwrap();

    let response = post_save(&mut app, r#"{"value":6}"#).await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(std::fs::read_to_string(&runtime).unwrap(), r#"{"value":6}"#);
    assert_eq!(std::fs::read_to_string(&overlay).unwrap(), r#"{"value":1}"#);
    assert_eq!(
        std::fs::read_to_string(&installed).unwrap(),
        r#"{"value":0}"#
    );
}

#[actix_web::test]
async fn config_save_history_failure_keeps_dirty_fence_and_refuses_followup_writes() {
    let (mut app, effective, _) = nested_config_fixture().await;
    let history_path = Path::new("user/mods/TestMod/config/settings.json");
    app.app_state
        .config_mgmt
        .history
        .snapshot(history_path, r#"{"value":1}"#, "admin", "fixture baseline")
        .unwrap();
    let index_lock = app.dirs().config_history_dir().join(".git/index.lock");
    std::fs::write(index_lock, b"hold git index").unwrap();

    let response = post_save(&mut app, r#"{"value":3}"#).await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        std::fs::read_to_string(&effective).unwrap(),
        r#"{"value":3}"#
    );
    let (active, fence): (Option<String>, Option<String>) = app
        .db
        .lock()
        .conn()
        .query_row(
            "SELECT active_id, boot_fence FROM headless_publication WHERE id = 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert!(active.is_some(), "failed writer must remain dirty");
    assert_eq!(fence.as_deref(), Some(r#""Stopped""#));

    let publication_root = app.dirs().root.join("headless-policy/publication");
    let before_refusal_entries = std::fs::read_dir(&publication_root)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect::<Vec<_>>();
    let refused = post_save(&mut app, r#"{"value":4}"#).await;
    assert_eq!(refused.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        std::fs::read_to_string(&effective).unwrap(),
        r#"{"value":3}"#
    );
    let active_after_refusal: Option<String> = app
        .db
        .lock()
        .conn()
        .query_row(
            "SELECT active_id FROM headless_publication WHERE id = 1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(active_after_refusal, active);
    let after_refusal_entries = std::fs::read_dir(&publication_root)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect::<Vec<_>>();
    assert_eq!(after_refusal_entries, before_refusal_entries);
}

#[actix_web::test]
async fn invalid_config_save_is_rejected_without_publication_or_file_changes() {
    let (mut app, effective, installed) = nested_config_fixture().await;
    let publication_root = app.dirs().root.join("headless-policy/publication");
    let before_entries = std::fs::read_dir(&publication_root).ok().map(|entries| {
        entries
            .map(|entry| entry.unwrap().file_name())
            .collect::<Vec<_>>()
    });
    let before_state: (i64, Option<String>) = app
        .db
        .lock()
        .conn()
        .query_row(
            "SELECT revision, active_id FROM headless_publication WHERE id = 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    let before_history_len = app
        .app_state
        .config_mgmt
        .history
        .history(Path::new("user/mods/TestMod/config/settings.json"))
        .unwrap()
        .len();

    let response = post_save(&mut app, "{ invalid json").await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        std::fs::read_to_string(&effective).unwrap(),
        r#"{"value":1}"#
    );
    assert_eq!(
        std::fs::read_to_string(&installed).unwrap(),
        r#"{"value":0}"#
    );
    assert_eq!(
        app.db
            .lock()
            .conn()
            .query_row(
                "SELECT revision, active_id FROM headless_publication WHERE id = 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap(),
        before_state
    );
    assert_eq!(
        app.app_state
            .config_mgmt
            .history
            .history(Path::new("user/mods/TestMod/config/settings.json"))
            .unwrap()
            .len(),
        before_history_len
    );
    let after_entries = std::fs::read_dir(&publication_root).ok().map(|entries| {
        entries
            .map(|entry| entry.unwrap().file_name())
            .collect::<Vec<_>>()
    });
    assert_eq!(after_entries, before_entries);
}

#[actix_web::test]
async fn config_save_refuses_conflicting_installed_file_claims() {
    let (mut app, effective, installed) = nested_config_fixture().await;
    let conflicting_owner = app
        .db
        .lock()
        .insert_mod(None, None, "OtherMod", None, "1.0.0", "local", None, None)
        .unwrap();
    let relative = app
        .dirs()
        .server_runtime_dir()
        .unwrap()
        .strip_prefix(&app.dirs().spt_server)
        .unwrap()
        .join("user/mods/TestMod/config/settings.json")
        .to_str()
        .unwrap()
        .to_owned();
    app.db
        .lock()
        .insert_file(conflicting_owner, &relative, None, None)
        .unwrap();
    let before_revision: i64 = app
        .db
        .lock()
        .conn()
        .query_row(
            "SELECT revision FROM headless_publication WHERE id = 1",
            [],
            |row| row.get(0),
        )
        .unwrap();

    let response = post_save(&mut app, r#"{"value":9}"#).await;
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        std::fs::read_to_string(&effective).unwrap(),
        r#"{"value":1}"#
    );
    assert_eq!(
        std::fs::read_to_string(&installed).unwrap(),
        r#"{"value":0}"#
    );
    let (revision, active): (i64, Option<String>) = app
        .db
        .lock()
        .conn()
        .query_row(
            "SELECT revision, active_id FROM headless_publication WHERE id = 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(revision, before_revision);
    assert_eq!(active, None);
}

#[actix_web::test]
async fn config_save_rejects_hardlinked_payload_before_opening_it() {
    let (mut app, effective, _) = nested_config_fixture().await;
    std::fs::remove_file(&effective).unwrap();
    let inert = app.dirs().root.join("inert-linked-config-fixture");
    std::fs::write(&inert, b"synthetic only").unwrap();
    std::fs::hard_link(&inert, &effective).unwrap();
    let before = std::fs::symlink_metadata(&effective).unwrap();

    app.login_as("admin", "password").await;
    let csrf = app.csrf_token_from("/quma/").await;
    let response = app
        .post_form(
            "/quma/mods/1/config/settings.json",
            &format!(
                "csrf_token={}&content=%7B%22value%22%3A9%7D",
                urlencoding::encode(&csrf)
            ),
        )
        .await;
    assert_eq!(
        response.status(),
        actix_web::http::StatusCode::UNPROCESSABLE_ENTITY
    );
    let after = std::fs::symlink_metadata(&effective).unwrap();
    use std::os::unix::fs::MetadataExt;
    assert_eq!(before.ino(), after.ino());
    assert_eq!(after.nlink(), 2);
    assert_eq!(std::fs::read(&inert).unwrap(), b"synthetic only");
    assert_eq!(std::fs::read(&effective).unwrap(), b"synthetic only");
    let active: Option<String> = app
        .db
        .lock()
        .conn()
        .query_row(
            "SELECT active_id FROM headless_publication WHERE id = 1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(active, None);
}

#[actix_web::test]
async fn config_save_refuses_a_symlink_shadow_without_changing_either_layer() {
    let (mut app, effective, installed) = nested_config_fixture().await;
    std::fs::remove_file(&effective).unwrap();
    std::os::unix::fs::symlink(&installed, &effective).unwrap();

    app.login_as("admin", "password").await;
    let csrf = app.csrf_token_from("/quma/").await;
    let response = app
        .post_form(
            "/quma/mods/1/config/settings.json",
            &format!(
                "csrf_token={}&content=%7B%22value%22%3A4%7D",
                urlencoding::encode(&csrf)
            ),
        )
        .await;
    assert!(!response.status().is_redirection());
    assert!(std::fs::symlink_metadata(&effective)
        .unwrap()
        .file_type()
        .is_symlink());
    assert_eq!(
        std::fs::read_to_string(&installed).unwrap(),
        r#"{"value":0}"#
    );
}

const B1_REVIEW_CONFIG: &str = "/quma/mods/1/config/settings.json";
const B1_REVIEW_RESTORE: &str = "/quma/mods/1/config/settings.json/restore";
const B1_REVIEW_HISTORY: &str = "/quma/mods/1/config/settings.json/history";

// Like the existing headless-settings fixture, isolate DOCKER_HOST in a child
// process so parallel tests never change each other's runtime connection.
fn b1_review_with_disposable_podman(test_name: &str) -> bool {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    if std::env::var("QUMA_B1_REVIEW_CONFIG_CHILD").ok().as_deref() == Some(test_name) {
        return false;
    }
    let tmp = tempfile::tempdir().unwrap();
    let socket = tmp.path().join("podman.sock");
    let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    listener.set_nonblocking(true).unwrap();
    let done = Arc::new(AtomicBool::new(false));
    let stop = done.clone();
    let requests = Arc::new(Mutex::new(Vec::<String>::new()));
    let recorded = requests.clone();
    let server = std::thread::spawn(move || {
        while !stop.load(Ordering::SeqCst) {
            let (mut stream, _) = match listener.accept() {
                Ok(connection) => connection,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(std::time::Duration::from_millis(2));
                    continue;
                }
                Err(error) => panic!("disposable config socket: {error}"),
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
            let request = String::from_utf8(bytes).unwrap();
            let line = request.lines().next().unwrap_or("").to_owned();
            recorded.lock().unwrap().push(line.clone());
            let (status, body) = if line.starts_with("GET ") {
                if line.contains("/containers/running-server/json ") {
                    (
                        "200 OK",
                        r#"{"Id":"config-fixture","Name":"/running-server","State":{"Status":"running","Running":true}}"#,
                    )
                } else if line.contains("/containers/stopped-server/json ") {
                    (
                        "200 OK",
                        r#"{"Id":"config-fixture","Name":"/stopped-server","State":{"Status":"exited","Running":false}}"#,
                    )
                } else if line.contains("/containers/unknown-state/json ") {
                    ("200 OK", r#"{"Id":"config-fixture","State":{}}"#)
                } else if line.contains("/containers/inconsistent-stopped/json ") {
                    (
                        "200 OK",
                        r#"{"Id":"config-fixture","State":{"Status":"exited","Running":true}}"#,
                    )
                } else {
                    (
                        "500 Internal Server Error",
                        r#"{"message":"injected config inspection failure"}"#,
                    )
                }
            } else {
                (
                    "500 Internal Server Error",
                    r#"{"message":"config edits must not change server lifecycle"}"#,
                )
            };
            write!(stream, "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
        }
    });
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test_name, "--nocapture"])
        .env("QUMA_B1_REVIEW_CONFIG_CHILD", test_name)
        .env("DOCKER_HOST", format!("unix://{}", socket.display()))
        .env("XDG_RUNTIME_DIR", tmp.path())
        .output()
        .unwrap();
    done.store(true, Ordering::SeqCst);
    server.join().unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let requests = requests.lock().unwrap();
    assert!(
        !requests.is_empty(),
        "fixture must observe real server inspection"
    );
    assert!(
        requests
            .iter()
            .all(|line| line.starts_with("GET ") && line.contains("/json ")),
        "config routes must not start, stop or mutate containers: {requests:?}"
    );
    true
}

fn b1_review_config_paths(app: &TestApp) -> (PathBuf, PathBuf) {
    let dirs = app.dirs();
    let relative = dirs
        .server_runtime_dir()
        .unwrap()
        .strip_prefix(&dirs.spt_server)
        .unwrap()
        .join("user/mods/TestMod/config/settings.json");
    (
        dirs.mod_overlay().join(&relative),
        dirs.spt_server.join(relative),
    )
}

async fn b1_review_config_fixture(b1: bool, server: &str) -> (TestApp, String) {
    let app = TestAppBuilder::new()
        .with_nested_layout()
        .with_user("admin", "password", "admin")
        .with_user("player", "password", "player")
        .with_mod(777, "TestMod", "1.0.0")
        .with_headless_service()
        .build()
        .await;
    let mut config = app.app_state.config_cloned();
    config.server_container = Some(server.to_owned());
    config.headless = Some(spt_quartermaster::config::HeadlessConfig {
        immutable_generations: b1,
        ..Default::default()
    });
    std::fs::write(
        &app.app_state.config_path,
        toml::to_string(&config).unwrap(),
    )
    .unwrap();
    *app.app_state.config.write() = config;
    let (effective, installed) = b1_review_config_paths(&app);
    std::fs::create_dir_all(app.dirs().spt_runtime()).unwrap();
    std::fs::create_dir_all(effective.parent().unwrap()).unwrap();
    std::fs::create_dir_all(installed.parent().unwrap()).unwrap();
    std::fs::write(&effective, r#"{"value":1}"#).unwrap();
    std::fs::write(&installed, r#"{"value":0}"#).unwrap();
    let relative = installed.strip_prefix(&app.dirs().spt_server).unwrap();
    let hash = spt_quartermaster::spt::mods::compute_hash_public(br#"{"value":1}"#);
    app.db
        .lock()
        .insert_file(1, relative.to_str().unwrap(), Some(&hash), Some(11))
        .unwrap();
    let history = &app.app_state.config_mgmt.history;
    let path = Path::new("user/mods/TestMod/config/settings.json");
    history
        .snapshot(path, r#"{"value":0}"#, "admin", "fixture original")
        .unwrap();
    let rev = history.history(path).unwrap()[0].rev.clone();
    history
        .snapshot(path, r#"{"value":1}"#, "admin", "fixture current")
        .unwrap();
    (app, rev)
}

#[derive(Debug, PartialEq, Eq)]
struct B1ReviewConfigSnapshot {
    effective: Vec<u8>,
    installed: Vec<u8>,
    runtime_upper: Option<Vec<u8>>,
    history_worktree: Vec<u8>,
    history: Vec<String>,
    tracked: (Option<String>, Option<i64>),
    publication: (i64, Option<String>, Option<String>, Option<String>, i64),
    receipts: Option<Vec<std::ffi::OsString>>,
}

fn b1_review_config_snapshot(app: &TestApp) -> B1ReviewConfigSnapshot {
    let (effective, installed) = b1_review_config_paths(app);
    let relative = installed.strip_prefix(&app.dirs().spt_server).unwrap();
    let runtime_upper = app.dirs().runtime_upper().join(relative);
    let history = app
        .app_state
        .config_mgmt
        .history
        .history(Path::new("user/mods/TestMod/config/settings.json"))
        .unwrap()
        .into_iter()
        .map(|entry| entry.rev)
        .collect();
    let db = app.db.lock();
    let tracked = db
        .conn()
        .query_row(
            "SELECT file_hash, file_size FROM installed_files WHERE mod_id = 1 AND file_path = ?1",
            [relative.to_str().unwrap()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    let publication = db
        .conn()
        .query_row(
            "SELECT revision, active_id, active_kind, boot_fence,
         (SELECT COUNT(*) FROM headless_publication_intents)
         FROM headless_publication WHERE id = 1",
            [],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )
        .unwrap();
    let receipt_root = app.dirs().root.join("headless-policy/publication");
    let receipts = if receipt_root.exists() {
        let mut entries = std::fs::read_dir(receipt_root)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<Vec<_>>();
        entries.sort();
        Some(entries)
    } else {
        None
    };
    B1ReviewConfigSnapshot {
        effective: std::fs::read(effective).unwrap(),
        installed: std::fs::read(installed).unwrap(),
        runtime_upper: runtime_upper
            .exists()
            .then(|| std::fs::read(runtime_upper).unwrap()),
        history_worktree: std::fs::read(
            app.dirs()
                .config_history_dir()
                .join("user/mods/TestMod/config/settings.json"),
        )
        .unwrap(),
        history,
        tracked,
        publication,
        receipts,
    }
}

async fn b1_review_post_config(
    app: &mut TestApp,
    restore: bool,
    csrf: &str,
    rev: &str,
) -> actix_web::dev::ServiceResponse {
    let (route, field, value) = if restore {
        (B1_REVIEW_RESTORE, "rev", rev)
    } else {
        (B1_REVIEW_CONFIG, "content", r#"{"value":9}"#)
    };
    app.post_form(
        route,
        &format!(
            "csrf_token={}&{field}={}",
            urlencoding::encode(csrf),
            urlencoding::encode(value)
        ),
    )
    .await
}

async fn b1_review_running_mutation(b1: bool, restore: bool) {
    let (mut app, rev) = b1_review_config_fixture(b1, "running-server").await;
    app.login_as("admin", "password").await;
    let csrf = app.csrf_token_from(B1_REVIEW_CONFIG).await;
    let before = b1_review_config_snapshot(&app);
    let response = b1_review_post_config(&mut app, restore, &csrf, &rev).await;
    let status = response.status();
    let body = String::from_utf8(actix_web::test::read_body(response).await.to_vec()).unwrap();
    assert_eq!(
        b1_review_config_snapshot(&app),
        before,
        "running refusal must not mutate config or publication"
    );
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "B1={b1}, restore={restore}: {body}"
    );
    let body = body.to_lowercase();
    assert!(
        body.contains("stop") && body.contains("server"),
        "conflict must tell the operator to stop the server: {body}"
    );
}

// Check the returned HTML controls, not template source. A removed action or a
// disabled submit button is safe; an aria-disabled label alone is not.
fn b1_review_enabled_config_submits(html: &str, action: &str) -> usize {
    let action = format!("action=\"{action}\"");
    html.split("<form")
        .skip(1)
        .filter_map(|form| form.split_once("</form>"))
        .filter(|(form, _)| form.split('>').next().unwrap().contains(&action))
        .map(|(form, _)| {
            form.split("<button")
                .skip(1)
                .filter(|button| {
                    let tag = button.split('>').next().unwrap();
                    !tag.split_ascii_whitespace()
                        .any(|attr| attr == "disabled" || attr.starts_with("disabled="))
                })
                .count()
        })
        .sum()
}

async fn b1_review_running_ui(b1: bool, page: &str) {
    let (mut app, rev) = b1_review_config_fixture(b1, "running-server").await;
    app.login_as("admin", "password").await;
    let route = match page {
        "editor" => B1_REVIEW_CONFIG.to_owned(),
        "history" => B1_REVIEW_HISTORY.to_owned(),
        "revision" => format!("{B1_REVIEW_HISTORY}/view?rev={rev}"),
        _ => unreachable!(),
    };
    let action = if page == "editor" {
        B1_REVIEW_CONFIG
    } else {
        B1_REVIEW_RESTORE
    };
    let before = b1_review_config_snapshot(&app);
    let response = app.get(&route).await;
    assert_eq!(response.status(), StatusCode::OK);
    let html = String::from_utf8(actix_web::test::read_body(response).await.to_vec()).unwrap();
    assert_eq!(b1_review_config_snapshot(&app), before);
    assert_eq!(
        b1_review_enabled_config_submits(&html, action),
        0,
        "B1={b1}: running {page} must not offer a usable mutation"
    );
    let text = html.to_lowercase();
    assert!(
        text.contains("stop") && text.contains("server"),
        "running {page} must explain how to enable the action"
    );
}

async fn b1_review_stopped_success(b1: bool) {
    let (mut app, rev) = b1_review_config_fixture(b1, "stopped-server").await;
    app.login_as("admin", "password").await;
    for (route, action) in [
        (B1_REVIEW_CONFIG.to_owned(), B1_REVIEW_CONFIG),
        (B1_REVIEW_HISTORY.to_owned(), B1_REVIEW_RESTORE),
        (
            format!("{B1_REVIEW_HISTORY}/view?rev={rev}"),
            B1_REVIEW_RESTORE,
        ),
    ] {
        let response = app.get(&route).await;
        assert_eq!(response.status(), StatusCode::OK);
        let html = String::from_utf8(actix_web::test::read_body(response).await.to_vec()).unwrap();
        assert!(
            b1_review_enabled_config_submits(&html, action) > 0,
            "stopped editor/history must retain the permitted action"
        );
    }
    let csrf = app.csrf_token_from(B1_REVIEW_CONFIG).await;
    let before = b1_review_config_snapshot(&app);
    for (restore, expected, history_len, intent_count) in [
        (false, br#"{"value":9}"#.as_slice(), 3, 1),
        (true, br#"{"value":0}"#.as_slice(), 4, 2),
    ] {
        let response = b1_review_post_config(&mut app, restore, &csrf, &rev).await;
        assert_eq!(
            response.status(),
            StatusCode::SEE_OTHER,
            "B1={b1}, restore={restore}"
        );
        assert_eq!(
            response.headers().get("location").unwrap(),
            B1_REVIEW_CONFIG
        );
        let after = b1_review_config_snapshot(&app);
        assert_eq!(after.effective, expected);
        assert_eq!(after.installed, br#"{"value":0}"#);
        assert_eq!(after.runtime_upper, None);
        assert_eq!(after.history.len(), history_len);
        assert_eq!(
            after.tracked,
            (
                Some(spt_quartermaster::spt::mods::compute_hash_public(expected)),
                Some(11)
            )
        );
        assert!(after.publication.0 > before.publication.0);
        assert_eq!(after.publication.1, None);
        assert_eq!(after.publication.2, None);
        assert_eq!(after.publication.3.as_deref(), Some(r#""Stopped""#));
        assert_eq!(after.publication.4, intent_count);
    }
}

async fn b1_review_auth_csrf(b1: bool) {
    let (mut app, rev) = b1_review_config_fixture(b1, "running-server").await;
    let before = b1_review_config_snapshot(&app);
    for restore in [false, true] {
        let response = b1_review_post_config(&mut app, restore, "invalid", &rev).await;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert!(response
            .headers()
            .get("location")
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("/quma/login"));
        assert_eq!(b1_review_config_snapshot(&app), before);
    }
    app.login_as("player", "password").await;
    let csrf = app.csrf_token_from("/quma/").await;
    for restore in [false, true] {
        let response = b1_review_post_config(&mut app, restore, &csrf, &rev).await;
        assert_eq!(
            response.status(),
            StatusCode::FORBIDDEN,
            "valid-CSRF player must lack config edit permission"
        );
        assert_eq!(b1_review_config_snapshot(&app), before);
    }
    app.login_as("admin", "password").await;
    let _csrf = app.csrf_token_from(B1_REVIEW_CONFIG).await;
    for restore in [false, true] {
        let response = b1_review_post_config(&mut app, restore, "invalid", &rev).await;
        assert_eq!(
            response.status(),
            StatusCode::FORBIDDEN,
            "running conflict must not bypass CSRF"
        );
        assert_eq!(b1_review_config_snapshot(&app), before);
    }
}

async fn b1_review_unknown_stop_state(b1: bool) {
    for server in ["unknown-state", "inspection-error", "inconsistent-stopped"] {
        let (mut app, rev) = b1_review_config_fixture(b1, server).await;
        app.login_as("admin", "password").await;
        let csrf = app.csrf_token_from(B1_REVIEW_CONFIG).await;
        let before = b1_review_config_snapshot(&app);
        for restore in [false, true] {
            let response = b1_review_post_config(&mut app, restore, &csrf, &rev).await;
            assert!(
                response.status().is_client_error() || response.status().is_server_error(),
                "{server} is not stopped proof"
            );
            assert_eq!(b1_review_config_snapshot(&app), before);
        }
    }
}

macro_rules! b1_review_config_case {
    ($name:ident, $b1:expr, $case:ident $(, $arg:expr)*) => {
        #[actix_web::test]
        async fn $name() {
            if b1_review_with_disposable_podman(stringify!($name)) {
                return;
            }
            $case($b1 $(, $arg)*).await;
        }
    };
}

b1_review_config_case!(
    b1_review_native_running_save_conflict_no_mutation,
    false,
    b1_review_running_mutation,
    false
);
b1_review_config_case!(
    b1_review_generation_running_save_conflict_no_mutation,
    true,
    b1_review_running_mutation,
    false
);
b1_review_config_case!(
    b1_review_native_running_restore_conflict_no_mutation,
    false,
    b1_review_running_mutation,
    true
);
b1_review_config_case!(
    b1_review_generation_running_restore_conflict_no_mutation,
    true,
    b1_review_running_mutation,
    true
);
b1_review_config_case!(
    b1_review_native_running_editor_disables_save,
    false,
    b1_review_running_ui,
    "editor"
);
b1_review_config_case!(
    b1_review_generation_running_editor_disables_save,
    true,
    b1_review_running_ui,
    "editor"
);
b1_review_config_case!(
    b1_review_native_running_history_disables_restore,
    false,
    b1_review_running_ui,
    "history"
);
b1_review_config_case!(
    b1_review_generation_running_history_disables_restore,
    true,
    b1_review_running_ui,
    "history"
);
b1_review_config_case!(
    b1_review_native_running_revision_disables_restore,
    false,
    b1_review_running_ui,
    "revision"
);
b1_review_config_case!(
    b1_review_generation_running_revision_disables_restore,
    true,
    b1_review_running_ui,
    "revision"
);
b1_review_config_case!(
    b1_review_native_stopped_save_restore_succeed,
    false,
    b1_review_stopped_success
);
b1_review_config_case!(
    b1_review_generation_stopped_save_restore_succeed,
    true,
    b1_review_stopped_success
);
b1_review_config_case!(
    b1_review_native_config_auth_csrf_preserved,
    false,
    b1_review_auth_csrf
);
b1_review_config_case!(
    b1_review_generation_config_auth_csrf_preserved,
    true,
    b1_review_auth_csrf
);
b1_review_config_case!(
    b1_review_native_unknown_stop_state_refuses_mutation,
    false,
    b1_review_unknown_stop_state
);
b1_review_config_case!(
    b1_review_generation_unknown_stop_state_refuses_mutation,
    true,
    b1_review_unknown_stop_state
);

async fn b1_review_unmanaged_fixture(layered: bool, port: u16) -> (TestApp, String) {
    let builder = TestAppBuilder::new()
        .with_user("admin", "password", "admin")
        .with_mod(777, "TestMod", "1.0.0");
    let app = if layered {
        builder.with_nested_layout().build().await
    } else {
        builder.build().await
    };
    let mut app = app;
    assert_eq!(
        app.dirs().is_legacy(),
        !layered,
        "fixture must distinguish flat from layered data layout"
    );
    let runtime = app.dirs().server_runtime_dir().unwrap();
    let relative = runtime
        .strip_prefix(&app.dirs().spt_server)
        .unwrap()
        .join("user/mods/TestMod/config/settings.json");
    let effective_root = if layered {
        app.dirs().mod_overlay()
    } else {
        app.dirs().spt_server.clone()
    };
    let target = effective_root.join(&relative);
    std::fs::create_dir_all(target.parent().unwrap()).unwrap();
    std::fs::write(&target, r#"{"value":1}"#).unwrap();
    if layered {
        std::fs::create_dir_all(app.dirs().spt_runtime()).unwrap();
        let installed = app.dirs().spt_server.join(&relative);
        std::fs::create_dir_all(installed.parent().unwrap()).unwrap();
        std::fs::write(installed, r#"{"value":0}"#).unwrap();
    }

    let mut config = app.app_state.config_cloned();
    config.server_container = None;
    config.server_host = Some("127.0.0.1".to_owned());
    config.server_port = Some(port);
    std::fs::write(
        &app.app_state.config_path,
        toml::to_string(&config).unwrap(),
    )
    .unwrap();
    *app.app_state.config.write() = config;

    let hash = spt_quartermaster::spt::mods::compute_hash_public(br#"{"value":1}"#);
    app.db
        .lock()
        .insert_file(1, relative.to_str().unwrap(), Some(&hash), Some(11))
        .unwrap();
    let history_path = Path::new("user/mods/TestMod/config/settings.json");
    app.app_state
        .config_mgmt
        .history
        .snapshot(history_path, r#"{"value":0}"#, "admin", "fixture original")
        .unwrap();
    let rev = app
        .app_state
        .config_mgmt
        .history
        .history(history_path)
        .unwrap()[0]
        .rev
        .clone();
    app.app_state
        .config_mgmt
        .history
        .snapshot(history_path, r#"{"value":1}"#, "admin", "fixture current")
        .unwrap();
    (app, rev)
}

struct B1ReviewUnmanagedProbe {
    port: u16,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl B1ReviewUnmanagedProbe {
    fn start(silent: bool) -> Self {
        use std::sync::atomic::{AtomicBool, Ordering};
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let thread_stop = stop.clone();
        let thread = std::thread::spawn(move || {
            let mut silent_streams = Vec::new();
            while !thread_stop.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) if silent => silent_streams.push(stream),
                    Ok((mut stream, _)) => {
                        // SPT uses HTTPS. Invalid TLS bytes force a local HTTP
                        // failure without providing a successful ping response.
                        use std::io::Write;
                        let _ = stream.write_all(b"not a TLS or HTTP response");
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(std::time::Duration::from_millis(2));
                    }
                    Err(error) => panic!("local unmanaged probe fixture: {error}"),
                }
            }
        });
        Self {
            port,
            stop,
            thread: Some(thread),
        }
    }
}

impl Drop for B1ReviewUnmanagedProbe {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            thread.join().unwrap();
        }
    }
}

async fn b1_review_unmanaged_failure_refuses_every_mutation(layered: bool, silent: bool) {
    let probe = B1ReviewUnmanagedProbe::start(silent);
    let (mut app, rev) = b1_review_unmanaged_fixture(layered, probe.port).await;
    app.login_as("admin", "password").await;
    let before = b1_review_config_snapshot(&app);
    let editor = app.get(B1_REVIEW_CONFIG).await;
    assert_eq!(editor.status(), StatusCode::OK);
    let editor_html = String::from_utf8(actix_web::test::read_body(editor).await.to_vec()).unwrap();
    assert_eq!(b1_review_config_snapshot(&app), before);
    assert_eq!(
        b1_review_enabled_config_submits(&editor_html, B1_REVIEW_CONFIG),
        0
    );
    let csrf = common::extract_csrf_token(&editor_html).expect("editor must include CSRF token");

    let history = app.get(B1_REVIEW_HISTORY).await;
    assert_eq!(history.status(), StatusCode::OK);
    let history_html =
        String::from_utf8(actix_web::test::read_body(history).await.to_vec()).unwrap();
    assert_eq!(
        b1_review_enabled_config_submits(&history_html, B1_REVIEW_RESTORE),
        0
    );
    assert_eq!(b1_review_config_snapshot(&app), before);
    let revision = app
        .get(&format!("{B1_REVIEW_HISTORY}/view?rev={rev}"))
        .await;
    assert_eq!(revision.status(), StatusCode::OK);
    let revision_html =
        String::from_utf8(actix_web::test::read_body(revision).await.to_vec()).unwrap();
    assert_eq!(
        b1_review_enabled_config_submits(&revision_html, B1_REVIEW_RESTORE),
        0
    );
    assert_eq!(b1_review_config_snapshot(&app), before);

    for restore in [false, true] {
        let response = b1_review_post_config(&mut app, restore, &csrf, &rev).await;
        assert_eq!(
            response.status(),
            StatusCode::CONFLICT,
            "silent={silent}, restore={restore}"
        );
        assert_eq!(
            b1_review_config_snapshot(&app),
            before,
            "silent={silent}, restore={restore}"
        );
    }
}

#[actix_web::test]
async fn b1_review_unmanaged_layered_confirmed_loopback_refusal_allows_mutations() {
    // A closed loopback port is a positive control: unlike an HTTP/TLS failure,
    // only an explicit refused connection may authorize unmanaged edits.
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let (mut app, rev) = b1_review_unmanaged_fixture(true, port).await;
    assert!(!app.dirs().is_legacy());
    assert!(!app.dirs().spt_overlay().is_mounted().unwrap());
    app.login_as("admin", "password").await;
    for (route, action) in [
        (B1_REVIEW_CONFIG.to_owned(), B1_REVIEW_CONFIG),
        (B1_REVIEW_HISTORY.to_owned(), B1_REVIEW_RESTORE),
        (
            format!("{B1_REVIEW_HISTORY}/view?rev={rev}"),
            B1_REVIEW_RESTORE,
        ),
    ] {
        let response = app.get(&route).await;
        assert_eq!(response.status(), StatusCode::OK);
        let html = String::from_utf8(actix_web::test::read_body(response).await.to_vec()).unwrap();
        assert!(b1_review_enabled_config_submits(&html, action) > 0);
    }
    let csrf = app.csrf_token_from(B1_REVIEW_CONFIG).await;
    for (restore, expected) in [
        (false, br#"{"value":9}"#.as_slice()),
        (true, br#"{"value":0}"#.as_slice()),
    ] {
        let response = b1_review_post_config(&mut app, restore, &csrf, &rev).await;
        assert_eq!(
            response.status(),
            StatusCode::SEE_OTHER,
            "restore={restore}"
        );
        assert_eq!(b1_review_config_snapshot(&app).effective, expected);
    }
}

#[actix_web::test]
async fn b1_review_unmanaged_flat_refused_loopback_is_refused_in_ui_and_post() {
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let (mut app, rev) = b1_review_unmanaged_fixture(false, port).await;
    assert!(app.dirs().is_legacy());
    app.login_as("admin", "password").await;
    let before = b1_review_config_snapshot(&app);
    let csrf = app.csrf_token_from(B1_REVIEW_CONFIG).await;
    for (route, action) in [
        (B1_REVIEW_CONFIG.to_owned(), B1_REVIEW_CONFIG),
        (B1_REVIEW_HISTORY.to_owned(), B1_REVIEW_RESTORE),
        (
            format!("{B1_REVIEW_HISTORY}/view?rev={rev}"),
            B1_REVIEW_RESTORE,
        ),
    ] {
        let response = app.get(&route).await;
        assert_eq!(response.status(), StatusCode::OK);
        let html = String::from_utf8(actix_web::test::read_body(response).await.to_vec()).unwrap();
        assert_eq!(b1_review_enabled_config_submits(&html, action), 0);
        assert_eq!(b1_review_config_snapshot(&app), before);
    }
    for restore in [false, true] {
        let response = b1_review_post_config(&mut app, restore, &csrf, &rev).await;
        assert_eq!(response.status(), StatusCode::CONFLICT, "restore={restore}");
        assert_eq!(b1_review_config_snapshot(&app), before);
    }
}

#[actix_web::test]
async fn b1_review_unmanaged_layered_invalid_loopback_response_refuses_mutations() {
    b1_review_unmanaged_failure_refuses_every_mutation(true, false).await;
}

#[actix_web::test]
async fn b1_review_unmanaged_layered_silent_loopback_listener_refuses_mutations() {
    b1_review_unmanaged_failure_refuses_every_mutation(true, true).await;
}
