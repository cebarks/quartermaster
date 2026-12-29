//! Prepare the direct CLI decision before taking installation-wide ownership.
use std::collections::{BTreeMap, BTreeSet};

use super::{CliContext, PendingInstall};
use crate::{
    forge::models::{DependencyNode, ForgeMod, ForgeVersion},
    ops,
    queue::review::{installed_mod, InstalledState},
    server_transition,
};
use anyhow::{ensure, Context, Result};

type Installed = BTreeMap<i64, Option<InstalledState>>;

fn involved(nodes: &[DependencyNode], ids: &mut BTreeSet<i64>) {
    for node in nodes.iter().filter(|n| !n.conflict) {
        ids.insert(node.id);
        involved(&node.dependencies, ids);
    }
}

fn snapshot(ctx: &CliContext, ids: &BTreeSet<i64>) -> Result<Installed> {
    ctx.db
        .read_snapshot(|| {
            ids.iter()
                .map(|&id| installed_mod(&ctx.db, id).map(|state| (id, state)))
                .collect()
        })
        .map_err(Into::into)
}

struct PreparedMod {
    info: ForgeMod,
    version: ForgeVersion,
    archive: tempfile::TempDir,
    content: ops::PreparedModInstall,
}

async fn prepare(ctx: &CliContext, info: ForgeMod, version: ForgeVersion) -> Result<PreparedMod> {
    let download = version
        .link
        .as_deref()
        .context("selected mod version has no download link")?;
    let archive = tempfile::tempdir()?;
    let path = archive.path().join("mod.zip");
    ctx.forge.download_file(download, &path).await?;
    let dirs = ctx.dirs.clone();
    let (archive, content) = tokio::task::spawn_blocking(move || -> Result<_> {
        if crate::spt::mods::detect_mod_type(&path)? == crate::spt::mods::ModType::Ambiguous {
            tracing::warn!("could not determine mod type, extracting as-is");
        }
        let content = ops::prepare_mod_install(&dirs, &path)?;
        Ok((archive, content))
    })
    .await??;
    Ok(PreparedMod {
        info,
        version,
        archive,
        content,
    })
}

fn publish(
    ctx: &CliContext,
    candidate: PreparedMod,
    prepared: &server_transition::PreparedUpdate,
) -> Result<i64> {
    let PreparedMod {
        info,
        version,
        archive,
        content,
    } = candidate;
    ops::install_prepared_direct_mod(
        prepared,
        &ops::InstallRequest {
            db: &ctx.db,
            dirs: &ctx.dirs,
            config: &ctx.config,
            forge_mod_id: Some(info.id),
            version_id: Some(version.id),
            name: &info.name,
            slug: info.slug.as_deref(),
            version: &version.version,
            archive_path: &archive.path().join("mod.zip"),
            source: ops::ModSource::Forge,
            source_url: None,
            guid: info.guid.as_deref(),
        },
        content,
    )
}

pub(super) async fn install_graph(
    ctx: &CliContext,
    root: &ForgeMod,
    version: &ForgeVersion,
    missing: &[PendingInstall],
    nodes: &[DependencyNode],
) -> Result<()> {
    let mut ids = BTreeSet::from([root.id]);
    involved(nodes, &mut ids);
    let before = snapshot(ctx, &ids)?;
    let planned: BTreeSet<_> = missing.iter().map(|d| d.mod_id).chain([root.id]).collect();
    ensure!(
        before
            .iter()
            .all(|(id, state)| state.is_none() == planned.contains(id)),
        "installed state changed during planning; retry"
    );
    let mut candidates = Vec::new();
    for dep in missing.iter().filter(|d| d.mod_id != root.id) {
        let selected = ctx
            .forge
            .get_versions(dep.mod_id, None)
            .await?
            .into_iter()
            .find(|v| v.id == dep.version_id)
            .context("dependency version disappeared")?;
        ensure!(
            selected.version == dep.version,
            "dependency version label disagrees with the selected record"
        );
        let mut info = ctx.forge.get_mod(dep.mod_id, false).await?;
        info.name = dep.name.clone();
        candidates.push(prepare(ctx, info, selected).await?);
    }
    candidates.push(prepare(ctx, root.clone(), version.clone()).await?);
    // No download, prompt or archive scan occurs from this point onwards. The
    // same owner covers every mutation and relationship write, without reentry.
    let guard = server_transition::acquire(&ctx.dirs).await?;
    let subjects: Vec<_> = ids.iter().map(|id| format!("mod:forge:{id}")).collect();
    ctx.db.check_direct_subjects(&subjects)?;
    let prepared = server_transition::prepare_update(
        guard,
        &ctx.config,
        &ctx.dirs,
        ctx.container_mgr.as_ref(),
        None,
    )
    .await?;
    ctx.db.check_direct_subjects(&subjects)?;
    ensure!(
        snapshot(ctx, &ids)? == before,
        "installed state changed during preparation; retry"
    );
    let mut root_id = None;
    for candidate in candidates {
        root_id = Some(publish(ctx, candidate, &prepared)?);
    }
    super::record_dependency_edges_from_tree_prepared(
        &prepared,
        &ctx.db,
        &ctx.dirs,
        root_id.context("missing prepared root")?,
        nodes,
    )?;
    Ok(())
}
