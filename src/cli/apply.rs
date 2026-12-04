use anyhow::Result;

use super::common::CliContext;

/// Helper to extract a typed field from pending op metadata JSON.
fn metadata_i64(metadata: Option<&str>, key: &str) -> Option<i64> {
    metadata
        .and_then(|m| serde_json::from_str::<serde_json::Value>(m).ok())
        .and_then(|v| v.get(key)?.as_i64())
}

fn metadata_str(metadata: Option<&str>, key: &str) -> Option<String> {
    metadata
        .and_then(|m| serde_json::from_str::<serde_json::Value>(m).ok())
        .and_then(|v| v.get(key)?.as_str().map(String::from))
}

/// Apply all pending operations without prompting for confirmation.
/// Returns the number of operations successfully applied.
/// Used by `quma apply` (after confirmation) and auto-drain (server lifecycle).
///
/// All install/update ops are expected to have `archive_path` set (pre-staged by
/// the queue/staging functions). No Forge API calls are made at apply time.
pub async fn drain_all(ctx: &CliContext) -> Result<usize> {
    if ctx.db.list_pending_ops()?.is_empty() {
        return Ok(0);
    }
    let guard = crate::server_transition::acquire(&ctx.dirs).await?;
    drain_all_under_transition(ctx, guard).await
}

pub async fn drain_all_under_transition(
    ctx: &CliContext,
    guard: std::sync::Arc<crate::server_transition::TransitionGuard>,
) -> Result<usize> {
    let pending = ctx.db.list_pending_ops()?;
    if pending.is_empty() {
        return Ok(0);
    }
    let prepared = crate::server_transition::prepare_update(
        guard,
        &ctx.config,
        &ctx.dirs,
        ctx.container_mgr.as_ref(),
        None,
    )
    .await?;
    let prepared = crate::server_transition::prepare_publication(
        prepared,
        &ctx.dirs,
        ctx.container_mgr.as_ref(),
    )
    .await?;
    let mut applied = 0;

    for op in &pending {
        println!("  Applying: {} {}...", op.action, op.mod_name);

        if op.item_type == "addon" {
            let forge_addon_id = op
                .forge_addon_id
                .expect("addon operation must have forge_addon_id");

            match op.action {
                crate::db::users::QueueAction::Install => {
                    let version_id = match op.forge_version_id {
                        Some(id) => id,
                        None => {
                            println!("    Skipped — no version ID for install operation");
                            anyhow::bail!("queued operation {} failed validation; retained for retry ({applied} applied)", op.mod_name);
                        }
                    };

                    let archive_path = match op.archive_path.as_deref() {
                        Some(p) => p,
                        None => {
                            eprintln!(
                                "    Error: queued addon install for {} has no archive_path",
                                op.mod_name
                            );
                            anyhow::bail!("queued operation {} failed validation; retained for retry ({applied} applied)", op.mod_name);
                        }
                    };
                    let archive = std::path::Path::new(archive_path);
                    if !archive.exists() {
                        eprintln!("    Error: queued archive not found at {archive_path}");
                        anyhow::bail!("queued operation {} failed validation; retained for retry ({applied} applied)", op.mod_name);
                    }

                    // Skip if already installed
                    if ctx.db.get_addon_by_forge_id(forge_addon_id)?.is_some() {
                        println!("    Skipped — already installed");
                        ctx.db.delete_pending_op(op.id)?;
                        applied += 1;
                        continue;
                    }

                    // Extract parent mod ID and version from metadata
                    let parent_forge_mod_id = match metadata_i64(
                        op.metadata.as_deref(),
                        "parent_forge_mod_id",
                    ) {
                        Some(id) => id,
                        None => {
                            eprintln!(
                                "    Error: addon op missing parent_forge_mod_id in metadata"
                            );
                            anyhow::bail!("queued operation {} failed validation; retained for retry ({applied} applied)", op.mod_name);
                        }
                    };

                    let parent = match ctx.db.get_mod_by_forge_id(parent_forge_mod_id)? {
                        Some(p) => p,
                        None => {
                            eprintln!(
                                "    Error: parent mod not installed (forge_id {})",
                                parent_forge_mod_id
                            );
                            anyhow::bail!("queued operation {} failed validation; retained for retry ({applied} applied)", op.mod_name);
                        }
                    };

                    let version_str =
                        crate::queue::extract_version_from_metadata(op.metadata.as_deref())
                            .unwrap_or_else(|| "unknown".to_string());
                    let mod_version_constraint =
                        metadata_str(op.metadata.as_deref(), "mod_version_constraint");

                    if let Err(e) = crate::ops::install_addon_from_archive(
                        &prepared,
                        &crate::ops::InstallAddonRequest {
                            db: &ctx.db,
                            dirs: &ctx.dirs,
                            config: &ctx.config,
                            forge_addon_id: Some(forge_addon_id),
                            parent_mod_id: parent.id,
                            version_id: Some(version_id),
                            name: &op.mod_name,
                            slug: None,
                            version: &version_str,
                            mod_version_constraint: mod_version_constraint.as_deref(),
                            archive_path: archive,
                            source: crate::ops::ModSource::Forge,
                            source_url: None,
                        },
                    ) {
                        let remaining = pending.len() - applied - 1;
                        eprintln!("\n  Error: {e:#}");
                        eprintln!(
                            "  {applied} operation(s) applied, 1 failed, {remaining} remaining in queue."
                        );
                        return Err(e);
                    }
                }
                crate::db::users::QueueAction::Update => {
                    let version_id = match op.forge_version_id {
                        Some(id) => id,
                        None => {
                            println!("    Skipped — no version ID for update operation");
                            anyhow::bail!("queued operation {} failed validation; retained for retry ({applied} applied)", op.mod_name);
                        }
                    };

                    let installed = match ctx.db.get_addon_by_forge_id(forge_addon_id)? {
                        Some(a) => a,
                        None => {
                            println!("    Skipped — addon not found in database");
                            anyhow::bail!("queued operation {} failed validation; retained for retry ({applied} applied)", op.mod_name);
                        }
                    };

                    let archive_path = match op.archive_path.as_deref() {
                        Some(p) => p,
                        None => {
                            eprintln!(
                                "    Error: queued addon update for {} has no archive_path",
                                op.mod_name
                            );
                            anyhow::bail!("queued operation {} failed validation; retained for retry ({applied} applied)", op.mod_name);
                        }
                    };
                    let archive = std::path::Path::new(archive_path);
                    if !archive.exists() {
                        eprintln!("    Error: queued archive not found at {archive_path}");
                        anyhow::bail!("queued operation {} failed validation; retained for retry ({applied} applied)", op.mod_name);
                    }

                    let version_str =
                        crate::queue::extract_version_from_metadata(op.metadata.as_deref())
                            .unwrap_or_else(|| "unknown".to_string());
                    let mod_version_constraint =
                        metadata_str(op.metadata.as_deref(), "mod_version_constraint");

                    if let Err(e) = crate::ops::update_addon_from_archive(
                        &prepared,
                        &ctx.db,
                        &ctx.dirs,
                        &ctx.config,
                        installed.id,
                        version_id,
                        &version_str,
                        mod_version_constraint.as_deref(),
                        archive,
                    ) {
                        let remaining = pending.len() - applied - 1;
                        eprintln!("\n  Error: {e:#}");
                        eprintln!(
                            "  {applied} operation(s) applied, 1 failed, {remaining} remaining in queue."
                        );
                        return Err(e);
                    }
                }
                crate::db::users::QueueAction::Remove => {
                    if let Some(installed) = ctx.db.get_addon_by_forge_id(forge_addon_id)? {
                        if let Err(e) = crate::ops::remove_addon_by_id(
                            &prepared,
                            &ctx.db,
                            &ctx.dirs,
                            &ctx.config,
                            installed.id,
                        ) {
                            let remaining = pending.len() - applied - 1;
                            eprintln!("\n  Error: {e:#}");
                            eprintln!(
                                "  {applied} operation(s) applied, 1 failed, {remaining} remaining in queue."
                            );
                            return Err(e);
                        }
                        println!("    Removed {}", op.mod_name);
                    } else {
                        println!("    Skipped — {} not found in database", op.mod_name);
                        ctx.db.delete_pending_op(op.id)?;
                        continue;
                    }
                }
            }

            crate::queue::cleanup_queued_archive(op);
            ctx.db.delete_pending_op(op.id)?;
            applied += 1;
            continue;
        }

        match op.action {
            crate::db::users::QueueAction::Install => {
                let archive_path = match op.archive_path.as_deref() {
                    Some(p) => p,
                    None => {
                        eprintln!(
                            "    Error: queued install for {} has no archive_path",
                            op.mod_name
                        );
                        anyhow::bail!("queued operation {} failed validation; retained for retry ({applied} applied)", op.mod_name);
                    }
                };
                let archive = std::path::Path::new(archive_path);
                if !archive.exists() {
                    eprintln!("    Error: queued archive not found at {archive_path}");
                    anyhow::bail!("queued operation {} failed validation; retained for retry ({applied} applied)", op.mod_name);
                }

                let forge_mod_id = op.forge_mod_id;
                let version_id = op.forge_version_id;

                // Skip if already installed (dep may have been installed by a previous op)
                if let Some(fid) = forge_mod_id {
                    if ctx.db.get_mod_by_forge_id(fid)?.is_some() {
                        println!("    Skipped — already installed");
                        crate::queue::cleanup_queued_archive(op);
                        ctx.db.delete_pending_op(op.id)?;
                        applied += 1;
                        continue;
                    }
                }

                let version_str =
                    crate::queue::extract_version_from_metadata(op.metadata.as_deref())
                        .unwrap_or_else(|| "unknown".to_string());
                let source = crate::ops::ModSource::parse(&op.source)
                    .unwrap_or(crate::ops::ModSource::Forge);
                let queued_for = crate::queue::extract_queued_for(op.metadata.as_deref());

                let installed_db_id = match crate::ops::install_mod_from_archive(
                    &prepared,
                    &crate::ops::InstallRequest {
                        db: &ctx.db,
                        dirs: &ctx.dirs,
                        config: &ctx.config,
                        forge_mod_id,
                        version_id,
                        name: &op.mod_name,
                        slug: None,
                        version: &version_str,
                        archive_path: archive,
                        source,
                        source_url: op.source_url.as_deref(),
                        guid: None,
                    },
                ) {
                    Ok(db_id) => db_id,
                    Err(e) => {
                        let remaining = pending.len() - applied - 1;
                        eprintln!("\n  Error: {e:#}");
                        eprintln!(
                            "  {applied} operation(s) applied, 1 failed, {remaining} remaining in queue."
                        );
                        return Err(e);
                    }
                };

                // Record dependency edges: if this op was queued as a dep
                // (has queued_for), each entry is a parent forge_mod_id.
                for parent_forge_mod_id in &queued_for {
                    if let Ok(Some(parent)) = ctx.db.get_mod_by_forge_id(*parent_forge_mod_id) {
                        match ctx.db.insert_dependency(
                            parent.id,
                            Some(installed_db_id),
                            op.forge_mod_id,
                            Some(&op.mod_name),
                            None,
                        ) {
                            Ok(_) => {}
                            Err(rusqlite::Error::SqliteFailure(err, _))
                                if err.code == rusqlite::ffi::ErrorCode::ConstraintViolation => {}
                            Err(e) => {
                                tracing::warn!(
                                    parent_id = parent.id,
                                    dep_id = installed_db_id,
                                    err = %e,
                                    "failed to record dependency edge from queue"
                                );
                            }
                        }
                    }
                }

                println!("    Installed {} from {}", op.mod_name, op.source);
            }
            crate::db::users::QueueAction::Remove => {
                let forge_mod_id = op.forge_mod_id.expect("mod remove must have forge_mod_id");

                if let Some(installed) = ctx.db.get_mod_by_forge_id(forge_mod_id)? {
                    // Check reverse dependencies like interactive remove does
                    let reverse_deps =
                        crate::cli::remove::collect_all_reverse_deps(installed.id, ctx)?;
                    if !reverse_deps.is_empty() {
                        let names: Vec<&str> =
                            reverse_deps.iter().map(|m| m.name.as_str()).collect();
                        println!("    Also removing dependents: {}", names.join(", "));
                        for dep in reverse_deps.iter().rev() {
                            if let Err(e) =
                                crate::cli::remove::remove_single_mod(&prepared, dep, ctx)
                            {
                                let remaining = pending.len() - applied - 1;
                                eprintln!("\n  Error: {e:#}");
                                eprintln!(
                                    "  {applied} operation(s) applied, 1 failed, {remaining} remaining in queue."
                                );
                                return Err(e);
                            }
                        }
                    }
                    if let Err(e) =
                        crate::cli::remove::remove_single_mod(&prepared, &installed, ctx)
                    {
                        let remaining = pending.len() - applied - 1;
                        eprintln!("\n  Error: {e:#}");
                        eprintln!(
                            "  {applied} operation(s) applied, 1 failed, {remaining} remaining in queue."
                        );
                        return Err(e);
                    }
                    println!("    Removed {}", op.mod_name);
                } else {
                    println!("    Skipped — {} not found in database", op.mod_name);
                    ctx.db.delete_pending_op(op.id)?;
                    continue;
                }
            }
            crate::db::users::QueueAction::Update => {
                let forge_mod_id = match op.forge_mod_id {
                    Some(id) => id,
                    None => {
                        eprintln!("    Error: update op missing forge_mod_id");
                        anyhow::bail!("queued operation {} failed validation; retained for retry ({applied} applied)", op.mod_name);
                    }
                };
                let version_id = match op.forge_version_id {
                    Some(id) => id,
                    None => {
                        println!("    Skipped — mod not found or no version ID");
                        anyhow::bail!("queued operation {} failed validation; retained for retry ({applied} applied)", op.mod_name);
                    }
                };

                let installed = match ctx.db.get_mod_by_forge_id(forge_mod_id)? {
                    Some(m) => m,
                    None => {
                        println!("    Skipped — mod not found in database");
                        anyhow::bail!("queued operation {} failed validation; retained for retry ({applied} applied)", op.mod_name);
                    }
                };

                let archive_path = match op.archive_path.as_deref() {
                    Some(p) => p,
                    None => {
                        eprintln!(
                            "    Error: queued update for {} has no archive_path",
                            op.mod_name
                        );
                        anyhow::bail!("queued operation {} failed validation; retained for retry ({applied} applied)", op.mod_name);
                    }
                };
                let archive = std::path::Path::new(archive_path);
                if !archive.exists() {
                    eprintln!("    Error: queued archive not found at {archive_path}");
                    anyhow::bail!("queued operation {} failed validation; retained for retry ({applied} applied)", op.mod_name);
                }

                let version_str =
                    crate::queue::extract_version_from_metadata(op.metadata.as_deref())
                        .unwrap_or_else(|| "unknown".to_string());

                if let Err(e) = crate::ops::update_mod_from_archive(
                    &prepared,
                    &ctx.db,
                    &ctx.dirs,
                    &ctx.config,
                    installed.id,
                    Some(version_id),
                    &version_str,
                    archive,
                    None,
                ) {
                    let remaining = pending.len() - applied - 1;
                    eprintln!("\n  Error: {e:#}");
                    eprintln!(
                        "  {applied} operation(s) applied, 1 failed, {remaining} remaining in queue."
                    );
                    return Err(e);
                }
            }
        }

        crate::queue::cleanup_queued_archive(op);
        ctx.db.delete_pending_op(op.id)?;
        applied += 1;
    }

    Ok(applied)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::{config::Config, db::Database, dirs::QumaDirs, forge::client::ForgeClient};

    fn queue_context(dirs: QumaDirs) -> CliContext {
        CliContext {
            spt_info: crate::spt::detect::SptInfo {
                root: dirs.spt_server.clone(),
                spt_version: "4.0.0".into(),
                tarkov_version: "test".into(),
            },
            dirs,
            config: Config {
                server_port: Some(1),
                ..Config::default()
            },
            db: Database::open_in_memory().unwrap(),
            forge: ForgeClient::with_base_url("http://127.0.0.1:1".into()).unwrap(),
            container_mgr: None,
        }
    }

    #[tokio::test]
    async fn empty_cli_queue_ignores_busy_transition_and_consumers() {
        let root = tempfile::tempdir().unwrap();
        let dirs = QumaDirs::from_root(root.path().into());
        let footprint = dirs.headless_runtime(1).join("live-sentinel");
        std::fs::create_dir_all(footprint.parent().unwrap()).unwrap();
        std::fs::write(&footprint, b"live bytes").unwrap();
        let _transition = crate::server_transition::TransitionGuard::try_acquire(&dirs).unwrap();
        let _client = crate::headless::exclusions::PolicyOperationGuard::acquire(&dirs, 1).unwrap();
        let ctx = queue_context(dirs);

        let count = drain_all(&ctx).await.unwrap();

        assert_eq!(count, 0);
        assert_eq!(std::fs::read(footprint).unwrap(), b"live bytes");
        assert!(ctx.db.list_pending_updates().unwrap().is_empty());
        assert!(
            !ctx.dirs.mod_overlay().exists(),
            "empty queue must not prepare or create publication layers"
        );
    }

    #[tokio::test]
    async fn empty_cli_queue_rechecks_under_transition_without_preparing_consumers() {
        let root = tempfile::tempdir().unwrap();
        let dirs = QumaDirs::from_root(root.path().into());
        std::fs::create_dir_all(dirs.headless_runtime(1)).unwrap();
        let guard = crate::server_transition::TransitionGuard::try_acquire(&dirs).unwrap();
        let _client = crate::headless::exclusions::PolicyOperationGuard::acquire(&dirs, 1).unwrap();
        let ctx = queue_context(dirs);
        assert_eq!(drain_all_under_transition(&ctx, guard).await.unwrap(), 0);
        assert!(!ctx.dirs.mod_overlay().exists());
    }

    #[tokio::test]
    async fn busy_cli_queue_retains_archive_metadata_pending_marker_and_inventory() {
        use crate::db::users::{InsertPendingOp, QueueAction};
        for client_busy in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let dirs = QumaDirs::from_root(root.path().into());
            let ctx = queue_context(dirs.clone());
            let id = ctx
                .db
                .insert_mod(Some(800), Some(1), "Queued", None, "1", "forge", None, None)
                .unwrap();
            let relative = "BepInEx/plugins/Queued.dll";
            let shared = dirs.mod_overlay().join(relative);
            std::fs::create_dir_all(shared.parent().unwrap()).unwrap();
            std::fs::write(&shared, b"current bytes").unwrap();
            ctx.db
                .insert_file(id, relative, Some("current-hash"), Some(13))
                .unwrap();
            ctx.db
                .insert_pending_update(id, 2, "2", "[]", "[]")
                .unwrap();
            std::fs::create_dir_all(dirs.queue_dir()).unwrap();
            let archive = dirs.queue_dir().join("download.zip");
            std::fs::write(&archive, b"staged archive").unwrap();
            let metadata = r#"{"version":"2","queued_for":[42]}"#;
            let op = ctx
                .db
                .insert_pending_op(&InsertPendingOp {
                    action: QueueAction::Update,
                    forge_mod_id: Some(800),
                    forge_version_id: Some(2),
                    mod_name: "Queued",
                    metadata: Some(metadata),
                    queued_by: Some("admin"),
                    item_type: "mod",
                    forge_addon_id: None,
                    archive_path: Some(archive.to_str().unwrap()),
                    source: "forge",
                    source_url: None,
                })
                .unwrap();
            let _transition = if client_busy {
                None
            } else {
                Some(crate::server_transition::TransitionGuard::try_acquire(&dirs).unwrap())
            };
            let _client = if client_busy {
                Some(crate::headless::exclusions::PolicyOperationGuard::acquire(&dirs, 1).unwrap())
            } else {
                None
            };

            let error = drain_all(&ctx).await.unwrap_err();

            assert!(
                format!("{error:#}").contains("busy"),
                "unexpected refusal: {error:#}"
            );
            assert_eq!(std::fs::read(&archive).unwrap(), b"staged archive");
            assert_eq!(std::fs::read(&shared).unwrap(), b"current bytes");
            let pending = ctx.db.list_pending_ops().unwrap();
            assert_eq!(pending.len(), 1);
            assert_eq!(pending[0].id, op);
            assert_eq!(pending[0].metadata.as_deref(), Some(metadata));
            assert_eq!(pending[0].archive_path.as_deref(), archive.to_str());
            assert_eq!(ctx.db.list_pending_updates().unwrap().len(), 1);
            let files = ctx.db.get_files_for_mod(id).unwrap();
            assert_eq!(files.len(), 1);
            assert_eq!(files[0].file_path, relative);
            assert_eq!(files[0].file_hash.as_deref(), Some("current-hash"));
            assert_eq!(ctx.db.get_mod(id).unwrap().unwrap().version, "1");
        }
    }
}
