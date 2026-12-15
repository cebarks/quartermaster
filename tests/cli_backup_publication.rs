use spt_quartermaster::cli::common::CliContext;
use spt_quartermaster::config::Config;
use spt_quartermaster::db::Database;
use spt_quartermaster::dirs::QumaDirs;
use spt_quartermaster::forge::client::ForgeClient;
use spt_quartermaster::server_transition::TransitionGuard;
use spt_quartermaster::spt::detect::SptInfo;

fn context() -> (tempfile::TempDir, CliContext, i64, String) {
    let root = tempfile::tempdir().unwrap();
    let dirs = QumaDirs::from_legacy(root.path().to_path_buf());
    std::fs::create_dir_all(&dirs.root).unwrap();
    let db = Database::open(&dirs.db_path()).unwrap();
    let mod_id = db
        .insert_mod(
            Some(700),
            Some(701),
            "CliBackupMod",
            None,
            "1.0",
            "forge",
            None,
            None,
        )
        .unwrap();
    let relative = "SPT/user/mods/CliBackupMod/package.json".to_owned();
    let source = dirs.mod_overlay().join(&relative);
    std::fs::create_dir_all(source.parent().unwrap()).unwrap();
    std::fs::write(&source, b"captured-by-cli").unwrap();
    db.insert_file(mod_id, &relative, Some("captured"), Some(15))
        .unwrap();
    let ctx = CliContext {
        dirs: dirs.clone(),
        spt_info: SptInfo {
            root: root.path().to_path_buf(),
            spt_version: "3.10.0".into(),
            tarkov_version: "test".into(),
        },
        config: Config::default(),
        db,
        forge: ForgeClient::with_base_url("http://127.0.0.1:1".into()).unwrap(),
        container_mgr: None,
    };
    (root, ctx, mod_id, relative)
}

#[test]
fn manual_cli_mod_and_full_backups_capture_real_files() {
    let (_root, ctx, _mod_id, relative) = context();

    spt_quartermaster::cli::backup::run(Some("700"), false, &ctx).unwrap();
    spt_quartermaster::cli::backup::run(None, false, &ctx).unwrap();

    let records = ctx.db.list_all_backups().unwrap();
    assert!(records.iter().any(|record| record.backup_type == "mod"));
    assert!(records.iter().any(|record| record.backup_type == "full"));
    for record in records {
        let relative_path = if record.backup_type == "full" {
            std::path::Path::new("mods").join(&relative)
        } else {
            std::path::PathBuf::from(&relative)
        };
        assert_eq!(
            std::fs::read(ctx.dirs.root.join(record.backup_path).join(relative_path)).unwrap(),
            b"captured-by-cli"
        );
    }
}

#[test]
fn manual_cli_backup_refuses_busy_transition_without_effects() {
    let (_root, ctx, _mod_id, _relative) = context();
    let _guard = TransitionGuard::try_acquire(&ctx.dirs).unwrap();

    assert!(spt_quartermaster::cli::backup::run(Some("700"), false, &ctx).is_err());

    assert!(ctx.db.list_all_backups().unwrap().is_empty());
    assert!(!ctx.dirs.backup_dir("backups").exists());
}

#[test]
fn manual_cli_busy_selection_precedes_local_mod_lookup() {
    let (_root, ctx, _mod_id, _relative) = context();
    let _guard = TransitionGuard::try_acquire(&ctx.dirs).unwrap();

    let error =
        spt_quartermaster::cli::backup::run(Some("not-installed"), false, &ctx).unwrap_err();

    assert!(
        error.to_string().contains("server operation busy"),
        "{error:#}"
    );
    assert!(ctx.db.list_all_backups().unwrap().is_empty());
    assert!(!ctx.dirs.backup_dir("backups").exists());
}

#[test]
fn manual_cli_backup_list_remains_read_only_while_transition_is_busy() {
    let (_root, ctx, _mod_id, _relative) = context();
    let _guard = TransitionGuard::try_acquire(&ctx.dirs).unwrap();

    spt_quartermaster::cli::backup::run(None, true, &ctx).unwrap();

    assert!(ctx.db.list_all_backups().unwrap().is_empty());
    assert!(!ctx.dirs.backup_dir("backups").exists());
}

#[test]
fn manual_cli_backup_refuses_pending_write_without_effects() {
    let (_root, ctx, mod_id, _relative) = context();
    ctx.db
        .insert_pending_update(mod_id, 702, "2.0", "[]", "[]")
        .unwrap();

    assert!(spt_quartermaster::cli::backup::run(Some("700"), false, &ctx).is_err());

    assert!(ctx.db.list_all_backups().unwrap().is_empty());
    assert!(!ctx.dirs.backup_dir("backups").exists());
}
