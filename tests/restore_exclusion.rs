//! WB-I01: disposable installations and private inspection doubles only.
mod common;
#[path = "common/queue_inspection.rs"]
mod inspection;

use actix_web::http::StatusCode;
use common::{TestApp, TestAppBuilder};
use spt_quartermaster::{
    backup::{backup_full, backup_mod},
    cli::{common::CliContext, restore},
    db::{
        queue_review::ReviewPolicy,
        users::{InsertPendingOp, QueueAction},
        Database,
    },
    queue::{
        review::{
            apply_selection, apply_selection_with_prepared, review, ApplyContext, ApplySelection,
            ReviewScope,
        },
        stage::{removal_preview, stage_lifecycle, RemovalRoot},
    },
    server_transition::TransitionGuard,
};
use std::{
    io::Write,
    sync::{mpsc, Arc},
    time::Duration,
};

async fn fixture(full: bool) -> (TestApp, i64) {
    let app = TestAppBuilder::new()
        .with_managed_container("stopped")
        .with_user("admin", "password123", "admin")
        .with_user("player", "password123", "player")
        .with_mod(981, "Watched", "1")
        .build()
        .await;
    let backup = {
        let db = app.db.lock();
        let m = db.get_mod_by_forge_id(981).unwrap().unwrap();
        let relative = "SPT/user/mods/Watched/package.json";
        let path = app.dirs().spt_server.join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"original").unwrap();
        db.insert_file(m.id, relative, Some("original-hash"), Some(8))
            .unwrap();
        let profile = app.dirs().spt_server.join("SPT/user/profiles/fixture.json");
        std::fs::write(&profile, b"original profile").unwrap();
        let config = app.app_state.config_cloned();
        let backup = if full {
            backup_full(&db, app.dirs(), &config)
        } else {
            backup_mod(&db, app.dirs(), &config, m.id, "manual")
        }
        .unwrap();
        std::fs::write(path, b"changed").unwrap();
        std::fs::write(profile, b"changed profile").unwrap();
        writeln!(
            std::fs::OpenOptions::new()
                .append(true)
                .open(app.dirs().root.join("quartermaster.toml"))
                .unwrap(),
            "\n# changed after backup"
        )
        .unwrap();
        db.delete_files_for_mod(m.id).unwrap();
        db.insert_file(m.id, relative, Some("changed-hash"), Some(7))
            .unwrap();
        backup
    };
    (app, backup)
}

fn cli(app: &TestApp) -> CliContext {
    CliContext {
        dirs: app.dirs().clone(),
        spt_info: app.app_state.spt_info.clone(),
        config: app.app_state.config_cloned(),
        db: Database::open(&app.dirs().db_path()).unwrap(),
        forge: spt_quartermaster::forge::client::ForgeClient::with_base_url(
            "http://127.0.0.1:1".into(),
        )
        .unwrap(),
        container_mgr: Some(spt_quartermaster::container::ContainerManager::new(10).unwrap()),
    }
}

fn payload(app: &TestApp) -> Vec<u8> {
    std::fs::read(
        app.dirs()
            .spt_server
            .join("SPT/user/mods/Watched/package.json"),
    )
    .unwrap()
}

fn evidence(app: &TestApp) -> (Vec<u8>, Vec<String>, Vec<Vec<u8>>) {
    let db = app.db.lock();
    let mut rows = Vec::new();
    for table in [
        "installed_mods",
        "installed_files",
        "backups",
        "pending_operations",
        "queue_attempts",
        "queue_claims",
        "queue_removals",
        "queue_removal_subjects",
        "pending_updates",
        "pending_references",
    ] {
        let mut statement = db
            .conn()
            .prepare(&format!("SELECT * FROM {table}"))
            .unwrap();
        let count = statement.column_count();
        rows.extend(
            statement
                .query_map([], |row| {
                    Ok(format!(
                        "{table}:{:?}",
                        (0..count)
                            .map(|i| row.get::<_, rusqlite::types::Value>(i))
                            .collect::<rusqlite::Result<Vec<_>>>()?
                    ))
                })
                .unwrap()
                .map(Result::unwrap),
        );
    }
    rows.sort();
    (
        payload(app),
        rows,
        vec![
            <sha2::Sha256 as sha2::Digest>::digest(
                std::fs::read(app.dirs().root.join("quartermaster.toml")).unwrap(),
            )
            .to_vec(),
            std::fs::read(app.dirs().spt_server.join("SPT/user/profiles/fixture.json")).unwrap(),
        ],
    )
}

async fn web_restore(app: &mut TestApp, backup: i64) -> StatusCode {
    let token = app.csrf_token_from("/quma/admin/backups").await;
    app.post_form(
        &format!("/quma/backups/{backup}/restore"),
        &format!("csrf_token={token}"),
    )
    .await
    .status()
}

fn stage(app: &TestApp, remove: bool) -> String {
    let db = app.db.lock();
    if remove {
        let root = RemovalRoot::Mod(db.get_mod_by_forge_id(981).unwrap().unwrap().id);
        let preview = removal_preview(&db, root).unwrap();
        stage_lifecycle(
            &db,
            root,
            QueueAction::Remove,
            Some(&preview.digest),
            "admin",
        )
        .unwrap();
    } else {
        let path = app.dirs().root.join("update.zip");
        let mut zip = zip::ZipWriter::new(std::fs::File::create(&path).unwrap());
        zip.start_file(
            "SPT/user/mods/Watched/package.json",
            zip::write::SimpleFileOptions::default(),
        )
        .unwrap();
        zip.write_all(b"updated").unwrap();
        zip.finish().unwrap();
        db.insert_pending_op(&InsertPendingOp {
            action: QueueAction::Update,
            forge_mod_id: Some(981),
            forge_version_id: Some(2),
            mod_name: "Watched",
            metadata: Some(r#"{"version":"2","dependencies":[]}"#),
            queued_by: None,
            item_type: "mod",
            forge_addon_id: None,
            archive_path: path.to_str(),
            source: "forge",
            source_url: None,
            origin: "web",
            review_policy: ReviewPolicy::ReviewRequired,
        })
        .unwrap();
    }
    let review = review(&db, ReviewScope::Protected).unwrap();
    assert!(review.has_executable_items());
    review.digest
}

#[test]
fn restore_exclusion_competing_guard() {
    inspection::inspected("restore_exclusion_competing_guard", || {
        actix_web::rt::System::new().block_on(async {
            let mut violations = Vec::new();
            for full in [false, true] {
                for web in [false, true] {
                    let (mut app, backup) = fixture(full).await;
                    app.login_as("admin", "password123").await;
                    let before = evidence(&app);
                    let guard = TransitionGuard::try_acquire(app.dirs()).unwrap();
                    let refused = if web {
                        web_restore(&mut app, backup).await.is_server_error()
                    } else {
                        restore::run(Some(backup), None, true, &cli(&app))
                            .await
                            .is_err()
                    };
                    if !refused || evidence(&app) != before {
                        violations.push((full, web));
                    }
                    drop(guard);
                    assert_eq!(web_restore(&mut app, backup).await, StatusCode::SEE_OTHER);
                    assert_eq!(payload(&app), b"original");
                }
            }
            assert!(
                violations.is_empty(),
                "Restore bypassed ownership (full, web): {violations:?}"
            );
        });
    });
}

#[test]
fn restore_exclusion_claimed_apply() {
    inspection::inspected("restore_exclusion_claimed_apply", || {
        actix_web::rt::System::new().block_on(async {
            let mut violations = Vec::new();
            for remove in [false, true] {
                let (mut app, backup) = fixture(false).await;
                app.login_as("admin", "password123").await;
                let digest = stage(&app, remove);
                let ctx = cli(&app);
                let (ready_tx, ready_rx) = mpsc::channel();
                let (release_tx, release_rx) = mpsc::channel();
                let execution = std::thread::spawn(move || {
                    tokio::runtime::Runtime::new().unwrap().block_on(async {
                        let guard = TransitionGuard::try_acquire(&ctx.dirs).unwrap();
                        let db = Arc::new(parking_lot::Mutex::new(ctx.db));
                        let apply = ApplyContext { config: &ctx.config, dirs: &ctx.dirs, forge: &ctx.forge, container_mgr: ctx.container_mgr.as_ref(), svm: None, db };
                        apply_selection_with_prepared(&apply, guard, ApplySelection::Confirmed { scope: ReviewScope::Protected, digest }, Some(Box::new(move || {
                            ready_tx.send(()).unwrap();
                            let _ = release_rx.recv_timeout(Duration::from_secs(20));
                        }))).await
                    })
                });
                ready_rx.recv_timeout(Duration::from_secs(20)).unwrap();
                assert_eq!(app.db.lock().recent_queue_outcomes().unwrap()[0].status, "claimed");
                let before = evidence(&app);
                let cli_result = restore::run(Some(backup), None, true, &cli(&app)).await;
                let cli_unchanged = evidence(&app) == before;
                let web_status = web_restore(&mut app, backup).await;
                let web_unchanged = evidence(&app) == before;
                release_tx.send(()).unwrap();
                let result = execution.join().unwrap().unwrap();
                if cli_result.is_ok() || !cli_unchanged || !web_status.is_server_error() || !web_unchanged {
                    violations.push((remove, cli_result.is_err(), cli_unchanged, web_status.is_server_error(), web_unchanged));
                }
                assert_eq!(result.applied.len(), 1);
                assert!(result.failed.is_empty());
                if remove { assert!(app.db.lock().get_mod_by_forge_id(981).unwrap().is_none()); }
                else { assert_eq!(payload(&app), b"updated"); }
            }
            assert!(violations.is_empty(), "Claimed Apply exclusion failed (remove, CLI refused/unchanged, web refused/unchanged): {violations:?}");
        });
    });
}

#[test]
fn restore_exclusion_cli_confirmation_before_lock() {
    inspection::inspected_with_input(
        "restore_exclusion_cli_confirmation_before_lock",
        "n\ny\n",
        || {
            actix_web::rt::System::new().block_on(async {
                let (app, backup) = fixture(true).await;
                let before = evidence(&app);
                let guard = TransitionGuard::try_acquire(app.dirs()).unwrap();
                // A negative answer must succeed even while another process owns the lock.
                restore::run(Some(backup), None, false, &cli(&app))
                    .await
                    .unwrap();
                assert_eq!(evidence(&app), before);
                let error = restore::run(Some(backup), None, false, &cli(&app))
                    .await
                    .unwrap_err();
                assert!(format!("{error:#}").contains("busy"));
                assert_eq!(evidence(&app), before);
                drop(guard);
                restore::run(Some(backup), None, true, &cli(&app))
                    .await
                    .unwrap();
                assert_eq!(payload(&app), b"original");
            });
        },
    );
}

#[test]
fn restore_exclusion_authorization_and_inspection() {
    inspection::inspected("restore_exclusion_authorization_and_inspection", || {
        actix_web::rt::System::new().block_on(async {
            for full in [false, true] {
                let (mut app, backup) = fixture(full).await;
                let before = evidence(&app);
                let path = format!("/quma/backups/{backup}/restore");
                assert_eq!(
                    app.post_form(&path, "csrf_token=invalid").await.status(),
                    StatusCode::SEE_OTHER
                );
                app.login_as("player", "password123").await;
                let token = app.csrf_token_from("/quma/").await;
                assert_eq!(
                    app.post_form(&path, &format!("csrf_token={token}"))
                        .await
                        .status(),
                    StatusCode::FORBIDDEN
                );
                app.login_as("admin", "password123").await;
                assert_eq!(
                    app.post_form(&path, "csrf_token=invalid").await.status(),
                    StatusCode::FORBIDDEN
                );
                assert_eq!(evidence(&app), before);
                for name in ["running", "unknown", "failed"] {
                    app.app_state.config.write().server_container = Some(name.into());
                    let error = restore::run(Some(backup), None, true, &cli(&app)).await;
                    assert!(error.is_err(), "CLI must refuse {name} inspection");
                    let status = web_restore(&mut app, backup).await;
                    assert!(status.is_server_error() || status == StatusCode::SEE_OTHER);
                    assert_eq!(
                        evidence(&app),
                        before,
                        "Restore mutated after {name} inspection"
                    );
                }
            }
        });
    });
}

#[test]
fn restore_exclusion_full_requires_settings_permission() {
    inspection::inspected(
        "restore_exclusion_full_requires_settings_permission",
        || {
            actix_web::rt::System::new().block_on(async {
                for full in [false, true] {
                    let (mut app, backup) = fixture(full).await;
                    {
                        use spt_quartermaster::db::rbac::Permission;
                        let db = app.db.lock();
                        db.create_role("updater", "Updater", &[Permission::ModsUpdate])
                            .unwrap();
                        let user = db.get_user_by_username("player").unwrap().unwrap();
                        db.update_user_role(user.id, "updater").unwrap();
                    }
                    app.login_as("player", "password123").await;
                    let before = evidence(&app);
                    let token = app.csrf_token_from("/quma/").await;
                    let status = app
                        .post_form(
                            &format!("/quma/backups/{backup}/restore"),
                            &format!("csrf_token={token}"),
                        )
                        .await
                        .status();
                    if full {
                        assert_eq!(status, StatusCode::FORBIDDEN);
                        assert!(evidence(&app) == before);
                    } else {
                        assert_eq!(status, StatusCode::SEE_OTHER);
                        assert_eq!(payload(&app), b"original");
                    }
                }
            });
        },
    );
}

#[test]
fn restore_exclusion_abandoned_ownership() {
    inspection::inspected("restore_exclusion_abandoned_ownership", || {
        actix_web::rt::System::new().block_on(async {
            for full in [false, true] {
                for removal in [false, true] {
                    let (mut app, backup) = fixture(full).await;
                    app.login_as("admin", "password123").await;
                    if removal {
                        use spt_quartermaster::queue::removal::{reserve, RemovalRequest};
                        let db = app.db.lock();
                        let id = db.get_mod_by_forge_id(981).unwrap().unwrap().id;
                        drop(
                            reserve(
                                &db,
                                app.dirs(),
                                TransitionGuard::try_acquire(app.dirs()).unwrap(),
                                RemovalRequest::TargetMod(id),
                                None,
                            )
                            .unwrap(),
                        );
                    } else {
                        let digest = stage(&app, false);
                        let ctx = cli(&app);
                        // Simulate lost execution after the real durable claim, before mutation.
                        let interrupted = std::thread::spawn(move || {
                            tokio::runtime::Runtime::new().unwrap().block_on(async {
                                let guard = TransitionGuard::try_acquire(&ctx.dirs).unwrap();
                                let apply = ApplyContext {
                                    config: &ctx.config,
                                    dirs: &ctx.dirs,
                                    forge: &ctx.forge,
                                    container_mgr: ctx.container_mgr.as_ref(),
                                    svm: None,
                                    db: Arc::new(parking_lot::Mutex::new(ctx.db)),
                                };
                                let _ = apply_selection_with_prepared(
                                    &apply,
                                    guard,
                                    ApplySelection::Confirmed {
                                        scope: ReviewScope::Protected,
                                        digest,
                                    },
                                    Some(Box::new(|| panic!("fixture loss after durable claim"))),
                                )
                                .await;
                            });
                        })
                        .join();
                        assert!(interrupted.is_err());
                    }
                    drop(TransitionGuard::try_acquire(app.dirs()).unwrap());
                    let (table, statuses): (&str, &[&str]) = if removal {
                        ("queue_removals", &["reserved", "uncertain"])
                    } else {
                        ("queue_claims", &["claimed", "started", "uncertain"])
                    };
                    for status in statuses {
                        app.db
                            .lock()
                            .conn()
                            .execute(&format!("UPDATE {table} SET status=?1"), [status])
                            .unwrap();
                        let before = evidence(&app);
                        assert!(restore::run(Some(backup), None, true, &cli(&app))
                            .await
                            .is_err());
                        assert!(
                            evidence(&app) == before,
                            "CLI changed unsettled {status} evidence"
                        );
                        assert!(web_restore(&mut app, backup).await.is_server_error());
                        assert!(
                            evidence(&app) == before,
                            "web changed unsettled {status} evidence"
                        );
                    }
                }
            }
        });
    });
}

#[test]
fn restore_exclusion_pending_update_is_not_recovery() {
    inspection::inspected("restore_exclusion_pending_update_is_not_recovery", || {
        actix_web::rt::System::new().block_on(async {
            for full in [false, true] {
                let (mut app, backup) = fixture(full).await;
                app.login_as("admin", "password123").await;
                {
                    let db = app.db.lock();
                    let id = db.get_mod_by_forge_id(981).unwrap().unwrap().id;
                    db.insert_pending_update(id, 2, "2", "[]", "[]").unwrap();
                }
                let before = evidence(&app);
                let error = restore::run(Some(backup), None, true, &cli(&app))
                    .await
                    .unwrap_err();
                assert!(error.to_string().contains("unsettled"));
                assert!(evidence(&app) == before);
                assert!(web_restore(&mut app, backup).await.is_server_error());
                assert!(evidence(&app) == before);
            }
        });
    });
}

#[actix_web::test]
async fn restore_hold_blocks_legacy_migration_even_with_confirmation() {
    use std::process::{Command, Stdio};

    let (app, _) = fixture(false).await;
    let marker = app.dirs().root.join(".quma-restore-recovery.json");
    std::fs::write(&marker, b"fixture inventory").unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_quma"))
        .arg("--quma-dir")
        .arg(&app.dirs().root)
        .args(["migrate"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let _ = child.stdin.take().unwrap().write_all(b"y\n");
    let output = child.wait_with_output().unwrap();
    assert!(
        !output.status.success(),
        "migrate accepted while an interrupted Restore still owns the installation"
    );
    assert!(String::from_utf8_lossy(&output.stderr).contains("Restore recovery required"));
    assert!(!app.dirs().root.join("spt-server").exists());
    assert_eq!(std::fs::read(marker).unwrap(), b"fixture inventory");
    assert_eq!(payload(&app), b"changed");
}

#[test]
fn interrupted_restore_lifecycle_blocks_confirmed_apply_and_restore_but_allows_stop() {
    inspection::inspected(
        "interrupted_restore_lifecycle_blocks_confirmed_apply_and_restore_but_allows_stop",
        || {
            actix_web::rt::System::new().block_on(async {
                let (mut app, backup) = fixture(false).await;
                app.login_as("admin", "password123").await;
                let digest = stage(&app, false);
                let before = evidence(&app);
                let marker = app.dirs().root.join(".quma-restore-recovery.json");
                let incomplete = b"{unreadable recovery inventory";
                std::fs::write(&marker, incomplete).unwrap();

                let csrf = app.csrf_token_from("/quma/api/queue/content").await;
                let response = app
                    .post_form(
                        "/quma/queue/apply",
                        &format!("csrf_token={csrf}&scope=protected&digest={digest}"),
                    )
                    .await;
                assert_eq!(response.status(), StatusCode::CONFLICT);
                let body = actix_web::test::read_body(response).await;
                assert!(String::from_utf8_lossy(&body).contains("Restore recovery"));
                let guard = TransitionGuard::try_acquire(app.dirs()).unwrap_err();
                assert!(format!("{guard:#}").contains(".quma-restore-recovery.json"));
                let csrf = app.csrf_token_from("/quma/admin/backups").await;
                let response = app
                    .post_form(
                        &format!("/quma/backups/{backup}/restore"),
                        &format!("csrf_token={csrf}"),
                    )
                    .await;
                assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
                let body = actix_web::test::read_body(response).await;
                assert!(String::from_utf8_lossy(&body).contains("Restore recovery required"));

                let csrf = app.csrf_token_from("/quma/").await;
                let response = app
                    .post_form("/quma/server/stop", &format!("csrf_token={csrf}"))
                    .await;
                assert_eq!(response.status(), StatusCode::SEE_OTHER);
                let dashboard = app.get("/quma/").await;
                assert!(dashboard.status().is_success());
                let body = actix_web::test::read_body(dashboard).await;
                assert!(String::from_utf8_lossy(&body).contains("Server stopped"));
                assert_eq!(std::fs::read(&marker).unwrap(), incomplete);
                assert_eq!(evidence(&app), before);
                if let Some(path) = std::env::var_os("QUMA_OPERATOR_REQUEST_LOG") {
                    let requests = std::fs::read_to_string(path).unwrap();
                    assert_eq!(
                        requests
                            .lines()
                            .filter(|line| line.contains("/stop"))
                            .count(),
                        1
                    );
                    assert!(!requests.contains("/start"));
                }
            });
        },
    );
}

#[test]
fn restore_exclusion_restore_first_rejects_old_apply() {
    inspection::inspected("restore_exclusion_restore_first_rejects_old_apply", || {
        actix_web::rt::System::new().block_on(async {
            for remove in [false, true] {
                let (mut app, backup) = fixture(false).await;
                app.login_as("admin", "password123").await;
                let digest = stage(&app, remove);
                assert_eq!(web_restore(&mut app, backup).await, StatusCode::SEE_OTHER);
                assert_eq!(payload(&app), b"original");
                let before = evidence(&app);
                let config = app.app_state.config_cloned();
                let apply = ApplyContext {
                    config: &config,
                    dirs: app.dirs(),
                    forge: &app.app_state.forge,
                    container_mgr: app.app_state.container_mgr.as_deref(),
                    svm: Some(&app.app_state.svm),
                    db: app.db.clone(),
                };
                let error = apply_selection(
                    &apply,
                    TransitionGuard::try_acquire(app.dirs()).unwrap(),
                    ApplySelection::Confirmed {
                        scope: ReviewScope::Protected,
                        digest: digest.clone(),
                    },
                )
                .await
                .unwrap_err();
                assert!(error.to_string().contains("stale"));
                assert!(evidence(&app) == before);
                // Submit the same obsolete digest to the actual web Apply entry point too.
                let csrf = app.csrf_token_from("/quma/api/queue/content").await;
                let response = app
                    .post_form(
                        "/quma/queue/apply",
                        &format!("csrf_token={csrf}&scope=protected&digest={digest}"),
                    )
                    .await;
                assert_eq!(response.status(), StatusCode::CONFLICT);
                assert!(evidence(&app) == before);
            }
        });
    });
}
