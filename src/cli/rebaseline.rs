use anyhow::{bail, ensure, Result};
use std::collections::BTreeSet;

use super::common::CliContext;

/// Rebaseline only explicitly selected legacy records after an acknowledgement.
pub fn run(file_ids: &[i64], trust_current: bool, ctx: &CliContext) -> Result<()> {
    ensure!(
        trust_current,
        "explicit --trust-current acknowledgement is required"
    );
    let selected: BTreeSet<_> = file_ids.iter().copied().collect();
    ensure!(!selected.is_empty(), "select at least one --file-id");
    ensure!(
        selected.len() == file_ids.len(),
        "duplicate --file-id selection"
    );
    let transition = crate::server_transition::TransitionGuard::try_acquire(&ctx.dirs)?;
    transition.validate(&ctx.dirs)?;
    let pending = ctx.db.pending_file_rehashes()?;
    for id in &selected {
        ensure!(
            pending.iter().any(|(file, _)| file.id == *id),
            "file ID {id} is not a pending legacy record"
        );
    }
    eprintln!("Warning: trusting current file bytes as new XXH3-128 baselines; legacy checksums are not verification.");
    for (file, _) in pending
        .iter()
        .filter(|(file, _)| selected.contains(&file.id))
    {
        eprintln!("  #{} {}", file.id, file.file_path);
    }
    let count = crate::ops::rebaseline_selected_hashes(&ctx.db, &ctx.dirs, file_ids, &transition)?;
    if count != selected.len() {
        bail!(
            "rebaselined {count} of {} files; unavailable or changed records remain pending",
            selected.len()
        );
    }
    println!("Rebaselined {count} selected file(s).");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::common::CliContext;
    use crate::db::Database;
    use crate::dirs::QumaDirs;
    use crate::forge::client::ForgeClient;
    use crate::spt::detect::SptInfo;

    struct Fixture {
        _temp: tempfile::TempDir,
        ctx: CliContext,
        id: i64,
        owner_id: i64,
        path: std::path::PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            let temp = tempfile::tempdir().unwrap();
            let dirs = QumaDirs::from_root(temp.path().to_path_buf());
            std::fs::create_dir_all(&dirs.spt_server).unwrap();
            let db = Database::open(&dirs.db_path()).unwrap();
            let owner = db
                .insert_mod(
                    Some(7001),
                    Some(1),
                    "Legacy",
                    None,
                    "1",
                    "forge",
                    None,
                    None,
                )
                .unwrap();
            let id = db
                .insert_file(owner, "BepInEx/plugins/legacy.dll", None, None)
                .unwrap();
            db.conn()
                .execute(
                    "INSERT INTO pending_file_rehashes(file_id) VALUES (?1)",
                    [id],
                )
                .unwrap();
            let path = dirs.spt_server.join("BepInEx/plugins/legacy.dll");
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, b"legacy bytes").unwrap();
            let ctx = CliContext {
                dirs: dirs.clone(),
                spt_info: SptInfo {
                    root: dirs.spt_server.clone(),
                    spt_version: "test".into(),
                    tarkov_version: "test".into(),
                },
                config: crate::config::Config::default(),
                db,
                forge: ForgeClient::new().unwrap(),
                container_mgr: None,
            };
            Self {
                _temp: temp,
                ctx,
                id,
                owner_id: owner,
                path,
            }
        }
    }

    #[test]
    fn adapter_rejects_busy_transition_without_source_effects() {
        let fixture = Fixture::new();
        let lock =
            crate::server_transition::TransitionGuard::try_acquire(&fixture.ctx.dirs).unwrap();
        let bytes = std::fs::read(&fixture.path).unwrap();

        let result = run(&[fixture.id], true, &fixture.ctx);

        assert!(result.is_err());
        assert_eq!(std::fs::read(&fixture.path).unwrap(), bytes);
        assert!(fixture.ctx.db.get_all_tracked_files().unwrap()[0]
            .file_hash
            .is_none());
        assert_eq!(fixture.ctx.db.pending_file_rehashes().unwrap().len(), 1);
        drop(lock);
    }

    #[test]
    fn adapter_rejects_dirty_publication_without_source_effects() {
        for kind in ["active", "orphan_intent", "pending_update"] {
            let fixture = Fixture::new();
            match kind {
                "active" => {
                    fixture.ctx.db.conn().execute(
                        "UPDATE headless_publication SET active_id = 'missing', active_kind = 'mod' WHERE id = 1", [],
                    ).unwrap();
                }
                "orphan_intent" => {
                    fixture.ctx.db.conn().execute(
                    "INSERT INTO headless_publication_intents
                     (id, lineage, predecessor_revision, target_id, target_kind, before_facts,
                      affected_facts, stage_path, final_path, stage_identity, receipt_identity,
                      receipt_sha256, metadata_before, metadata_after, phase)
                     SELECT 'dirty', lineage, revision, 'dirty', 'mod', '[]', '[]', 'stage', 'final',
                            'identity', 'receipt', 'digest', '{}', '{}', 'intent'
                     FROM headless_publication WHERE id = 1", [],
                    ).unwrap();
                }
                "pending_update" => {
                    fixture
                        .ctx
                        .db
                        .insert_pending_update(fixture.owner_id, 1, "2", "[]", "[]")
                        .unwrap();
                }
                _ => unreachable!(),
            };
            let bytes = std::fs::read(&fixture.path).unwrap();
            let revision: i64 = fixture
                .ctx
                .db
                .conn()
                .query_row(
                    "SELECT revision FROM headless_publication WHERE id = 1",
                    [],
                    |row| row.get(0),
                )
                .unwrap();

            assert!(run(&[fixture.id], true, &fixture.ctx).is_err(), "{kind}");

            assert_eq!(std::fs::read(&fixture.path).unwrap(), bytes, "{kind}");
            assert!(
                fixture.ctx.db.get_all_tracked_files().unwrap()[0]
                    .file_hash
                    .is_none(),
                "{kind}"
            );
            assert_eq!(
                fixture.ctx.db.pending_file_rehashes().unwrap().len(),
                1,
                "{kind}"
            );
            let after: i64 = fixture
                .ctx
                .db
                .conn()
                .query_row(
                    "SELECT revision FROM headless_publication WHERE id = 1",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(after, revision, "{kind}");
        }
    }

    #[test]
    fn adapter_requires_acknowledgement_and_exact_pending_ids() {
        let fixture = Fixture::new();
        assert!(run(&[], true, &fixture.ctx).is_err());
        assert!(run(&[fixture.id], false, &fixture.ctx).is_err());
        assert!(run(&[fixture.id, fixture.id], true, &fixture.ctx).is_err());
        assert!(run(&[fixture.id + 100], true, &fixture.ctx).is_err());
        assert!(fixture.ctx.db.get_all_tracked_files().unwrap()[0]
            .file_hash
            .is_none());
        assert_eq!(fixture.ctx.db.pending_file_rehashes().unwrap().len(), 1);
    }

    #[test]
    fn adapter_commits_current_bytes_and_advances_publication_revision() {
        let fixture = Fixture::new();
        let before = fixture.ctx.db.headless_publication().unwrap().stamp;

        run(&[fixture.id], true, &fixture.ctx).unwrap();

        let after = fixture.ctx.db.headless_publication().unwrap().stamp;
        assert_eq!(after.lineage, before.lineage);
        assert!(after.revision > before.revision);
        assert!(fixture.ctx.db.pending_file_rehashes().unwrap().is_empty());
        assert_eq!(
            fixture.ctx.db.get_all_tracked_files().unwrap()[0].file_size,
            Some(12)
        );
    }
}
