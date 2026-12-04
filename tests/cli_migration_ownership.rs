use clap::Parser;
use spt_quartermaster::{
    cli::{common::resolve_context, Cli},
    config::Config,
    db::Database,
    dirs::QumaDirs,
};

#[test]
fn inspection_context_never_relocates_disabled_files_or_inventory() {
    for command in ["list", "status"] {
        let root = tempfile::tempdir().unwrap();
        let dirs = QumaDirs::from_root(root.path().into());
        let runtime = dirs.spt_server.join("SPT");
        std::fs::create_dir_all(runtime.join("SPT_Data/configs")).unwrap();
        std::fs::write(
            runtime.join("SPT_Data/configs/core.json"),
            r#"{"compatibleTarkovVersion":"0.16"}"#,
        )
        .unwrap();
        std::fs::write(
            runtime.join("SPT.Server.deps.json"),
            r#"{"libraries":{"SPT.Server/4.0.13":{}}}"#,
        )
        .unwrap();
        Config::default().save(&dirs.config_path()).unwrap();
        let db = Database::open(&dirs.db_path()).unwrap();
        let id = db
            .insert_mod(Some(1), Some(1), "Disabled", None, "1", "forge", None, None)
            .unwrap();
        db.set_mod_disabled(id, true).unwrap();
        let old = "SPT/user/mods/Disabled.disabled/payload.dll";
        let original = dirs.spt_server.join(old);
        std::fs::create_dir_all(original.parent().unwrap()).unwrap();
        std::fs::write(&original, b"private publication").unwrap();
        db.insert_file(id, old, None, Some(19)).unwrap();
        drop(db);
        let cli =
            Cli::try_parse_from(["quma", "--quma-dir", root.path().to_str().unwrap(), command])
                .unwrap();
        let context = resolve_context(&cli).unwrap();
        assert_eq!(std::fs::read(&original).unwrap(), b"private publication");
        assert_eq!(context.db.get_files_for_mod(id).unwrap()[0].file_path, old);
        assert!(!dirs.disabled_dir().exists());
        assert!(!dirs.root.join(".quma-server-transition.lock").exists());
        assert!(!dirs.root.join("headless-policy").exists());
    }
}
