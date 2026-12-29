mod common;

use actix_web::http::StatusCode;
use common::TestAppBuilder;

#[actix_web::test]
async fn clean_exclusion_only_group_save_advances_source_revision() {
    let mut app = TestAppBuilder::new()
        .with_user("admin", "password", "admin")
        .with_mod(123, "ClientMod", "1.0.0")
        .build()
        .await;
    app.login_as("admin", "password").await;
    let mod_id = app.db.lock().get_mod_by_forge_id(123).unwrap().unwrap().id;
    app.db
        .lock()
        .insert_file(mod_id, "BepInEx/plugins/ClientMod.dll", None, Some(1))
        .unwrap();
    let csrf = app.csrf_token_from("/quma/mods").await;
    let before = app
        .db
        .lock()
        .conn()
        .query_row(
            "SELECT revision FROM headless_publication WHERE id = 1",
            [],
            |row| row.get::<_, i64>(0),
        )
        .unwrap();
    let request = serde_json::json!({
        "csrf_token": csrf,
        "groups": [{
            "name": "Excluded",
            "slug": "excluded",
            "tier": "required",
            "exclude_headless": true,
            "members": [mod_id]
        }]
    });

    let response = app.post_json("/quma/mods/groups", &request).await;

    assert!(response.status().is_success(), "{}", response.status());
    let after = app
        .db
        .lock()
        .conn()
        .query_row(
            "SELECT revision FROM headless_publication WHERE id = 1",
            [],
            |row| row.get::<_, i64>(0),
        )
        .unwrap();
    assert!(after > before);
    let group = app.db.lock().list_groups().unwrap().remove(0);
    assert!(group.exclude_headless);
    assert_eq!(
        app.db.lock().get_mod(mod_id).unwrap().unwrap().group_id,
        Some(group.id)
    );
}

#[actix_web::test]
async fn busy_transition_refuses_group_save_without_mutation() {
    let mut app = TestAppBuilder::new()
        .with_user("admin", "password", "admin")
        .with_mod(123, "ClientMod", "1.0.0")
        .build()
        .await;
    app.login_as("admin", "password").await;
    let csrf = app.csrf_token_from("/quma/mods").await;
    let mod_id = app.db.lock().get_mod_by_forge_id(123).unwrap().unwrap().id;
    let before_group = app.db.lock().get_mod(mod_id).unwrap().unwrap().group_id;
    let before = app.db.lock().list_groups().unwrap().len();
    let transition =
        spt_quartermaster::server_transition::TransitionGuard::try_acquire(&app.dirs()).unwrap();
    let request = serde_json::json!({
        "csrf_token": csrf,
        "groups": [{
            "name": "Excluded",
            "slug": "excluded",
            "tier": "required",
            "exclude_headless": true,
            "members": [mod_id]
        }]
    });

    let response = app.post_json("/quma/mods/groups", &request).await;

    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(app.db.lock().list_groups().unwrap().len(), before);
    assert_eq!(
        app.db.lock().get_mod(mod_id).unwrap().unwrap().group_id,
        before_group
    );
    drop(transition);
}

#[actix_web::test]
async fn dirty_publication_refuses_group_exclusion_without_mutation() {
    let mut app = TestAppBuilder::new()
        .with_user("admin", "password", "admin")
        .with_mod(123, "ClientMod", "1.0.0")
        .build()
        .await;
    app.login_as("admin", "password").await;
    let csrf = app.csrf_token_from("/quma/mods").await;
    let mod_id = app.db.lock().get_mod_by_forge_id(123).unwrap().unwrap().id;
    app.db
        .lock()
        .conn()
        .execute_batch(
            "INSERT INTO headless_publication_intents (
                id, lineage, predecessor_revision, target_id, target_kind,
                before_facts, affected_facts, stage_path, final_path, stage_identity,
                receipt_identity, receipt_sha256, metadata_before, metadata_after, retirements, phase
             ) SELECT 'dirty-group-test', lineage, revision, 'dirty-group-test', 'source',
                      '[]', '[]', 'stage', 'final', 'stage', 'receipt', 'hash', '{}', '{}', '[]', 'active'
               FROM headless_publication WHERE id = 1;
             UPDATE headless_publication SET active_id = 'dirty-group-test', active_kind = 'source' WHERE id = 1;",
        )
        .unwrap();
    let before_group = app.db.lock().get_mod(mod_id).unwrap().unwrap().group_id;
    let before: Vec<_> = app
        .db
        .lock()
        .list_groups()
        .unwrap()
        .into_iter()
        .map(|g| (g.id, g.name, g.slug, g.tier, g.exclude_headless))
        .collect();
    let request = serde_json::json!({
        "csrf_token": csrf,
        "groups": [{
            "name": "Excluded",
            "slug": "excluded",
            "tier": "required",
            "exclude_headless": true,
            "members": [mod_id]
        }]
    });

    let response = app.post_json("/quma/mods/groups", &request).await;

    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let after: Vec<_> = app
        .db
        .lock()
        .list_groups()
        .unwrap()
        .into_iter()
        .map(|g| (g.id, g.name, g.slug, g.tier, g.exclude_headless))
        .collect();
    assert_eq!(after, before);
    assert_eq!(
        app.db.lock().get_mod(mod_id).unwrap().unwrap().group_id,
        before_group
    );
}
