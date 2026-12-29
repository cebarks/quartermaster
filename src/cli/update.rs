use anyhow::{Context, Result};

use crate::db::mods::InstalledMod;

use super::common::{confirm, resolve_installed_mod, CliContext};

pub async fn run(mod_ref: Option<&str>, force: bool, addon: bool, ctx: &CliContext) -> Result<()> {
    // If --addon flag is set, use addon update flow
    if addon {
        let addon_ref = mod_ref.ok_or_else(|| {
            anyhow::anyhow!(
                "addon reference required for --addon flag (e.g., `quma update --addon <name>`)"
            )
        })?;
        return run_addon_update(addon_ref, force, ctx).await;
    }
    // Spec: `quma update` drains pending operations before checking for updates
    let pending = ctx.db.list_pending_ops()?;
    if !pending.is_empty() {
        let running = crate::server_detect::is_server_running(
            &ctx.config,
            &ctx.dirs,
            ctx.container_mgr.as_ref(),
        )
        .await?;
        if running && !force {
            anyhow::bail!(
                "{} pending operation(s) queued — stop the server first or use --force.\n\
                 Stop the server and retry, or use --force.",
                pending.len()
            );
        }
        println!(
            "Draining {} pending operation(s) before checking updates...",
            pending.len()
        );
        crate::cli::apply::drain_automatic(ctx).await?;
    }

    let mods_to_check: Vec<InstalledMod> = match mod_ref {
        Some(r) => vec![resolve_installed_mod(r, ctx)?],
        None => {
            let all = ctx.db.list_mods()?;
            if ctx.config.update_disabled_mods {
                all
            } else {
                all.into_iter().filter(|m| !m.disabled).collect()
            }
        }
    };

    if mods_to_check.is_empty() {
        println!("No mods installed. Use `quma install` to install mods.");
        return Ok(());
    }

    let check_list: Vec<(i64, String)> = mods_to_check
        .iter()
        .filter_map(|m| m.forge_mod_id.map(|id| (id, m.version.clone())))
        .collect();

    let results = ctx
        .forge
        .check_updates(&check_list, &ctx.spt_info.spt_version)
        .await?;

    if results.updates.is_empty() {
        println!("All mods are up to date.");
        report_non_updatable(&results, &mods_to_check, &ctx.spt_info.spt_version);
        return Ok(());
    }

    display_update_plan(&results.updates, &mods_to_check);

    if !confirm("Proceed with updates?")? {
        println!("Update cancelled.");
        return Ok(());
    }

    if crate::queue::should_queue(&ctx.config, force, &ctx.dirs, ctx.container_mgr.as_ref()).await?
    {
        let queue_dir = ctx.dirs.queue_dir();
        std::fs::create_dir_all(&queue_dir)?;

        // Pre-resolve dependencies for all updates in a single API call
        let dep_pairs: Vec<(String, String)> = results
            .updates
            .iter()
            .filter_map(|u| {
                let installed = mods_to_check
                    .iter()
                    .find(|m| m.forge_mod_id == Some(u.current_version.mod_id));
                installed.map(|m| {
                    (
                        m.forge_mod_id.expect("filtered").to_string(),
                        u.recommended_version.version.clone(),
                    )
                })
            })
            .collect();

        let dep_pair_refs: Vec<(&str, &str)> = dep_pairs
            .iter()
            .map(|(id, ver)| (id.as_str(), ver.as_str()))
            .collect();

        let dependency_groups = ctx
            .forge
            .get_dependency_groups(&dep_pair_refs, &ctx.spt_info.spt_version)
            .await?;

        // Each update (+ its deps) is collected and batch-inserted per mod.
        // If any single update's downloads fail, that update is skipped
        // (archives cleaned up), but other updates proceed.
        let mut queued_count = 0;
        for update in &results.updates {
            let installed = mods_to_check
                .iter()
                .find(|m| m.forge_mod_id == Some(update.current_version.mod_id));
            if let Some(m) = installed {
                let forge_mod_id = m.forge_mod_id.expect("forge mod in update path");

                struct StagedUpdateOp {
                    action: crate::db::users::QueueAction,
                    forge_mod_id: Option<i64>,
                    forge_version_id: Option<i64>,
                    mod_name: String,
                    metadata: String,
                    archive_path: crate::queue::QueueArchive,
                    source_url: String,
                }
                let mut staged: Vec<StagedUpdateOp> = Vec::new();
                let mut downloaded: Vec<crate::queue::QueueArchive> = Vec::new();
                let mut reused = Vec::new();

                let stage_result: anyhow::Result<()> = async {
                    // Resolve download URL for the target version
                    let versions = ctx.forge.get_versions(forge_mod_id, None).await?;
                    let version = versions
                        .iter()
                        .find(|v| v.id == update.recommended_version.id)
                        .ok_or_else(|| anyhow::anyhow!("version not found"))?;
                    let download_url = version
                        .link
                        .as_deref()
                        .ok_or_else(|| anyhow::anyhow!("no download link"))?;

                    // Resolve deps for new version (already pre-fetched above)
                    anyhow::ensure!(
                        version.version == update.recommended_version.version,
                        "selected update version label changed"
                    );
                    let dep_nodes = dependency_groups
                        .get(&format!("{}:{}", forge_mod_id, version.version))
                        .context("missing exact root dependency evidence")?;
                    let pins = crate::queue::pins::capture(forge_mod_id, version.id, dep_nodes)?;
                    let mut deps_to_install = Vec::new();
                    let mut skipped = Vec::new();
                    crate::cli::install::collect_deps_to_install(
                        dep_nodes,
                        &ctx.db,
                        &mut deps_to_install,
                        &mut skipped,
                    )?;

                    // Download deps
                    for dep in &deps_to_install {
                        if ctx.db.pending_for_policy(
                            &format!("mod:forge:{}", dep.mod_id),
                            crate::db::users::QueueAction::Install,
                            crate::db::queue_review::ReviewPolicy::CliAutomatic,
                        )? {
                            let op = ctx
                                .db
                                .get_pending_op_by_forge_id(
                                    dep.mod_id,
                                    crate::db::users::QueueAction::Install,
                                )?
                                .context("queued dependency disappeared")?;
                            reused.push(crate::queue::stage::PreparedReuse::capture(
                                op,
                                dep.version_id,
                                &dep.version,
                                &crate::queue::pins::metadata("{}", dep.mod_id, &pins)?,
                            )?);
                            continue;
                        }
                        let dep_versions = ctx.forge.get_versions(dep.mod_id, None).await?;
                        let dep_ver = dep_versions
                            .iter()
                            .find(|v| v.id == dep.version_id)
                            .context("selected dependency version missing")?;
                        anyhow::ensure!(
                            dep_ver.version == dep.version,
                            "selected dependency version label changed"
                        );
                        let dep_url = dep_ver
                            .link
                            .as_deref()
                            .context("selected dependency archive missing")?;
                        let ts = chrono::Utc::now().format("%Y%m%d%H%M%S");
                        let dep_mod = ctx.forge.get_mod(dep.mod_id, false).await?;
                        let dep_slug = dep_mod.slug.as_deref().unwrap_or(&dep.name);
                        let ext = crate::queue::archive_extension(dep_url);
                        let dep_dest = crate::queue::reserve_queue_archive(
                            &queue_dir.join(format!("{ts}-{dep_slug}.{ext}")),
                        )?;
                        println!("    Downloading dependency: {} v{}", dep.name, dep.version);
                        ctx.forge.download_file(dep_url, &dep_dest).await?;
                        downloaded.push(dep_dest.clone());

                        let dep_metadata = crate::queue::pins::metadata(
                            &crate::queue::build_dep_metadata(&dep.version, forge_mod_id),
                            dep.mod_id,
                            &pins,
                        )?;
                        staged.push(StagedUpdateOp {
                            action: crate::db::users::QueueAction::Install,
                            forge_mod_id: Some(dep.mod_id),
                            forge_version_id: Some(dep.version_id),
                            mod_name: dep.name.clone(),
                            metadata: dep_metadata,
                            archive_path: dep_dest,
                            source_url: dep_url.to_string(),
                        });
                    }

                    // Download main mod
                    let timestamp = chrono::Utc::now().format("%Y%m%d%H%M%S");
                    let slug = m.slug.as_deref().unwrap_or("mod");
                    let ext = crate::queue::archive_extension(download_url);
                    let dest = crate::queue::reserve_queue_archive(
                        &queue_dir.join(format!("{timestamp}-{slug}.{ext}")),
                    )?;
                    println!("  Downloading {} v{}...", m.name, version.version);
                    ctx.forge.download_file(download_url, &dest).await?;
                    downloaded.push(dest.clone());

                    let update_metadata = crate::queue::pins::metadata(
                        &crate::queue::build_metadata(&version.version, None),
                        forge_mod_id,
                        &pins,
                    )?;
                    staged.push(StagedUpdateOp {
                        action: crate::db::users::QueueAction::Update,
                        forge_mod_id: Some(forge_mod_id),
                        forge_version_id: Some(update.recommended_version.id),
                        mod_name: m.name.clone(),
                        metadata: update_metadata,
                        archive_path: dest,
                        source_url: download_url.to_string(),
                    });

                    Ok(())
                }
                .await;

                if let Err(e) = stage_result {
                    for path in &downloaded {
                        let _ = std::fs::remove_file(path);
                    }
                    tracing::error!(mod_name = %m.name, err = %e, "failed to stage update, skipping");
                    continue;
                }

                let artifacts = staged
                    .iter()
                    .map(|op| op.archive_path.capture_artifact())
                    .collect::<std::io::Result<Vec<_>>>()?;
                let _guard = crate::server_transition::acquire(&ctx.dirs).await?;
                // Publish only while excluded from direct mutations and Apply.
                let admitted: anyhow::Result<()> = (|| {
                    let tx = rusqlite::Transaction::new_unchecked(
                        ctx.db.conn(),
                        rusqlite::TransactionBehavior::Immediate,
                    )?;
                    for (op, artifact) in staged.iter().zip(&artifacts) {
                        ctx.db.insert_pending_op_captured(
                            &crate::db::users::InsertPendingOp {
                                origin: "cli",
                                review_policy: crate::db::queue_review::ReviewPolicy::CliAutomatic,
                                action: op.action,
                                forge_mod_id: op.forge_mod_id,
                                forge_version_id: op.forge_version_id,
                                mod_name: &op.mod_name,
                                metadata: Some(&op.metadata),
                                queued_by: None,
                                item_type: "mod",
                                forge_addon_id: None,
                                archive_path: Some(
                                    op.archive_path.to_str().expect("valid UTF-8 path"),
                                ),
                                source: "forge",
                                source_url: Some(&op.source_url),
                            },
                            Some(artifact),
                        )?;
                    }
                    for reused in reused {
                        reused.validate(&ctx.db)?;
                        ctx.db.link_pending_dependency(
                            reused
                                .op
                                .forge_mod_id
                                .context("missing dependency identity")?,
                            reused
                                .op
                                .forge_version_id
                                .context("missing dependency version")?,
                            forge_mod_id,
                            crate::db::queue_review::ReviewPolicy::CliAutomatic,
                        )?;
                    }
                    tx.commit()?;
                    Ok(())
                })();
                if let Err(error) = admitted {
                    for path in &downloaded {
                        let _ = std::fs::remove_file(path);
                    }
                    return Err(error);
                }
                queued_count += 1;
            }
        }
        println!(
            "Server is running — {} update(s) queued. They will be applied on next server restart.",
            queued_count
        );
        return Ok(());
    }

    super::common::warn_if_forcing_while_running(force, ctx).await?;

    let mut updated_count = 0;
    for update in &results.updates {
        if apply_single_update(update, &mods_to_check, ctx).await? {
            updated_count += 1;
        }
    }

    println!("\n{} mod(s) updated.", updated_count);
    Ok(())
}

fn report_non_updatable(
    results: &crate::forge::models::UpdatesResponseData,
    mods: &[InstalledMod],
    spt_version: &str,
) {
    if !results.blocked_updates.is_empty() {
        println!(
            "  {} mod(s) blocked (dependency conflict)",
            results.blocked_updates.len()
        );
    }

    for incompat in &results.incompatible_with_spt {
        println!(
            "  {} — incompatible with SPT {}",
            mod_name_for_id(mods, incompat.mod_id),
            spt_version
        );
    }
}

fn display_update_plan(updates: &[crate::forge::models::UpdateEntry], mods: &[InstalledMod]) {
    println!("Updates available:");
    for update in updates {
        println!(
            "  {} — {} → {}",
            mod_name_for_id(mods, update.current_version.mod_id),
            update.current_version.version,
            update.recommended_version.version
        );
    }
}

/// Download, extract, and swap files for a specific version.
/// Used by both the interactive `update` command and `apply::drain_automatic`.
pub async fn apply_update_by_version(
    ctx: &CliContext,
    installed: &InstalledMod,
    target_version_id: i64,
) -> Result<bool> {
    let claim = CliUpdateClaim::capture_mod(ctx, installed.id)?;
    anyhow::ensure!(
        claim.owner.id == Some(installed.id)
            && claim.owner.forge_id == installed.forge_mod_id
            && claim.owner.version == installed.version,
        "stale update: installed mod changed before download"
    );
    let versions = ctx
        .forge
        .get_versions(
            installed.forge_mod_id.expect("forge mod in update path"),
            None,
        )
        .await?;
    let version_info = match versions.iter().find(|v| v.id == target_version_id) {
        Some(v) => v,
        None => {
            println!(
                "    Skipping {} — version {} not found",
                installed.name, target_version_id
            );
            return Ok(false);
        }
    };

    let download_url = match &version_info.link {
        Some(url) => url.clone(),
        None => {
            println!(
                "    Skipping {} — no download link for v{}",
                installed.name, version_info.version
            );
            return Ok(false);
        }
    };

    println!(
        "  Updating {} to v{}...",
        installed.name, version_info.version
    );

    let tmp_dir = tempfile::tempdir()?;
    let archive_path = tmp_dir.path().join("mod.zip");
    ctx.forge
        .download_file(&download_url, &archive_path)
        .await?;

    let guard = crate::server_transition::acquire(&ctx.dirs).await?;
    let prepared = crate::server_transition::prepare_update(
        guard,
        &ctx.config,
        &ctx.dirs,
        ctx.container_mgr.as_ref(),
        None,
    )
    .await?;
    claim.revalidate_mod(ctx, installed.id)?;
    crate::ops::update_mod_from_archive(
        &prepared,
        &ctx.db,
        &ctx.dirs,
        &ctx.config,
        installed.id,
        Some(target_version_id),
        &version_info.version,
        &archive_path,
        None,
    )?;

    let file_count = ctx.db.get_files_for_mod(installed.id)?.len();
    println!("    Updated {} files for {}", file_count, installed.name);

    // Re-fetch the mod to get the updated version for compatibility check
    let updated_mod = ctx
        .db
        .get_mod(installed.id)?
        .expect("mod must exist after update");

    // Check for incompatible addons after parent mod update
    check_addon_compatibility_after_update(ctx, &updated_mod).await?;

    Ok(true)
}

#[derive(Clone)]
struct CliUpdateClaim {
    owner: crate::headless::publication::MetadataOwner,
    parent: Option<crate::headless::publication::MetadataOwner>,
    spt_version: String,
    runtime_layout: String,
}

impl CliUpdateClaim {
    fn capture_mod(ctx: &CliContext, id: i64) -> Result<Self> {
        let (owner, files) = ctx.db.read_snapshot(|| {
            let owner = ctx
                .db
                .get_mod(id)?
                .ok_or(rusqlite::Error::QueryReturnedNoRows)?;
            Ok((owner, ctx.db.get_files_for_mod(id)?))
        })?;
        Self::capture(crate::ops::metadata_mod(&owner, &files), None, ctx)
    }

    fn capture_addon(ctx: &CliContext, id: i64) -> Result<Self> {
        let (owner, files, parent, parent_files) = ctx.db.read_snapshot(|| {
            let owner = ctx
                .db
                .get_addon(id)?
                .ok_or(rusqlite::Error::QueryReturnedNoRows)?;
            let files = ctx.db.get_files_for_addon(id)?;
            let parent = ctx
                .db
                .get_mod(owner.parent_mod_id)?
                .ok_or(rusqlite::Error::QueryReturnedNoRows)?;
            let parent_files = ctx.db.get_files_for_mod(parent.id)?;
            Ok((owner, files, parent, parent_files))
        })?;
        Self::capture(
            crate::ops::metadata_addon(&owner, &files),
            Some(crate::ops::metadata_mod(&parent, &parent_files)),
            ctx,
        )
    }

    fn capture(
        owner: crate::headless::publication::MetadataOwner,
        parent: Option<crate::headless::publication::MetadataOwner>,
        ctx: &CliContext,
    ) -> Result<Self> {
        Ok(Self {
            owner,
            parent,
            spt_version: crate::spt::detect::read_spt_version(&ctx.dirs.spt_server)?.spt_version,
            runtime_layout: format!(
                "{:?}",
                crate::spt::layout::detect_layout(&ctx.dirs.spt_server)?
            ),
        })
    }

    fn revalidate_mod(&self, ctx: &CliContext, id: i64) -> Result<()> {
        let current = Self::capture_mod(ctx, id)?;
        anyhow::ensure!(
            current.owner == self.owner
                && current.spt_version == self.spt_version
                && current.runtime_layout == self.runtime_layout,
            "stale update: mod ownership, file claims, SPT version, or runtime layout changed during download"
        );
        Ok(())
    }

    fn revalidate_addon(&self, ctx: &CliContext, id: i64) -> Result<()> {
        let current = Self::capture_addon(ctx, id)?;
        anyhow::ensure!(
            current.owner == self.owner
                && current.parent == self.parent
                && current.spt_version == self.spt_version
                && current.runtime_layout == self.runtime_layout,
            "stale update: addon, parent, constraint, file claims, SPT version, or runtime layout changed during download"
        );
        Ok(())
    }
}

async fn check_addon_compatibility_after_update(
    ctx: &CliContext,
    parent_mod: &InstalledMod,
) -> Result<()> {
    let child_addons = ctx.db.list_addons_for_mod(parent_mod.id)?;
    if child_addons.is_empty() {
        return Ok(());
    }

    for addon in &child_addons {
        if let Some(constraint) = &addon.mod_version_constraint {
            if !super::common::version_satisfies_constraint(&parent_mod.version, constraint) {
                tracing::warn!(
                    "Addon {} (constraint '{}') does not match parent mod version '{}'",
                    addon.name,
                    constraint,
                    parent_mod.version
                );
            }
        }
    }

    Ok(())
}

async fn run_addon_update(addon_ref: &str, force: bool, ctx: &CliContext) -> Result<()> {
    use super::common::resolve_installed_addon;

    let installed = resolve_installed_addon(addon_ref, ctx)?;
    let claim = CliUpdateClaim::capture_addon(ctx, installed.id)?;
    anyhow::ensure!(
        claim.owner.id == Some(installed.id)
            && claim.owner.forge_id == Some(installed.forge_addon_id)
            && claim.owner.version == installed.version,
        "stale update: installed addon changed before download"
    );
    println!("Checking for updates to {}...", installed.name);

    let versions = ctx
        .forge
        .get_addon_versions(installed.forge_addon_id)
        .await?;

    if versions.is_empty() {
        println!("No versions available for {}", installed.name);
        return Ok(());
    }

    // Find the latest version
    let latest = versions
        .into_iter()
        .next()
        .ok_or_else(|| anyhow::anyhow!("no versions available"))?;

    // Check if update is available
    if latest.id == installed.forge_version_id {
        println!(
            "{} is already up to date (v{})",
            installed.name, installed.version
        );
        return Ok(());
    }

    println!(
        "Update available: {} → {}",
        installed.version, latest.version
    );

    if !confirm("Proceed with update?")? {
        println!("Update cancelled.");
        return Ok(());
    }

    if crate::queue::should_queue(&ctx.config, force, &ctx.dirs, ctx.container_mgr.as_ref()).await?
    {
        let queue_dir = ctx.dirs.queue_dir();
        std::fs::create_dir_all(&queue_dir)?;

        let download_url = latest
            .link
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("no download link for addon update"))?;
        let timestamp = chrono::Utc::now().format("%Y%m%d%H%M%S");
        let slug = installed.slug.as_deref().unwrap_or("addon");
        let ext = crate::queue::archive_extension(download_url);
        let dest = crate::queue::reserve_queue_archive(
            &queue_dir.join(format!("{timestamp}-{slug}.{ext}")),
        )?;
        println!("  Downloading {} v{}...", installed.name, latest.version);
        ctx.forge.download_file(download_url, &dest).await?;

        // Resolve parent_forge_mod_id from the installed addon's parent mod
        let parent_mod = ctx.db.get_mod(installed.parent_mod_id)?.ok_or_else(|| {
            anyhow::anyhow!(
                "parent mod (DB ID {}) not found for addon {}",
                installed.parent_mod_id,
                installed.name
            )
        })?;
        let parent_forge_mod_id = parent_mod
            .forge_mod_id
            .ok_or_else(|| anyhow::anyhow!("parent mod {} has no forge_mod_id", parent_mod.name))?;

        let metadata = serde_json::json!({
            "version": latest.version,
            "parent_forge_mod_id": parent_forge_mod_id,
        })
        .to_string();

        let artifact = dest.capture_artifact()?;
        let _guard = crate::server_transition::acquire(&ctx.dirs).await?;
        ctx.db.insert_pending_op_captured(
            &crate::db::users::InsertPendingOp {
                origin: "cli",
                review_policy: crate::db::queue_review::ReviewPolicy::CliAutomatic,
                action: crate::db::users::QueueAction::Update,
                forge_mod_id: None,
                forge_version_id: Some(latest.id),
                mod_name: &installed.name,
                metadata: Some(&metadata),
                queued_by: None,
                item_type: "addon",
                forge_addon_id: Some(installed.forge_addon_id),
                archive_path: Some(dest.to_str().expect("valid UTF-8 path")),
                source: "forge",
                source_url: Some(download_url),
            },
            Some(&artifact),
        )?;
        println!(
            "Server is running — operation queued. It will be applied on next server restart."
        );
        return Ok(());
    }

    super::common::warn_if_forcing_while_running(force, ctx).await?;

    // Download and update
    let download_url = latest
        .link
        .as_deref()
        .ok_or_else(|| anyhow::anyhow!("no download URL for addon version"))?;

    println!("Downloading {} v{}...", installed.name, latest.version);
    let tmp_dir = tempfile::tempdir()?;
    let archive_path = tmp_dir.path().join("addon.zip");
    ctx.forge.download_file(download_url, &archive_path).await?;

    let guard = crate::server_transition::acquire(&ctx.dirs).await?;
    let prepared = crate::server_transition::prepare_update(
        guard,
        &ctx.config,
        &ctx.dirs,
        ctx.container_mgr.as_ref(),
        None,
    )
    .await?;
    claim.revalidate_addon(ctx, installed.id)?;
    crate::ops::update_addon_from_archive(
        &prepared,
        &ctx.db,
        &ctx.dirs,
        &ctx.config,
        installed.id,
        latest.id,
        &latest.version,
        latest.mod_version_constraint.as_deref(),
        &archive_path,
    )?;

    println!("\n{} updated to v{}", installed.name, latest.version);
    Ok(())
}

async fn apply_single_update(
    update: &crate::forge::models::UpdateEntry,
    mods: &[InstalledMod],
    ctx: &CliContext,
) -> Result<bool> {
    let installed = mods
        .iter()
        .find(|m| m.forge_mod_id == Some(update.current_version.mod_id))
        .ok_or_else(|| {
            anyhow::anyhow!(
                "update result references unknown mod ID {}",
                update.current_version.mod_id
            )
        })?;

    apply_update_by_version(ctx, installed, update.recommended_version.id).await
}

fn mod_name_for_id(mods: &[InstalledMod], forge_mod_id: i64) -> &str {
    mods.iter()
        .find(|m| m.forge_mod_id == Some(forge_mod_id))
        .map(|m| m.name.as_str())
        .unwrap_or("unknown")
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn mod_name_for_id_finds_match() {
        let mods = vec![InstalledMod {
            id: 1,
            forge_mod_id: Some(100),
            forge_version_id: Some(200),
            name: "TestMod".to_string(),
            slug: None,
            version: "1.0.0".to_string(),
            installed_at: "2025-01-01".to_string(),
            updated_at: None,
            disabled: false,
            source: "forge".to_string(),
            source_url: None,
            group_id: None,
            guid: None,
        }];

        assert_eq!(mod_name_for_id(&mods, 100), "TestMod");
    }

    #[test]
    fn mod_name_for_id_returns_unknown_on_miss() {
        let mods: Vec<InstalledMod> = vec![];
        assert_eq!(mod_name_for_id(&mods, 999), "unknown");
    }
}
