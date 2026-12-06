use super::{commit_staged, PreparedReuse, StageDraft};
use crate::{
    db::{
        queue_review::ReviewPolicy,
        users::{InsertPendingOp, QueueAction},
        Database,
    },
    dirs::QumaDirs,
    queue::{cleanup_prepared, reserve_queue_archive, StagedOp},
};
use parking_lot::Mutex;
use std::sync::Arc;

fn publication(fault: &str) {
    let root = tempfile::tempdir().unwrap();
    let dirs = QumaDirs::from_legacy(root.path().into());
    std::fs::create_dir_all(dirs.queue_dir()).unwrap();
    let db = Arc::new(Mutex::new(Database::open(&dirs.db_path()).unwrap()));
    let retained = dirs.queue_dir().join("retained.zip");
    std::fs::write(&retained, b"retained bytes").unwrap();
    let leaf = r#"{"version":"1.0","dependencies":[]}"#;
    db.lock()
        .insert_pending_op(&InsertPendingOp {
            action: QueueAction::Install,
            forge_mod_id: Some(19),
            forge_version_id: Some(190),
            mod_name: "Retained",
            metadata: Some(leaf),
            queued_by: None,
            item_type: "mod",
            forge_addon_id: None,
            archive_path: retained.to_str(),
            source: "forge",
            source_url: Some("https://example.invalid/19"),
            origin: "web",
            review_policy: ReviewPolicy::ReviewRequired,
        })
        .unwrap();
    let before = format!("{:?}", db.lock().list_pending_ops().unwrap());
    let mut owned = Vec::new();
    let result = (|| -> anyhow::Result<_> {
        let old = db
            .lock()
            .get_pending_op_by_forge_id(19, QueueAction::Install)?
            .unwrap();
        let reuse = PreparedReuse::capture(old, 190, "1.0", leaf)?;
        let mut ops = Vec::new();
        let mut artifacts = Vec::new();
        for id in [20, 42] {
            let archive = reserve_queue_archive(&dirs.queue_dir().join(format!("{id}.zip")))?;
            owned.push(archive.clone());
            std::fs::write(&archive, b"prepared")?;
            if id == 42 && fault == "before" {
                let replacement = dirs.queue_dir().join("replacement");
                std::fs::write(&replacement, b"prepared")?;
                std::fs::rename(replacement, &archive)?;
            }
            artifacts.push(archive.capture_artifact()?);
            if id == 42 {
                match fault {
                    "after" => {
                        let replacement = dirs.queue_dir().join("replacement");
                        std::fs::write(&replacement, b"prepared")?;
                        std::fs::rename(replacement, &archive)?;
                    }
                    "missing" => std::fs::remove_file(&archive)?,
                    "mutated" => {
                        let old = std::fs::metadata(&archive)?.modified()?;
                        std::fs::write(&archive, b"mutated!")?;
                        std::fs::File::options()
                            .write(true)
                            .open(&archive)?
                            .set_times(
                                std::fs::FileTimes::new()
                                    .set_modified(old + std::time::Duration::from_secs(1)),
                            )?;
                    }
                    "alias" => {
                        std::fs::remove_file(&archive)?;
                        std::fs::hard_link(&retained, &archive)?;
                    }
                    _ => {}
                }
            }
            let metadata = if id == 20 {
                leaf.to_owned()
            } else {
                serde_json::json!({"version":"1.0","dependencies":[{"forge_mod_id":19,"version_id":190},{"forge_mod_id":20,"version_id":200}]}).to_string()
            };
            ops.push(StagedOp {
                action: QueueAction::Install,
                forge_mod_id: Some(id),
                forge_version_id: Some(id * 10),
                mod_name: format!("Mod {id}"),
                metadata,
                item_type: "mod",
                forge_addon_id: None,
                source: "forge",
                archive_path: archive,
                source_url: format!("https://example.invalid/{id}"),
            });
        }
        let draft = StageDraft {
            ops,
            artifacts,
            reused: vec![reuse],
            retained_root: None,
            queued_by: None,
        };
        let _guard = crate::server_transition::TransitionGuard::try_acquire(&dirs)?;
        commit_staged(&db.lock(), &draft, None)
    })();
    cleanup_prepared(&db, &owned);
    if fault == "healthy" {
        result.unwrap();
        assert_eq!(db.lock().list_pending_ops().unwrap().len(), 3);
    } else {
        assert!(
            result.is_err(),
            "F9 changed/missing/unleased bytes must not publish a successful staged graph: {fault}"
        );
        assert_eq!(
            format!("{:?}", db.lock().list_pending_ops().unwrap()),
            before
        );
        assert!(owned.iter().all(|p| !p.exists()));
    }
    assert_eq!(std::fs::read(retained).unwrap(), b"retained bytes");
}
#[test]
fn workbench_install_fix1_f9_before_capture() {
    publication("before");
}
#[test]
fn workbench_install_fix1_f9_after_capture() {
    publication("after");
}
#[test]
fn workbench_install_fix1_f9_missing() {
    publication("missing");
}
#[test]
fn workbench_install_fix1_f9_mutated() {
    publication("mutated");
}
#[test]
fn workbench_install_fix1_f9_retained_alias() {
    publication("alias");
}
#[test]
fn workbench_install_fix1_f9_healthy() {
    publication("healthy");
}
