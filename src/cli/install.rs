mod direct;

use anyhow::{bail, Context, Result};

use crate::config::Config;
use crate::db::Database;
use crate::dirs::QumaDirs;
use crate::forge::client::ForgeClient;
use crate::forge::models::{DependencyNode, FikaCompat, ForgeVersion};
use crate::spt::mods::{detect_mod_type, ModType};

use super::common::{confirm, resolve_mod, CliContext};

/// A dependency that needs to be installed.
pub(crate) struct PendingInstall {
    pub(crate) mod_id: i64,
    pub(crate) version_id: i64,
    pub(crate) name: String,
    pub(crate) version: String,
}

pub async fn run(
    mod_ref: &str,
    version: Option<&str>,
    name: Option<&str>,
    force: bool,
    addon: bool,
    ctx: &CliContext,
) -> Result<()> {
    // If --addon flag is set, use addon install flow
    if addon {
        return run_addon_install(mod_ref, version, force, ctx).await;
    }

    // Detect URLs and file paths before falling through to Forge resolution
    if is_url(mod_ref) {
        return install_from_url(mod_ref, name, force, ctx).await;
    }

    if is_file_path(mod_ref) {
        return install_from_file(mod_ref, name, force, ctx).await;
    }

    let forge_mod = resolve_mod(&ctx.forge, mod_ref).await?;
    println!("Found: {} (ID: {})", forge_mod.name, forge_mod.id);

    if let Some(existing) = ctx.db.get_mod_by_forge_id(forge_mod.id)? {
        bail!(
            "{} is already installed (version {}). Use `quma update` to update it.",
            existing.name,
            existing.version
        );
    }

    let selected_version = pick_version(ctx, &forge_mod, version).await?;
    check_fika_compat(&forge_mod.name, &selected_version)?;

    let (to_install, skipped_conflicts, dep_nodes) =
        resolve_deps(ctx, &forge_mod, &selected_version).await?;
    display_install_plan(
        &forge_mod.name,
        &selected_version.version,
        &to_install,
        &skipped_conflicts,
    );

    if !confirm("Proceed with installation?")? {
        println!("Installation cancelled.");
        return Ok(());
    }

    if crate::queue::should_queue(&ctx.config, force, &ctx.dirs, ctx.container_mgr.as_ref()).await?
    {
        // Pre-download archive and deps to queue dir.
        // Collect-then-batch-insert: download all archives first, then insert
        // all DB rows in a single transaction. On download failure, clean up
        // archives and return error — DB never touched.
        let queue_dir = ctx.dirs.queue_dir();
        std::fs::create_dir_all(&queue_dir)?;

        struct StagedCliOp {
            forge_mod_id: Option<i64>,
            forge_version_id: Option<i64>,
            mod_name: String,
            metadata: String,
            archive_path: crate::queue::QueueArchive,
            source_url: String,
        }
        let mut staged: Vec<StagedCliOp> = Vec::new();
        let mut downloaded: Vec<crate::queue::QueueArchive> = Vec::new();
        let mut reused = Vec::new();
        let pins = crate::queue::pins::capture(forge_mod.id, selected_version.id, &dep_nodes)?;
        let main_metadata = crate::queue::pins::metadata(
            &crate::queue::build_metadata(&selected_version.version, None),
            forge_mod.id,
            &pins,
        )?;
        let retained_root = ctx
            .db
            .get_pending_op_by_forge_id(forge_mod.id, crate::db::users::QueueAction::Install)?
            .map(|op| {
                crate::queue::stage::PreparedReuse::capture(
                    op,
                    selected_version.id,
                    &selected_version.version,
                    &main_metadata,
                )
            })
            .transpose()?;

        let stage_result: anyhow::Result<()> = async {
            // The response may include the root node; it is staged once below.
            let mut visited = std::collections::HashSet::from([forge_mod.id]);
            for dep in &to_install {
                if !visited.insert(dep.mod_id) {
                    continue;
                }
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
                    .ok_or_else(|| anyhow::anyhow!("dep version not found for {}", dep.name))?;
                let dep_url = dep_ver
                    .link
                    .as_deref()
                    .ok_or_else(|| anyhow::anyhow!("no download link for dep {}", dep.name))?;

                let timestamp = chrono::Utc::now().format("%Y%m%d%H%M%S");
                let dep_mod = ctx.forge.get_mod(dep.mod_id, false).await?;
                let dep_slug = dep_mod.slug.as_deref().unwrap_or(&dep.name);
                let ext = crate::queue::archive_extension(dep_url);
                let dest = crate::queue::reserve_queue_archive(
                    &queue_dir.join(format!("{timestamp}-{dep_slug}.{ext}")),
                )?;
                println!("  Downloading dependency: {} v{}", dep.name, dep.version);
                ctx.forge.download_file(dep_url, &dest).await?;
                downloaded.push(dest.clone());

                let dep_metadata = crate::queue::pins::metadata(
                    &crate::queue::build_dep_metadata(&dep.version, forge_mod.id),
                    dep.mod_id,
                    &pins,
                )?;
                staged.push(StagedCliOp {
                    forge_mod_id: Some(dep.mod_id),
                    forge_version_id: Some(dep.version_id),
                    mod_name: dep.name.clone(),
                    metadata: dep_metadata,
                    archive_path: dest,
                    source_url: dep_url.to_string(),
                });
            }

            // Download main mod
            let download_url = selected_version.link.as_deref().ok_or_else(|| {
                anyhow::anyhow!(
                    "no download link for {} v{}",
                    forge_mod.name,
                    selected_version.version
                )
            })?;
            let timestamp = chrono::Utc::now().format("%Y%m%d%H%M%S");
            let slug = forge_mod.slug.as_deref().unwrap_or("mod");
            let ext = crate::queue::archive_extension(download_url);
            let dest = crate::queue::reserve_queue_archive(
                &queue_dir.join(format!("{timestamp}-{slug}.{ext}")),
            )?;
            println!(
                "  Downloading {} v{}...",
                forge_mod.name, selected_version.version
            );
            ctx.forge.download_file(download_url, &dest).await?;
            downloaded.push(dest.clone());

            staged.push(StagedCliOp {
                forge_mod_id: Some(forge_mod.id),
                forge_version_id: Some(selected_version.id),
                mod_name: forge_mod.name.clone(),
                metadata: main_metadata,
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
            return Err(e);
        }

        // All downloads succeeded — batch-insert in a single transaction
        let dep_count = staged.len().saturating_sub(1);
        let admitted: anyhow::Result<()> = async {
            let artifacts = staged
                .iter()
                .map(|op| op.archive_path.capture_artifact())
                .collect::<std::io::Result<Vec<_>>>()?;
            let _guard = crate::server_transition::acquire(&ctx.dirs).await?;
            let tx = rusqlite::Transaction::new_unchecked(
                ctx.db.conn(),
                rusqlite::TransactionBehavior::Immediate,
            )?;
            for (op, artifact) in staged.iter().zip(&artifacts) {
                ctx.db.admit_forge_install_captured(
                    &crate::db::users::InsertPendingOp {
                        origin: "cli",
                        review_policy: crate::db::queue_review::ReviewPolicy::CliAutomatic,
                        action: crate::db::users::QueueAction::Install,
                        forge_mod_id: op.forge_mod_id,
                        forge_version_id: op.forge_version_id,
                        mod_name: &op.mod_name,
                        metadata: Some(&op.metadata),
                        queued_by: None,
                        item_type: "mod",
                        forge_addon_id: None,
                        archive_path: Some(op.archive_path.to_str().expect("valid UTF-8 path")),
                        source: "forge",
                        source_url: Some(&op.source_url),
                    },
                    artifact,
                    retained_root
                        .as_ref()
                        .filter(|retained| retained.op.forge_mod_id == op.forge_mod_id),
                )?;
            }
            for reused in &reused {
                reused.validate(&ctx.db)?;
                ctx.db.link_pending_dependency(
                    reused.op.forge_mod_id.context("missing reused identity")?,
                    reused.op.forge_version_id.context("missing reused pin")?,
                    forge_mod.id,
                    crate::db::queue_review::ReviewPolicy::CliAutomatic,
                )?;
            }
            tx.commit()?;
            Ok(())
        }
        .await;
        if let Err(error) = admitted {
            for path in &downloaded {
                let _ = std::fs::remove_file(path);
            }
            return Err(error);
        }
        let pending = ctx.db.list_pending_ops()?;
        for path in &downloaded {
            if !pending
                .iter()
                .any(|op| op.archive_path.as_deref() == path.to_str())
            {
                let _ = std::fs::remove_file(path);
            }
        }

        if dep_count > 0 {
            println!(
                "Server is running — operation queued (+ {} dependency/ies).",
                dep_count
            );
        } else {
            println!(
                "Server is running — operation queued. It will be applied on next server restart."
            );
        }
        return Ok(());
    }

    super::common::warn_if_forcing_while_running(force, ctx).await?;

    direct::install_graph(ctx, &forge_mod, &selected_version, &to_install, &dep_nodes).await?;

    println!(
        "\n{} v{} installed successfully.",
        forge_mod.name, selected_version.version
    );
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ModSelectionFact {
    forge_id: i64,
    installed: Option<crate::headless::publication::MetadataOwner>,
}

fn capture_mod_selection(
    db: &Database,
    forge_ids: &[i64],
) -> rusqlite::Result<Vec<ModSelectionFact>> {
    let mut facts = Vec::with_capacity(forge_ids.len());
    for forge_id in forge_ids {
        let installed_fact = db
            .get_mod_by_forge_id(*forge_id)?
            .map(|owner| {
                let files = db.get_files_for_mod(owner.id)?;
                Ok::<_, rusqlite::Error>(crate::ops::metadata_mod(&owner, &files))
            })
            .transpose()?;
        facts.push(ModSelectionFact {
            forge_id: *forge_id,
            installed: installed_fact,
        });
    }
    Ok(facts)
}

fn collect_dependency_ids(nodes: &[DependencyNode], ids: &mut Vec<i64>) {
    for node in nodes {
        ids.push(node.id);
        collect_dependency_ids(&node.dependencies, ids);
    }
}

#[allow(dead_code)] // Retained published batch path; CLI graph captures all identities before exclusion.
async fn install_forge_batch(
    ctx: &CliContext,
    forge_mod: &crate::forge::models::ForgeMod,
    selected_version: &ForgeVersion,
    deps: &[PendingInstall],
    dep_nodes: &[DependencyNode],
) -> Result<()> {
    let selected_spt = ctx.spt_info.spt_version.clone();
    let selected_eft = ctx.spt_info.tarkov_version.clone();
    let selected_layout = crate::spt::layout::detect_layout(&ctx.dirs.spt_server)?;
    let mut selected_ids = Vec::new();
    collect_dependency_ids(dep_nodes, &mut selected_ids);
    selected_ids.push(forge_mod.id);
    selected_ids.sort_unstable();
    selected_ids.dedup();
    let (selection, snapshot_plan, pending_are_absent) = ctx.db.read_snapshot(|| {
        let facts = capture_mod_selection(&ctx.db, &selected_ids)?;
        let mut plan = Vec::new();
        collect_deps_to_install(dep_nodes, &ctx.db, &mut plan, &mut Vec::new())
            .map_err(|error| rusqlite::Error::ToSqlConversionFailure(error.into()))?;
        let pending_are_absent = std::iter::once(forge_mod.id)
            .chain(plan.iter().map(|dep| dep.mod_id))
            .all(|id| {
                facts
                    .iter()
                    .find(|fact| fact.forge_id == id)
                    .is_some_and(|fact| fact.installed.is_none())
            });
        Ok((facts, plan, pending_are_absent))
    })?;
    if snapshot_plan.len() != deps.len()
        || snapshot_plan.iter().zip(deps).any(|(actual, expected)| {
            actual.mod_id != expected.mod_id
                || actual.version_id != expected.version_id
                || actual.version != expected.version
                || actual.name != expected.name
        })
    {
        bail!("dependency installation plan changed during selection; retry");
    }
    if !pending_are_absent {
        bail!("requested mod or selected dependency is no longer absent; retry");
    }

    let owner = tempfile::tempdir().context("failed to create install batch temp directory")?;
    let mut downloaded = Vec::with_capacity(deps.len() + 1);
    for dep in deps {
        let versions = ctx.forge.get_versions(dep.mod_id, None).await?;
        let version = versions
            .iter()
            .find(|version| version.id == dep.version_id)
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "version {} for dependency {} is no longer available",
                    dep.version_id,
                    dep.name
                )
            })?;
        if version.version != dep.version {
            bail!(
                "dependency {} version claim changed while downloading",
                dep.name
            );
        }
        let url = version
            .link
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("no download link for dependency {}", dep.name))?;
        let metadata = ctx.forge.get_mod(dep.mod_id, false).await?;
        let archive = owner.path().join(format!("dep-{}.zip", dep.mod_id));
        ctx.forge.download_file(url, &archive).await?;
        downloaded.push((
            dep.mod_id,
            dep.version_id,
            dep.name.clone(),
            dep.version.clone(),
            metadata.slug,
            metadata.guid,
            archive,
        ));
    }
    let main_url = selected_version.link.as_deref().ok_or_else(|| {
        anyhow::anyhow!(
            "no download link for {} v{}",
            forge_mod.name,
            selected_version.version
        )
    })?;
    let main_archive = owner.path().join(format!("mod-{}.zip", forge_mod.id));
    ctx.forge.download_file(main_url, &main_archive).await?;

    let guard = crate::server_transition::acquire(&ctx.dirs).await?;
    let prepared = crate::server_transition::prepare_update(
        guard,
        &ctx.config,
        &ctx.dirs,
        ctx.container_mgr.as_ref(),
        None,
    )
    .await?;
    prepared.validate(&ctx.dirs)?;
    let live_spt = crate::spt::detect::read_spt_version(&ctx.dirs.spt_server)?;
    if live_spt.spt_version != selected_spt
        || live_spt.tarkov_version != selected_eft
        || crate::spt::layout::detect_layout(&ctx.dirs.spt_server)? != selected_layout
    {
        bail!("SPT version/build or runtime layout changed during install download; retry");
    }
    let current_selection = ctx
        .db
        .read_snapshot(|| capture_mod_selection(&ctx.db, &selected_ids))?;
    if current_selection != selection {
        bail!(
            "dependency availability, ownership, version, or file claims changed while downloading; refusing stale install"
        );
    }

    for (id, version_id, name, version, slug, guid, archive_path) in downloaded {
        crate::ops::install_mod_from_archive_prepared(
            &prepared,
            &crate::ops::InstallRequest {
                db: &ctx.db,
                dirs: &ctx.dirs,
                config: &ctx.config,
                forge_mod_id: Some(id),
                version_id: Some(version_id),
                name: &name,
                slug: slug.as_deref(),
                version: &version,
                archive_path: &archive_path,
                source: crate::ops::ModSource::Forge,
                source_url: None,
                guid: guid.as_deref(),
            },
        )?;
    }
    let db_id = crate::ops::install_mod_from_archive_prepared(
        &prepared,
        &crate::ops::InstallRequest {
            db: &ctx.db,
            dirs: &ctx.dirs,
            config: &ctx.config,
            forge_mod_id: Some(forge_mod.id),
            version_id: Some(selected_version.id),
            name: &forge_mod.name,
            slug: forge_mod.slug.as_deref(),
            version: &selected_version.version,
            archive_path: &main_archive,
            source: crate::ops::ModSource::Forge,
            source_url: None,
            guid: forge_mod.guid.as_deref(),
        },
    )?;
    record_dependency_edges_from_tree_prepared(&prepared, &ctx.db, &ctx.dirs, db_id, dep_nodes)?;
    Ok(())
}

async fn run_addon_install(
    addon_ref: &str,
    version: Option<&str>,
    force: bool,
    ctx: &CliContext,
) -> Result<()> {
    use super::common::resolve_addon;

    let forge_addon = resolve_addon(&ctx.forge, addon_ref).await?;
    println!("Found: {} (ID: {})", forge_addon.name, forge_addon.id);

    // Check if addon is already installed
    if let Some(existing) = ctx.db.get_addon_by_forge_id(forge_addon.id)? {
        bail!(
            "{} is already installed (version {}). Use `quma update --addon` to update it.",
            existing.name,
            existing.version
        );
    }

    // Resolve parent mod
    let parent_forge_mod_id = forge_addon
        .mod_id
        .ok_or_else(|| anyhow::anyhow!("detached addons are not supported"))?;
    let (parent_mod, selected_parent_facts, addon_initially_absent) =
        ctx.db.read_snapshot(|| {
            let parent = ctx.db.get_mod_by_forge_id(parent_forge_mod_id)?;
            let facts = parent
                .as_ref()
                .map(|owner| {
                    let files = ctx.db.get_files_for_mod(owner.id)?;
                    Ok::<_, rusqlite::Error>(crate::ops::metadata_mod(owner, &files))
                })
                .transpose()?;
            let addon_absent = ctx.db.get_addon_by_forge_id(forge_addon.id)?.is_none();
            Ok((parent, facts, addon_absent))
        })?;
    if !addon_initially_absent {
        bail!("addon is already installed; refusing stale selection");
    }

    if parent_mod.is_none() {
        anyhow::bail!(
            "Parent mod (Forge ID: {}) is not installed. Install it first before adding addons.",
            parent_forge_mod_id
        );
    }

    let selected_version = pick_addon_version(ctx, &forge_addon, version).await?;

    // Check mod_version_constraint against parent version if parent is installed
    if let Some(ref parent) = parent_mod {
        if let Some(constraint) = &selected_version.mod_version_constraint {
            if !super::common::version_satisfies_constraint(&parent.version, constraint) {
                bail!(
                    "Addon version constraint '{}' does not match parent mod version '{}'",
                    constraint,
                    parent.version
                );
            }
        }
    }

    if !confirm("Proceed with installation?")? {
        println!("Installation cancelled.");
        return Ok(());
    }

    if crate::queue::should_queue(&ctx.config, force, &ctx.dirs, ctx.container_mgr.as_ref()).await?
    {
        let queue_dir = ctx.dirs.queue_dir();
        std::fs::create_dir_all(&queue_dir)?;

        let download_url = selected_version
            .link
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("no download link for addon"))?;
        let timestamp = chrono::Utc::now().format("%Y%m%d%H%M%S");
        let slug = forge_addon.slug.as_deref().unwrap_or("addon");
        let ext = crate::queue::archive_extension(download_url);
        let dest = crate::queue::reserve_queue_archive(
            &queue_dir.join(format!("{timestamp}-{slug}.{ext}")),
        )?;
        println!(
            "  Downloading {} v{}...",
            forge_addon.name, selected_version.version
        );
        ctx.forge.download_file(download_url, &dest).await?;

        // Store parent_forge_mod_id and version in metadata for offline apply
        let metadata = serde_json::json!({
            "version": selected_version.version,
            "parent_forge_mod_id": parent_forge_mod_id,
        })
        .to_string();

        let artifact = dest.capture_artifact()?;
        let _guard = crate::server_transition::acquire(&ctx.dirs).await?;
        ctx.db.insert_pending_op_captured(
            &crate::db::users::InsertPendingOp {
                origin: "cli",
                review_policy: crate::db::queue_review::ReviewPolicy::CliAutomatic,
                action: crate::db::users::QueueAction::Install,
                forge_mod_id: None,
                forge_version_id: Some(selected_version.id),
                mod_name: &forge_addon.name,
                metadata: Some(&metadata),
                queued_by: None,
                item_type: "addon",
                forge_addon_id: Some(forge_addon.id),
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

    // This is the shipping post-confirm direct application path. Kept separate
    // so its download-boundary revalidation can be exercised without stdin.
    let parent_mod_id = parent_mod
        .as_ref()
        .map(|m| m.id)
        .ok_or_else(|| anyhow::anyhow!("parent mod must be installed to install addon"))?;
    install_addon_after_confirmation(
        ctx,
        &forge_addon,
        &selected_version,
        parent_forge_mod_id,
        parent_mod_id,
        selected_parent_facts,
    )
    .await?;

    println!(
        "\n{} v{} installed successfully.",
        forge_addon.name, selected_version.version
    );
    Ok(())
}

async fn install_addon_after_confirmation(
    ctx: &CliContext,
    forge_addon: &crate::forge::models::ForgeAddon,
    selected_version: &crate::forge::models::ForgeAddonVersion,
    parent_forge_mod_id: i64,
    parent_mod_id: i64,
    selected_parent_facts: Option<crate::headless::publication::MetadataOwner>,
) -> Result<()> {
    let selected_layout = crate::spt::layout::detect_layout(&ctx.dirs.spt_server)?;
    let selected_spt = ctx.spt_info.spt_version.clone();
    let selected_eft = ctx.spt_info.tarkov_version.clone();
    let download_url = selected_version
        .link
        .as_deref()
        .ok_or_else(|| anyhow::anyhow!("no download URL for addon version"))?;
    println!(
        "Downloading {} v{}...",
        forge_addon.name, selected_version.version
    );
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
    prepared.validate(&ctx.dirs)?;
    let live_spt = crate::spt::detect::read_spt_version(&ctx.dirs.spt_server)?;
    if live_spt.spt_version != selected_spt
        || live_spt.tarkov_version != selected_eft
        || crate::spt::layout::detect_layout(&ctx.dirs.spt_server)? != selected_layout
    {
        bail!("SPT version/build or runtime layout changed while downloading; refusing stale addon install");
    }
    let (current_parent, current_parent_facts, current_addon) = ctx.db.read_snapshot(|| {
        let parent = ctx.db.get_mod_by_forge_id(parent_forge_mod_id)?;
        let facts = parent
            .as_ref()
            .map(|owner| {
                let files = ctx.db.get_files_for_mod(owner.id)?;
                Ok::<_, rusqlite::Error>(crate::ops::metadata_mod(owner, &files))
            })
            .transpose()?;
        Ok((parent, facts, ctx.db.get_addon_by_forge_id(forge_addon.id)?))
    })?;
    if current_addon.is_some() || current_parent_facts != selected_parent_facts {
        bail!("addon installation selection changed while downloading; retry");
    }
    if let (Some(parent), Some(constraint)) =
        (&current_parent, &selected_version.mod_version_constraint)
    {
        if !super::common::version_satisfies_constraint(&parent.version, constraint) {
            bail!("addon version constraint no longer matches the installed parent");
        }
    }
    crate::ops::install_addon_from_archive_prepared(
        &prepared,
        &crate::ops::InstallAddonRequest {
            db: &ctx.db,
            dirs: &ctx.dirs,
            config: &ctx.config,
            forge_addon_id: Some(forge_addon.id),
            parent_mod_id,
            version_id: Some(selected_version.id),
            name: &forge_addon.name,
            slug: forge_addon.slug.as_deref(),
            version: &selected_version.version,
            mod_version_constraint: selected_version.mod_version_constraint.as_deref(),
            archive_path: &archive_path,
            source: crate::ops::ModSource::Forge,
            source_url: None,
        },
    )?;
    Ok(())
}

async fn pick_version(
    ctx: &CliContext,
    forge_mod: &crate::forge::models::ForgeMod,
    explicit_version: Option<&str>,
) -> Result<ForgeVersion> {
    let versions = ctx
        .forge
        .get_versions(forge_mod.id, Some(&ctx.spt_info.spt_version))
        .await?;

    let selected = match explicit_version {
        Some(ver) => {
            // If explicit version doesn't match any SPT-compatible version,
            // try fetching all versions unfiltered
            let found = versions.iter().find(|v| v.version == ver);
            match found {
                Some(v) => v.clone(),
                None => {
                    let all_versions = ctx.forge.get_versions(forge_mod.id, None).await?;
                    let v = all_versions
                        .into_iter()
                        .find(|v| v.version == ver)
                        .ok_or_else(|| {
                            anyhow::anyhow!(
                                "version '{}' not found for {} on Forge",
                                ver,
                                forge_mod.name
                            )
                        })?;
                    println!(
                        "Warning: {} v{} is not listed as compatible with SPT {}.",
                        forge_mod.name, ver, ctx.spt_info.spt_version
                    );
                    v
                }
            }
        }
        None => versions.into_iter().max_by_key(|v| v.id).ok_or_else(|| {
            anyhow::anyhow!(
                "no versions of {} are compatible with SPT {}",
                forge_mod.name,
                ctx.spt_info.spt_version
            )
        })?,
    };

    println!(
        "Selected version: {} (SPT {})",
        selected.version,
        selected.spt_version.as_deref().unwrap_or("unknown")
    );
    Ok(selected)
}

async fn pick_addon_version(
    ctx: &CliContext,
    forge_addon: &crate::forge::models::ForgeAddon,
    explicit_version: Option<&str>,
) -> Result<crate::forge::models::ForgeAddonVersion> {
    let versions = ctx.forge.get_addon_versions(forge_addon.id).await?;

    if versions.is_empty() {
        bail!("no versions available for addon {}", forge_addon.name);
    }

    let selected = match explicit_version {
        Some(ver) => {
            let found = versions
                .into_iter()
                .find(|v| v.version == ver)
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "version '{}' not found for {} on Forge",
                        ver,
                        forge_addon.name
                    )
                })?;
            found
        }
        None => {
            // Return the latest version (first in list)
            versions
                .into_iter()
                .next()
                .expect("checked non-empty above")
        }
    };

    println!("Selected version: {}", selected.version);
    Ok(selected)
}

async fn resolve_deps(
    ctx: &CliContext,
    forge_mod: &crate::forge::models::ForgeMod,
    selected_version: &ForgeVersion,
) -> Result<(
    Vec<PendingInstall>,
    Vec<String>,
    Vec<crate::forge::models::DependencyNode>,
)> {
    let dep_nodes = ctx
        .forge
        .get_dependencies(
            &[(&forge_mod.id.to_string(), &selected_version.version)],
            &ctx.spt_info.spt_version,
        )
        .await?;

    let mut to_install = Vec::new();
    let mut skipped_conflicts = Vec::new();
    collect_deps_to_install(&dep_nodes, &ctx.db, &mut to_install, &mut skipped_conflicts)?;
    Ok((to_install, skipped_conflicts, dep_nodes))
}

fn display_install_plan(
    mod_name: &str,
    mod_version: &str,
    deps: &[PendingInstall],
    skipped_conflicts: &[String],
) {
    println!("\nInstall plan:");
    println!("  {} v{}", mod_name, mod_version);
    for dep in deps {
        println!("  + {} v{} (dependency)", dep.name, dep.version);
    }
    if !skipped_conflicts.is_empty() {
        println!("\n  Skipped (conflicts):");
        for name in skipped_conflicts {
            println!("    - {} (marked as conflict by Forge)", name);
        }
    }
}

/// Walk the full Forge `DependencyNode` tree and record all edges, including
/// deps that were already installed before this batch. Stores forge_id and name
/// for every edge, even if the dep mod isn't installed locally.
/// The caller owns the transaction for unprepared graph publication.
pub fn record_dependency_edges_from_tree(
    db: &crate::db::Database,
    main_mod_db_id: i64,
    dep_nodes: &[crate::forge::models::DependencyNode],
) -> Result<()> {
    record_dependency_edges_inner(db, main_mod_db_id, dep_nodes)
}

pub fn record_dependency_edges_from_tree_prepared(
    prepared: &crate::server_transition::PreparedUpdate,
    db: &crate::db::Database,
    dirs: &QumaDirs,
    main_mod_db_id: i64,
    dep_nodes: &[crate::forge::models::DependencyNode],
) -> Result<()> {
    prepared.validate(dirs)?;
    let tx = db.begin_transaction()?;
    record_dependency_edges_inner(db, main_mod_db_id, dep_nodes)?;
    tx.commit()?;
    Ok(())
}

fn record_dependency_edges_inner(
    db: &crate::db::Database,
    main_mod_db_id: i64,
    dep_nodes: &[crate::forge::models::DependencyNode],
) -> Result<()> {
    for node in dep_nodes {
        if node.conflict {
            continue;
        }

        let dep_mod = db.get_mod_by_forge_id(node.id)?;
        let depends_on_mod_id = dep_mod.as_ref().map(|m| m.id);

        if depends_on_mod_id != Some(main_mod_db_id) {
            db.insert_dependency(
                main_mod_db_id,
                depends_on_mod_id,
                Some(node.id),
                Some(&node.name),
                None,
            )?;
        }

        // Recurse into transitive dependencies — record them as deps of
        // the *child* node (not the root), preserving the tree structure
        if let Some(child_mod) = &dep_mod {
            record_dependency_edges_inner(db, child_mod.id, &node.dependencies)?;
        }
    }
    Ok(())
}

/// Metadata needed to install a single mod from Forge.
pub struct ModInstallParams<'a> {
    pub forge_mod_id: i64,
    pub forge_version_id: i64,
    pub download_url: &'a str,
    pub name: &'a str,
    pub slug: Option<&'a str>,
    pub version: &'a str,
    pub guid: Option<&'a str>,
}

/// Download a mod archive from Forge, extract it, and record it in the database.
///
/// Retained single-mod primitive for standalone callers. Direct CLI graph installs
/// instead prepare all subjects before acquiring one mutation owner. This handles:
/// 1. Downloading the archive to a temp directory
/// 2. Detecting mod type and warning on ambiguous archives
/// 3. Extracting via `ops::install_mod_from_archive`
/// 4. Reporting the installed file count
pub async fn download_and_install(
    forge: &ForgeClient,
    db: &Database,
    dirs: &QumaDirs,
    config: &Config,
    container_mgr: Option<&crate::container::ContainerManager>,
    params: &ModInstallParams<'_>,
) -> Result<i64> {
    let ModInstallParams {
        forge_mod_id,
        forge_version_id,
        download_url,
        name,
        slug,
        version,
        guid,
    } = params;

    let tmp_dir = tempfile::tempdir().context("failed to create temp directory")?;
    let archive_path = tmp_dir.path().join("mod.zip");
    tracing::info!(name, "downloading mod");
    forge.download_file(download_url, &archive_path).await?;

    let mod_type = detect_mod_type(&archive_path)?;
    if mod_type == ModType::Ambiguous {
        tracing::warn!(name, "could not determine mod type, extracting as-is");
    }

    tracing::info!(name, "extracting mod");
    let guard = crate::server_transition::acquire(dirs).await?;
    let prepared =
        crate::server_transition::prepare_update(guard, config, dirs, container_mgr, None).await?;
    let db_id = crate::ops::install_mod_from_archive_prepared(
        &prepared,
        &crate::ops::InstallRequest {
            db,
            dirs,
            config,
            forge_mod_id: Some(*forge_mod_id),
            version_id: Some(*forge_version_id),
            name,
            slug: *slug,
            version,
            archive_path: &archive_path,
            source: crate::ops::ModSource::Forge,
            source_url: None,
            guid: *guid,
        },
    )?;

    let file_count = db.get_files_for_mod(db_id)?.len();
    tracing::info!(name, file_count, "mod extracted");

    Ok(db_id)
}

/// Setup variant that reuses an already-held transition capability.
///
/// Setup performs several downloads and filesystem mutations as one guarded
/// operation; reacquiring the transition inside the synchronous installer
/// would deadlock and would leave the earlier setup mutations unguarded.
pub(crate) async fn download_and_install_under_transition(
    forge: &ForgeClient,
    db: &Database,
    dirs: &QumaDirs,
    config: &Config,
    prepared: &crate::server_transition::PreparedUpdate,
    params: &ModInstallParams<'_>,
) -> Result<i64> {
    let name = params.name;
    let download_url = params.download_url;
    let tmp_dir = tempfile::tempdir().context("failed to create temp directory")?;
    let archive_path = tmp_dir.path().join("mod.zip");
    forge.download_file(download_url, &archive_path).await?;
    let mod_type = detect_mod_type(&archive_path)?;
    if mod_type == ModType::Ambiguous {
        tracing::warn!(name, "could not determine mod type, extracting as-is");
    }
    let db_id = crate::ops::install_mod_from_archive_prepared(
        prepared,
        &crate::ops::InstallRequest {
            db,
            dirs,
            config,
            forge_mod_id: Some(params.forge_mod_id),
            version_id: Some(params.forge_version_id),
            name: params.name,
            slug: params.slug,
            version: params.version,
            archive_path: &archive_path,
            source: crate::ops::ModSource::Forge,
            source_url: None,
            guid: params.guid,
        },
    )?;
    let file_count = db.get_files_for_mod(db_id)?.len();
    tracing::info!(name, file_count, "mod extracted");
    Ok(db_id)
}

/// Variant of `download_and_install` that accepts an Arc<Mutex<Database>>.
///
/// Used by async contexts (web handlers, ops) where the database is wrapped
/// in Arc<Mutex> for shared access. The mutex is only locked for the
/// synchronous DB operations, not held across the async download.
pub async fn download_and_install_with_arc(
    forge: &ForgeClient,
    db: &std::sync::Arc<parking_lot::Mutex<Database>>,
    dirs: &QumaDirs,
    config: &Config,
    container_mgr: Option<&crate::container::ContainerManager>,
    params: &ModInstallParams<'_>,
) -> Result<i64> {
    download_and_install_arc_inner(forge, db, dirs, config, container_mgr, params).await
}

async fn download_and_install_arc_inner(
    forge: &ForgeClient,
    db: &std::sync::Arc<parking_lot::Mutex<Database>>,
    dirs: &QumaDirs,
    config: &Config,
    container_mgr: Option<&crate::container::ContainerManager>,
    params: &ModInstallParams<'_>,
) -> Result<i64> {
    let tmp_dir = tempfile::tempdir().context("failed to create temp directory")?;
    let archive_path = tmp_dir.path().join("mod.zip");
    tracing::info!(name = params.name, "downloading mod");
    forge
        .download_file(params.download_url, &archive_path)
        .await?;

    let guard = crate::server_transition::acquire(dirs).await?;
    let prepared =
        crate::server_transition::prepare_update(guard, config, dirs, container_mgr, None).await?;
    install_owned_archive_with_prepared(prepared, tmp_dir, archive_path, db, dirs, config, params)
        .await
}

pub(crate) async fn install_owned_archive_with_prepared(
    prepared: crate::server_transition::PreparedUpdate,
    archive_owner: tempfile::TempDir,
    archive_path: std::path::PathBuf,
    db: &std::sync::Arc<parking_lot::Mutex<Database>>,
    dirs: &QumaDirs,
    config: &Config,
    params: &ModInstallParams<'_>,
) -> Result<i64> {
    let id = params.forge_mod_id;
    install_owned_archive_then(
        prepared,
        archive_owner,
        archive_path,
        db,
        dirs,
        config,
        params,
        move |db, _| crate::ops::complete_matching_requests(db, id),
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn install_owned_archive_then(
    prepared: crate::server_transition::PreparedUpdate,
    archive_owner: tempfile::TempDir,
    archive_path: std::path::PathBuf,
    db: &std::sync::Arc<parking_lot::Mutex<Database>>,
    dirs: &QumaDirs,
    config: &Config,
    params: &ModInstallParams<'_>,
    finish: impl FnOnce(&Database, i64) -> Result<()> + Send + 'static,
) -> Result<i64> {
    prepared.validate(dirs)?;
    let ModInstallParams {
        forge_mod_id,
        forge_version_id,
        name,
        slug,
        version,
        guid,
        ..
    } = params;
    let mod_type = detect_mod_type(&archive_path)?;
    if mod_type == ModType::Ambiguous {
        tracing::warn!(name, "could not determine mod type, extracting as-is");
    }
    tracing::info!(name, "extracting mod");
    let worker_db = std::sync::Arc::clone(db);
    let dirs = dirs.clone();
    let config = config.clone();
    let forge_mod_id = *forge_mod_id;
    let forge_version_id = *forge_version_id;
    let worker_name = name.to_string();
    let slug = slug.map(str::to_owned);
    let version = version.to_string();
    let guid = guid.map(str::to_owned);
    let db_id = tokio::task::spawn_blocking(move || {
        // The worker owns both the archive and capability even after caller cancellation.
        let _archive_owner = archive_owner;
        prepared.validate(&dirs)?;
        let _svm = prepared.svm().map(|s| s.write());
        let db = {
            let original = worker_db.lock();
            original.open_worker_from(&dirs.db_path())?
        };
        db.check_direct_mod(Some(forge_mod_id), None, None, &worker_name)?;
        let request = crate::ops::InstallRequest {
            db: &db,
            dirs: &dirs,
            config: &config,
            forge_mod_id: Some(forge_mod_id),
            version_id: Some(forge_version_id),
            name: &worker_name,
            slug: slug.as_deref(),
            version: &version,
            archive_path: &archive_path,
            source: crate::ops::ModSource::Forge,
            source_url: None,
            guid: guid.as_deref(),
        };
        let id = crate::ops::install_mod_from_archive_under_transition(&prepared, &request)?;
        prepared.validate(&dirs)?;
        finish(&db, id)?;
        Ok::<_, anyhow::Error>(id)
    })
    .await??;

    let file_count = db.lock().get_files_for_mod(db_id)?.len();
    tracing::info!(name, file_count, "mod extracted");

    Ok(db_id)
}

/// Download, extract, and record a single mod in the database.
/// Skips installation if the mod is already present.
#[allow(dead_code)] // Preserve the public single-mod entry point; CLI graphs use prepared batches.
pub async fn install_single_mod(ctx: &CliContext, params: &ModInstallParams<'_>) -> Result<i64> {
    if let Some(existing) = ctx.db.get_mod_by_forge_id(params.forge_mod_id)? {
        println!(
            "  {} already installed (v{}), skipping",
            params.name, existing.version
        );
        return Ok(existing.id);
    }

    download_and_install(
        &ctx.forge,
        &ctx.db,
        &ctx.dirs,
        &ctx.config,
        ctx.container_mgr.as_ref(),
        params,
    )
    .await
}

fn check_fika_compat(mod_name: &str, version: &ForgeVersion) -> Result<()> {
    match &version.fika_compatibility {
        Some(FikaCompat::Incompatible) => {
            println!(
                "Warning: {} v{} is marked as Fika INCOMPATIBLE.",
                mod_name, version.version,
            );
            if !confirm("Continue anyway?")? {
                bail!("installation cancelled due to Fika incompatibility");
            }
        }
        Some(FikaCompat::Unknown) => {
            println!(
                "Note: Fika compatibility for {} v{} is unknown.",
                mod_name, version.version
            );
        }
        _ => {}
    }
    Ok(())
}

pub(crate) fn collect_deps_to_install(
    nodes: &[DependencyNode],
    db: &crate::db::Database,
    out: &mut Vec<PendingInstall>,
    skipped_conflicts: &mut Vec<String>,
) -> Result<()> {
    for node in nodes {
        // Check conflicts BEFORE the already-installed check so we always
        // surface warnings about conflicting mods, even if they're installed.
        if node.conflict {
            if db.get_mod_by_forge_id(node.id)?.is_some() {
                tracing::warn!(
                    "Dependency '{}' conflicts with this mod and is already installed — you may experience issues",
                    node.name,
                );
            } else {
                tracing::warn!(
                    "Skipping dependency '{}' — marked as a conflict by Forge",
                    node.name,
                );
            }
            skipped_conflicts.push(node.name.clone());
            continue;
        }

        // Installed intermediates still carry requirements for their descendants.
        collect_deps_to_install(&node.dependencies, db, out, skipped_conflicts)?;
        if db.get_mod_by_forge_id(node.id)?.is_some() || out.iter().any(|p| p.mod_id == node.id) {
            continue;
        }

        // Extract version_id and version string from latest_compatible_version
        let (version_id, version) = match &node.latest_compatible_version {
            Some(v) => (v.id, v.version.clone()),
            None => {
                anyhow::bail!(
                    "dependency {} has no compatible version available",
                    node.name
                );
            }
        };

        out.push(PendingInstall {
            mod_id: node.id,
            version_id,
            name: node.name.clone(),
            version,
        });
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::db::Database;
    use crate::forge::models::DependencyNode;
    use crate::spt::mods::tests::create_test_zip;

    #[tokio::test]
    async fn b1_c1b_force_install_refuses_unknown_server_and_preserves_source_state() {
        let root = tempfile::tempdir().unwrap();
        let dirs = QumaDirs::from_legacy(root.path().to_path_buf());
        std::fs::create_dir_all(dirs.spt_server.join("SPT/user/mods")).unwrap();
        let archive = create_test_zip(&[("SPT/user/mods/ForceGuard/package.json", b"archive")]);
        let archive_before = std::fs::read(archive.path()).unwrap();
        let db = Database::open_in_memory().unwrap();
        let before_stamp = db.headless_publication().unwrap().stamp;
        let mut config = Config::default();
        config.server_container = Some("missing-synthetic-container".into());
        let ctx = CliContext {
            dirs: dirs.clone(),
            spt_info: crate::spt::detect::SptInfo {
                root: dirs.spt_server.clone(),
                spt_version: "synthetic".into(),
                tarkov_version: "synthetic".into(),
            },
            config,
            db,
            forge: ForgeClient::new().unwrap(),
            container_mgr: None,
        };

        let result = install_from_file(
            archive.path().to_str().unwrap(),
            Some("ForceGuard"),
            true,
            &ctx,
        )
        .await;

        let error = result.unwrap_err().to_string();
        assert!(error.contains("Podman socket not available"), "{error}");
        assert!(!dirs
            .mod_overlay()
            .join("SPT/user/mods/ForceGuard/package.json")
            .exists());
        assert!(ctx.db.list_mods().unwrap().is_empty());
        assert_eq!(ctx.db.headless_publication().unwrap().stamp, before_stamp);
        assert_eq!(ctx.db.certification_dirty_reason().unwrap(), None);
        assert_eq!(std::fs::read(archive.path()).unwrap(), archive_before);
    }

    /// Helper to build a simple `DependencyNode` with minimal boilerplate.
    fn dep_node(id: i64, name: &str, version_id: i64, ver: &str, conflict: bool) -> DependencyNode {
        use crate::forge::models::ForgeVersion;
        DependencyNode {
            id,
            guid: None,
            name: name.to_string(),
            slug: None,
            latest_compatible_version: Some(ForgeVersion {
                id: version_id,
                hub_id: None,
                version: ver.to_string(),
                description: None,
                spt_version: None,
                link: None,
                content_length: None,
                downloads: None,
                fika_compatibility: None,
                dependencies: None,
                published_at: None,
                created_at: None,
                updated_at: None,
            }),
            dependencies: vec![],
            conflict,
        }
    }

    #[tokio::test]
    async fn direct_batch_refuses_live_spt_version_drift_before_any_install() {
        use std::sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        };
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let root = tempfile::tempdir().unwrap();
        let dirs = QumaDirs::from_legacy(root.path().to_path_buf());
        let runtime = dirs.spt_server.join("SPT_Runtime");
        std::fs::create_dir_all(runtime.join("SPT_Data/configs")).unwrap();
        std::fs::write(
            runtime.join("SPT.Server.deps.json"),
            r#"{"libraries":{"SPT.Server/4.0.1-RELEASE":{}}}"#,
        )
        .unwrap();
        std::fs::write(
            runtime.join("SPT_Data/configs/core.json"),
            r#"{"compatibleTarkovVersion":"0.16.0"}"#,
        )
        .unwrap();
        let dep_archive = create_test_zip(&[("SPT_Runtime/user/mods/Dep/package.json", b"dep")]);
        let main_archive = create_test_zip(&[("SPT_Runtime/user/mods/Main/package.json", b"main")]);
        let dep_bytes = std::fs::read(dep_archive.path()).unwrap();
        let main_bytes = std::fs::read(main_archive.path()).unwrap();
        let server = MockServer::start().await;
        let dep_version = serde_json::json!([{"id":21,"version":"1.0","link":format!("{}/dep.zip", server.uri())}]);
        Mock::given(method("GET"))
            .and(path("/mod/20/versions"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(&serde_json::json!({"data":dep_version})),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/mod/20"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(
                    &serde_json::json!({"data":{"id":20,"name":"Dep","slug":"dep"}}),
                ),
            )
            .mount(&server)
            .await;
        let dep_versions_path = runtime.join("SPT.Server.deps.json");
        let drift_once = Arc::new(AtomicBool::new(true));
        Mock::given(method("GET"))
            .and(path("/dep.zip"))
            .respond_with(move |_: &wiremock::Request| {
                if drift_once.swap(false, Ordering::SeqCst) {
                    std::fs::write(
                        &dep_versions_path,
                        r#"{"libraries":{"SPT.Server/4.0.2-RELEASE":{}}}"#,
                    )
                    .unwrap();
                }
                ResponseTemplate::new(200).set_body_bytes(dep_bytes.clone())
            })
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/main.zip"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(main_bytes.clone()))
            .mount(&server)
            .await;
        let main2_archive =
            create_test_zip(&[("SPT_Runtime/user/mods/Main2/package.json", b"main2")]);
        let main2_bytes = std::fs::read(main2_archive.path()).unwrap();
        let db_path = root.path().join("cli-install.sqlite");
        let mutation_path = db_path.clone();
        Mock::given(method("GET"))
            .and(path("/main2.zip"))
            .respond_with(move |_: &wiremock::Request| {
                let writer = Database::open(&mutation_path).unwrap();
                let owner = writer.get_mod_by_forge_id(20).unwrap().unwrap();
                writer
                    .update_mod_source(owner.id, "1.0", "https://forge.invalid/changed.zip")
                    .unwrap();
                ResponseTemplate::new(200).set_body_bytes(main2_bytes.clone())
            })
            .mount(&server)
            .await;

        let db = Database::open(&db_path).unwrap();
        let dep_nodes = vec![dep_node(20, "Dep", 21, "1.0", false)];
        let mut deps = Vec::new();
        collect_deps_to_install(&dep_nodes, &db, &mut deps, &mut Vec::new()).unwrap();
        let forge_mod = crate::forge::models::ForgeMod {
            id: 10,
            hub_id: None,
            guid: None,
            name: "Main".into(),
            slug: Some("main".into()),
            teaser: None,
            description: None,
            thumbnail: None,
            downloads: None,
            owner: None,
            additional_authors: None,
            source_code_links: None,
            detail_url: None,
            fika_compatibility: None,
            featured: None,
            contains_ai_content: None,
            custom_ai_disclosure: None,
            contains_ads: None,
            shows_profile_binding_notice: None,
            category: None,
            license: None,
            versions: None,
            published_at: None,
            created_at: None,
            updated_at: None,
        };
        let selected_version = ForgeVersion {
            id: 11,
            hub_id: None,
            version: "1.0".into(),
            description: None,
            spt_version: Some("4.0.1".into()),
            link: Some(format!("{}/main.zip", server.uri())),
            content_length: None,
            downloads: None,
            fika_compatibility: None,
            dependencies: None,
            published_at: None,
            created_at: None,
            updated_at: None,
        };
        let config = Config::default();
        let ctx = CliContext {
            dirs: dirs.clone(),
            spt_info: crate::spt::detect::read_spt_version(&dirs.spt_server).unwrap(),
            config,
            db,
            forge: ForgeClient::with_base_url(server.uri()).unwrap(),
            container_mgr: None,
        };
        let result =
            install_forge_batch(&ctx, &forge_mod, &selected_version, &deps, &dep_nodes).await;
        let error = result.unwrap_err().to_string();
        assert!(
            error.contains("SPT version/build"),
            "unexpected error: {error}"
        );
        assert!(ctx.db.list_mods().unwrap().is_empty());
        assert!(!dirs
            .mod_overlay()
            .join("SPT_Runtime/user/mods/Dep")
            .exists());
        assert!(!dirs
            .mod_overlay()
            .join("SPT_Runtime/user/mods/Main")
            .exists());

        std::fs::write(
            runtime.join("SPT.Server.deps.json"),
            r#"{"libraries":{"SPT.Server/4.0.1-RELEASE":{}}}"#,
        )
        .unwrap();
        let held = crate::server_transition::TransitionGuard::try_acquire(&dirs).unwrap();
        let busy = install_forge_batch(&ctx, &forge_mod, &selected_version, &deps, &dep_nodes)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            busy.contains("server operation busy"),
            "unexpected error: {busy}"
        );
        assert!(ctx.db.list_mods().unwrap().is_empty());
        assert!(ctx.db.get_all_dependencies().unwrap().is_empty());
        assert!(!dirs
            .mod_overlay()
            .join("SPT_Runtime/user/mods/Dep")
            .exists());
        assert!(!dirs
            .mod_overlay()
            .join("SPT_Runtime/user/mods/Main")
            .exists());
        drop(held);
        install_forge_batch(&ctx, &forge_mod, &selected_version, &deps, &dep_nodes)
            .await
            .unwrap();
        let main_id = ctx.db.get_mod_by_forge_id(10).unwrap().unwrap().id;
        let dep_id = ctx.db.get_mod_by_forge_id(20).unwrap().unwrap().id;
        assert!(dirs
            .mod_overlay()
            .join("SPT_Runtime/user/mods/Dep/package.json")
            .is_file());
        assert!(dirs
            .mod_overlay()
            .join("SPT_Runtime/user/mods/Main/package.json")
            .is_file());
        let edges = ctx.db.get_dependencies(main_id).unwrap();
        assert_eq!(edges.len(), 1);
        assert_eq!(edges[0].depends_on_mod_id, Some(dep_id));
        assert_eq!(edges[0].depends_on_forge_id, Some(20));

        ctx.db
            .update_mod_source(dep_id, "1.0", "https://forge.invalid/original.zip")
            .unwrap();
        let owner_dep_nodes = vec![dep_node(20, "Dep", 21, "1.0", false)];
        let mut no_new_dependencies = Vec::new();
        collect_deps_to_install(
            &owner_dep_nodes,
            &ctx.db,
            &mut no_new_dependencies,
            &mut Vec::new(),
        )
        .unwrap();
        let mut second_mod = forge_mod.clone();
        second_mod.id = 12;
        second_mod.name = "Main2".into();
        second_mod.slug = Some("main2".into());
        let second_version = ForgeVersion {
            link: Some(format!("{}/main2.zip", server.uri())),
            ..selected_version.clone()
        };
        let result = install_forge_batch(
            &ctx,
            &second_mod,
            &second_version,
            &no_new_dependencies,
            &owner_dep_nodes,
        )
        .await;
        let error = result.unwrap_err().to_string();
        assert!(
            error.contains("dependency availability"),
            "unexpected error: {error}"
        );
        assert!(ctx.db.get_mod_by_forge_id(12).unwrap().is_none());
        assert!(!dirs
            .mod_overlay()
            .join("SPT_Runtime/user/mods/Main2")
            .exists());
        assert_eq!(ctx.db.get_dependencies(main_id).unwrap().len(), 1);
    }

    #[tokio::test]
    async fn direct_addon_application_refuses_parent_source_url_drift_during_download() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let root = tempfile::tempdir().unwrap();
        let dirs = QumaDirs::from_legacy(root.path().to_path_buf());
        let runtime = dirs.spt_server.join("SPT_Runtime");
        std::fs::create_dir_all(runtime.join("SPT_Data/configs")).unwrap();
        std::fs::write(
            runtime.join("SPT.Server.deps.json"),
            r#"{"libraries":{"SPT.Server/4.0.1-RELEASE":{}}}"#,
        )
        .unwrap();
        std::fs::write(
            runtime.join("SPT_Data/configs/core.json"),
            r#"{"compatibleTarkovVersion":"0.16.0"}"#,
        )
        .unwrap();
        let db_path = root.path().join("addon-drift.sqlite");
        let db = Database::open(&db_path).unwrap();
        let parent_id = db
            .insert_mod(
                Some(100),
                Some(101),
                "Parent",
                Some("parent"),
                "1.0",
                "forge",
                Some("https://forge.invalid/original"),
                None,
            )
            .unwrap();
        let server = MockServer::start().await;
        let archive = create_test_zip(&[("SPT_Runtime/user/mods/Addon/package.json", b"addon")]);
        let archive_bytes = std::fs::read(archive.path()).unwrap();
        let mutation_path = db_path.clone();
        Mock::given(method("GET"))
            .and(path("/addon.zip"))
            .respond_with(move |_: &wiremock::Request| {
                let writer = Database::open(&mutation_path).unwrap();
                writer
                    .update_mod_source(parent_id, "1.0", "https://forge.invalid/changed")
                    .unwrap();
                ResponseTemplate::new(200).set_body_bytes(archive_bytes.clone())
            })
            .mount(&server)
            .await;
        let addon = crate::forge::models::ForgeAddon {
            id: 200,
            name: "Addon".into(),
            slug: Some("addon".into()),
            teaser: None,
            description: None,
            thumbnail: None,
            downloads: None,
            owner: None,
            additional_authors: None,
            source_code_links: None,
            detail_url: None,
            contains_ai_content: None,
            custom_ai_disclosure: None,
            contains_ads: None,
            mod_id: Some(100),
            is_detached: Some(false),
            versions: None,
            published_at: None,
            created_at: None,
            updated_at: None,
        };
        let version = crate::forge::models::ForgeAddonVersion {
            id: 201,
            version: "1.0".into(),
            description: None,
            link: Some(format!("{}/addon.zip", server.uri())),
            content_length: None,
            mod_version_constraint: Some(">=1.0".into()),
            downloads: None,
            published_at: None,
            created_at: None,
            updated_at: None,
        };
        let parent = db.get_mod_by_forge_id(100).unwrap().unwrap();
        let expected = db
            .read_snapshot(|| {
                let owner = db.get_mod_by_forge_id(100)?.unwrap();
                let files = db.get_files_for_mod(owner.id)?;
                Ok(crate::ops::metadata_mod(&owner, &files))
            })
            .unwrap();
        let ctx = CliContext {
            dirs: dirs.clone(),
            spt_info: crate::spt::detect::read_spt_version(&dirs.spt_server).unwrap(),
            config: Config::default(),
            db,
            forge: ForgeClient::with_base_url(server.uri()).unwrap(),
            container_mgr: None,
        };
        let result = install_addon_after_confirmation(
            &ctx,
            &addon,
            &version,
            100,
            parent.id,
            Some(expected),
        )
        .await;
        let error = result.unwrap_err().to_string();
        assert!(
            error.contains("addon installation selection changed"),
            "unexpected error: {error}"
        );
        assert!(ctx.db.get_addon_by_forge_id(200).unwrap().is_none());
        assert_eq!(ctx.db.list_mods().unwrap().len(), 1);
        assert!(!dirs
            .mod_overlay()
            .join("SPT_Runtime/user/mods/Addon")
            .exists());
        assert!(ctx.db.get_all_dependencies().unwrap().is_empty());
    }

    #[test]
    fn collect_deps_skips_already_installed() {
        let db = Database::open_in_memory().unwrap();
        db.insert_mod(
            Some(10),
            Some(20),
            "AlreadyInstalled",
            None,
            "1.0.0",
            "forge",
            None,
            None,
        )
        .unwrap();

        let nodes = vec![dep_node(10, "AlreadyInstalled", 20, "1.0.0", false)];

        let mut out = Vec::new();
        let mut skipped = Vec::new();
        collect_deps_to_install(&nodes, &db, &mut out, &mut skipped).unwrap();

        assert!(out.is_empty(), "should skip already-installed deps");
        assert!(skipped.is_empty());
    }

    #[test]
    fn collect_deps_flattens_tree_children_first() {
        let db = Database::open_in_memory().unwrap();

        let mut parent = dep_node(10, "Parent", 20, "1.0.0", false);
        parent.dependencies = vec![dep_node(30, "Child", 40, "0.5.0", false)];

        let nodes = vec![parent];

        let mut out = Vec::new();
        let mut skipped = Vec::new();
        collect_deps_to_install(&nodes, &db, &mut out, &mut skipped).unwrap();

        assert_eq!(out.len(), 2);
        assert_eq!(out[0].mod_id, 30); // Child first (install order)
        assert_eq!(out[1].mod_id, 10); // Parent second
        assert!(skipped.is_empty());
    }

    #[test]
    fn collect_deps_deduplicates() {
        let db = Database::open_in_memory().unwrap();

        let shared_dep = dep_node(99, "SharedLib", 100, "1.0.0", false);

        let mut mod_a = dep_node(10, "ModA", 20, "1.0.0", false);
        mod_a.dependencies = vec![shared_dep.clone()];

        let mut mod_b = dep_node(30, "ModB", 40, "2.0.0", false);
        mod_b.dependencies = vec![dep_node(99, "SharedLib", 100, "1.0.0", false)];

        let nodes = vec![mod_a, mod_b];

        let mut out = Vec::new();
        let mut skipped = Vec::new();
        collect_deps_to_install(&nodes, &db, &mut out, &mut skipped).unwrap();

        let shared_count = out.iter().filter(|p| p.mod_id == 99).count();
        assert_eq!(shared_count, 1, "SharedLib should appear only once");
        assert!(skipped.is_empty());
    }

    #[test]
    fn collect_deps_skips_conflicts() {
        let db = Database::open_in_memory().unwrap();

        let nodes = vec![
            dep_node(10, "GoodDep", 20, "1.0.0", false),
            dep_node(30, "ConflictingMod", 40, "2.0.0", true),
        ];

        let mut out = Vec::new();
        let mut skipped = Vec::new();
        collect_deps_to_install(&nodes, &db, &mut out, &mut skipped).unwrap();

        assert_eq!(out.len(), 1);
        assert_eq!(out[0].mod_id, 10);
        assert_eq!(skipped, vec!["ConflictingMod"]);
    }

    #[test]
    fn collect_deps_skips_conflict_subtree() {
        let db = Database::open_in_memory().unwrap();

        let mut conflict_parent = dep_node(10, "ConflictParent", 20, "1.0.0", true);
        conflict_parent.dependencies = vec![dep_node(30, "ChildOfConflict", 40, "0.5.0", false)];

        let nodes = vec![conflict_parent];

        let mut out = Vec::new();
        let mut skipped = Vec::new();
        collect_deps_to_install(&nodes, &db, &mut out, &mut skipped).unwrap();

        assert!(
            out.is_empty(),
            "children of conflict should also be skipped"
        );
        assert_eq!(skipped, vec!["ConflictParent"]);
    }

    #[test]
    fn collect_deps_mixed_conflict_siblings() {
        let db = Database::open_in_memory().unwrap();

        // Tree:
        //   Parent (ok)
        //     ├── ChildA (conflict)
        //     │     └── Grandchild (ok, but unreachable)
        //     └── ChildB (ok)
        let mut child_a = dep_node(20, "ChildA", 21, "1.0.0", true);
        child_a.dependencies = vec![dep_node(40, "Grandchild", 41, "1.0.0", false)];

        let child_b = dep_node(30, "ChildB", 31, "1.0.0", false);

        let mut parent = dep_node(10, "Parent", 11, "1.0.0", false);
        parent.dependencies = vec![child_a, child_b];

        let nodes = vec![parent];

        let mut out = Vec::new();
        let mut skipped = Vec::new();
        collect_deps_to_install(&nodes, &db, &mut out, &mut skipped).unwrap();

        let installed_ids: Vec<i64> = out.iter().map(|p| p.mod_id).collect();
        assert_eq!(installed_ids, vec![30, 10], "ChildB then Parent");
        assert!(
            !installed_ids.contains(&20),
            "ChildA (conflict) should not be installed"
        );
        assert!(
            !installed_ids.contains(&40),
            "Grandchild under conflict should not be installed"
        );
        assert_eq!(skipped, vec!["ChildA"]);
    }

    #[test]
    fn collect_deps_conflict_already_installed() {
        let db = Database::open_in_memory().unwrap();
        db.insert_mod(
            Some(10),
            Some(20),
            "InstalledConflict",
            None,
            "1.0.0",
            "forge",
            None,
            None,
        )
        .unwrap();

        let nodes = vec![dep_node(10, "InstalledConflict", 20, "1.0.0", true)];

        let mut out = Vec::new();
        let mut skipped = Vec::new();
        collect_deps_to_install(&nodes, &db, &mut out, &mut skipped).unwrap();

        // Should still be skipped from install (already installed), but surfaced as a conflict
        assert!(out.is_empty());
        assert_eq!(skipped, vec!["InstalledConflict"]);
    }

    #[test]
    fn collect_deps_shared_dep_via_conflict_and_nonconflict() {
        // SharedLib appears under both a conflict subtree (skipped) and a
        // non-conflict subtree (reachable). It should still be installed.
        let db = Database::open_in_memory().unwrap();

        let mut conflict_node = dep_node(10, "ConflictMod", 11, "1.0.0", true);
        conflict_node.dependencies = vec![dep_node(99, "SharedLib", 100, "1.0.0", false)];

        let mut good_node = dep_node(20, "GoodMod", 21, "1.0.0", false);
        good_node.dependencies = vec![dep_node(99, "SharedLib", 100, "1.0.0", false)];

        let nodes = vec![conflict_node, good_node];

        let mut out = Vec::new();
        let mut skipped = Vec::new();
        collect_deps_to_install(&nodes, &db, &mut out, &mut skipped).unwrap();

        let installed_ids: Vec<i64> = out.iter().map(|p| p.mod_id).collect();
        assert!(
            installed_ids.contains(&99),
            "SharedLib should be installed via non-conflict path"
        );
        assert!(installed_ids.contains(&20), "GoodMod should be installed");
        assert!(
            !installed_ids.contains(&10),
            "ConflictMod should not be installed"
        );
        assert_eq!(skipped, vec!["ConflictMod"]);
    }

    #[test]
    fn derive_name_from_url_cases() {
        use crate::ops::derive_name_from_url;
        assert_eq!(
            derive_name_from_url("https://example.com/SAIN-v3.2.zip"),
            "SAIN-v3.2"
        );
        assert_eq!(derive_name_from_url("https://example.com/mod.7z"), "mod");
        assert_eq!(
            derive_name_from_url("https://example.com/mod.zip?token=abc"),
            "mod"
        );
        assert_eq!(derive_name_from_url("https://example.com/"), "unknown-mod");
        assert_eq!(
            derive_name_from_url("https://example.com/.zip"),
            "unknown-mod"
        );
    }
}

fn is_url(s: &str) -> bool {
    s.starts_with("http://") || s.starts_with("https://")
}

fn is_file_path(s: &str) -> bool {
    std::path::Path::new(s).exists()
}

async fn queue_url_install(ctx: &CliContext, url: &str, mod_name: &str) -> Result<()> {
    let queue_dir = ctx.dirs.queue_dir();
    std::fs::create_dir_all(&queue_dir)?;

    let timestamp = chrono::Utc::now().format("%Y%m%d%H%M%S");
    let filename = crate::ops::derive_name_from_url(url);
    let extension = if url.ends_with(".7z") { "7z" } else { "zip" };
    let dest = crate::queue::reserve_queue_archive(
        &queue_dir.join(format!("{timestamp}-{filename}.{extension}")),
    )?;

    println!("Downloading archive for queue...");
    ctx.forge.download_file(url, &dest).await?;
    let metadata = serde_json::json!({"version":"unknown","dependencies":[],"project_source":crate::queue::sources::project_source(url)?}).to_string();
    let artifact = dest.capture_artifact()?;
    let _guard = crate::server_transition::acquire(&ctx.dirs).await?;
    ctx.db.check_direct_mod(None, None, Some(url), mod_name)?;
    ctx.db.insert_pending_op_captured(
        &crate::db::users::InsertPendingOp {
            origin: "cli",
            review_policy: crate::db::queue_review::ReviewPolicy::CliAutomatic,
            action: crate::db::users::QueueAction::Install,
            forge_mod_id: None,
            forge_version_id: None,
            mod_name,
            metadata: Some(&metadata),
            queued_by: None,
            item_type: "mod",
            forge_addon_id: None,
            archive_path: Some(dest.to_str().expect("valid UTF-8 path")),
            source: "url",
            source_url: Some(url),
        },
        Some(&artifact),
    )?;

    println!("Server is running — operation queued. It will be applied on next server restart.");
    Ok(())
}

async fn queue_file_install(
    ctx: &CliContext,
    archive_path: &std::path::Path,
    mod_name: &str,
) -> Result<()> {
    let queue_dir = ctx.dirs.queue_dir();
    std::fs::create_dir_all(&queue_dir)?;

    let timestamp = chrono::Utc::now().format("%Y%m%d%H%M%S");
    let filename = archive_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("mod.zip");
    let dest =
        crate::queue::reserve_queue_archive(&queue_dir.join(format!("{timestamp}-{filename}")))?;

    std::fs::copy(archive_path, &dest).context("failed to copy archive to queue dir")?;
    let artifact = dest.capture_artifact()?;
    let _guard = crate::server_transition::acquire(&ctx.dirs).await?;
    ctx.db.insert_pending_op_captured(
        &crate::db::users::InsertPendingOp {
            origin: "cli",
            review_policy: crate::db::queue_review::ReviewPolicy::CliAutomatic,
            action: crate::db::users::QueueAction::Install,
            forge_mod_id: None,
            forge_version_id: None,
            mod_name,
            metadata: None,
            queued_by: None,
            item_type: "mod",
            forge_addon_id: None,
            archive_path: Some(dest.to_str().expect("valid UTF-8 path")),
            source: "file",
            source_url: None,
        },
        Some(&artifact),
    )?;

    println!("Server is running — operation queued. It will be applied on next server restart.");
    Ok(())
}

async fn install_from_url(
    url: &str,
    name_override: Option<&str>,
    force: bool,
    ctx: &CliContext,
) -> Result<()> {
    let mod_name = name_override
        .map(|s| s.to_string())
        .unwrap_or_else(|| crate::ops::derive_name_from_url(url));

    println!("Installing from URL: {url}");
    println!("Mod name: {mod_name}");

    // Check for name collision
    if let Some(existing) = ctx.db.get_mod_by_name_or_slug(&mod_name)? {
        bail!(
            "'{}' is already installed (version {}). Use --name to pick a different name, or remove the existing mod first.",
            existing.name,
            existing.version
        );
    }

    if crate::queue::should_queue(&ctx.config, force, &ctx.dirs, ctx.container_mgr.as_ref()).await?
    {
        return queue_url_install(ctx, url, &mod_name).await;
    }

    super::common::warn_if_forcing_while_running(force, ctx).await?;

    let tmp_dir = tempfile::tempdir()?;
    let archive_path = tmp_dir.path().join("mod.zip");
    ctx.forge.download_file(url, &archive_path).await?;
    let transition = crate::server_transition::acquire(&ctx.dirs).await?;
    let prepared = crate::server_transition::prepare_update(
        transition,
        &ctx.config,
        &ctx.dirs,
        ctx.container_mgr.as_ref(),
        None,
    )
    .await?;

    let db_id = crate::ops::install_mod_from_archive_prepared(
        &prepared,
        &crate::ops::InstallRequest {
            db: &ctx.db,
            dirs: &ctx.dirs,
            config: &ctx.config,
            forge_mod_id: None,
            version_id: None,
            name: &mod_name,
            slug: None,
            version: "unknown",
            archive_path: &archive_path,
            source: crate::ops::ModSource::Url,
            source_url: Some(url),
            guid: None,
        },
    )?;

    println!("\n{mod_name} installed successfully (ID: {db_id}).");
    Ok(())
}

async fn install_from_file(
    path_str: &str,
    name_override: Option<&str>,
    force: bool,
    ctx: &CliContext,
) -> Result<()> {
    let archive_path = std::path::Path::new(path_str)
        .canonicalize()
        .with_context(|| format!("cannot resolve path: {path_str}"))?;

    let mod_name = name_override
        .map(|s| s.to_string())
        .unwrap_or_else(|| crate::ops::derive_name_from_path(&archive_path));

    println!("Installing from file: {}", archive_path.display());
    println!("Mod name: {mod_name}");

    // Check for name collision
    if let Some(existing) = ctx.db.get_mod_by_name_or_slug(&mod_name)? {
        bail!(
            "'{}' is already installed (version {}). Use --name to pick a different name, or remove the existing mod first.",
            existing.name,
            existing.version
        );
    }

    if crate::queue::should_queue(&ctx.config, force, &ctx.dirs, ctx.container_mgr.as_ref()).await?
    {
        return queue_file_install(ctx, &archive_path, &mod_name).await;
    }

    super::common::warn_if_forcing_while_running(force, ctx).await?;
    let transition = crate::server_transition::acquire(&ctx.dirs).await?;
    let prepared = crate::server_transition::prepare_update(
        transition,
        &ctx.config,
        &ctx.dirs,
        ctx.container_mgr.as_ref(),
        None,
    )
    .await?;

    let db_id = crate::ops::install_mod_from_archive_prepared(
        &prepared,
        &crate::ops::InstallRequest {
            db: &ctx.db,
            dirs: &ctx.dirs,
            config: &ctx.config,
            forge_mod_id: None,
            version_id: None,
            name: &mod_name,
            slug: None,
            version: "unknown",
            archive_path: &archive_path,
            source: crate::ops::ModSource::File,
            source_url: None,
            guid: None,
        },
    )?;

    println!("\n{mod_name} installed successfully (ID: {db_id}).");
    Ok(())
}
