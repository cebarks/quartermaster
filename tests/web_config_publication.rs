mod common;

use actix_web::http::StatusCode;
use common::{TestApp, TestAppBuilder};
use std::path::{Path, PathBuf};

async fn nested_config_fixture() -> (TestApp, PathBuf, PathBuf) {
    let app = TestAppBuilder::new()
        .with_nested_layout()
        .with_user("admin", "password", "admin")
        .with_mod(777, "TestMod", "1.0.0")
        .build()
        .await;
    let dirs = app.dirs().clone();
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
    let mut app = TestAppBuilder::new()
        .with_user("admin", "password", "admin")
        .with_mod(777, "TestMod", "1.0.0")
        .build()
        .await;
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
