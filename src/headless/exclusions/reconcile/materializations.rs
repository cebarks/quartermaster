//! Read-only owned placement planning and confined staging. Replacement requires
//! the exact prior creation proof; equal bytes never grant ownership.
use super::*;
use crate::{
    headless::provisioning::{
        confirm_source, stage_owned_materialization, PreparationInventory, PublishedFile,
        VerificationMode,
    },
    spt::layered::LayeredFiles,
};

pub(crate) struct MaterializationPlan {
    client: u32,
    policy: PolicySnapshot,
    placements: Vec<(PathBuf, PublishedFile, Option<OwnedMaterialization>)>,
    inventory_paths: Vec<PathBuf>,
    // Includes pending seeds/cache paths: a later source conflict must precede
    // the first owned publication, not be discovered after an earlier install.
    sources: Vec<PublishedFile>,
}

/// Read existing creation authority, never infer it from a receipt or digest.
pub(crate) fn materialization_owner(
    dirs: &QumaDirs,
    client: u32,
    path: &Path,
) -> Result<Option<OwnedMaterialization>> {
    let journal = load(&Scope::open(&dirs.root)?, client)?;
    Ok(journal
        .materializations
        .as_ref()
        .and_then(|record| record.files.get(path))
        .cloned())
}

/// Load the creation records once for a whole obsolete-publication preflight.
/// Callers must still verify each record against its actual private object.
pub(crate) fn materialization_owners(
    dirs: &QumaDirs,
    client: u32,
) -> Result<BTreeMap<PathBuf, OwnedMaterialization>> {
    let journal = load(&Scope::open(&dirs.root)?, client)?;
    Ok(journal
        .materializations
        .map(|record| record.files)
        .unwrap_or_default())
}

pub(crate) fn plan_materializations(
    dirs: &QumaDirs,
    policy: &PolicySnapshot,
    client: u32,
    inventory: &PreparationInventory,
    _mode: VerificationMode,
    mut replacements: BTreeMap<PathBuf, OwnedMaterialization>,
) -> Result<MaterializationPlan> {
    let protected = provisioning_preflight(dirs, policy, client, inventory.files.keys())?;
    let upper = Scope::open(&dirs.headless_upper(client))?;
    let mut placements = Vec::new();
    let mut sources = Vec::new();
    for (path, published) in &inventory.files {
        if protected.contains(path) {
            continue;
        }
        upper.validate(path)?;
        if let Some(old) = replacements.remove(path) {
            old.verify_full(&upper.scoped, path)?;
            sources.push(published.clone());
            placements.push((path.clone(), published.clone(), Some(old)));
        } else if upper.identity(path)?.is_none() {
            if upper.scoped.blocks_lower_layer(path)? {
                bail!("private creation destination is masked: {}", path.display());
            }
            sources.push(published.clone());
            if materializable(path) {
                placements.push((path.clone(), published.clone(), None));
            }
        }
    }
    if !replacements.is_empty() {
        bail!("replacement destination is outside the current unprotected inventory");
    }
    Ok(MaterializationPlan {
        client,
        policy: policy.clone(),
        placements,
        inventory_paths: inventory.files.keys().cloned().collect(),
        sources,
    })
}

pub(crate) fn apply_materializations(
    dirs: &QumaDirs,
    client: u32,
    plan: MaterializationPlan,
    guard: &PreparationGuard,
) -> Result<()> {
    guard.validate(dirs, client)?;
    if plan.client != client {
        bail!("private materialization plan belongs to another client");
    }
    if plan.placements.is_empty() {
        return Ok(());
    }
    // A first v4 Install must satisfy native prerequisites before even creating
    // a stage. Incompatible legacy recovery stays durable as v3 on refusal.
    plan_install_activation(dirs, &plan.policy, client)?;
    let upper = ScopedDir::open(&dirs.headless_upper(client))?;
    let layers = LayeredFiles::open(dirs)?;
    let mut staged = Vec::new();
    for (path, published, old) in plan.placements {
        match stage_owned_materialization(&upper, &layers, &published, dirs, client, guard) {
            Ok((stage, new)) => staged.push((path, stage, new, old)),
            Err(error) => {
                // Before intent, remove only exact, fully verified stages that
                // this worker created. Unknown leftovers never get name-based GC.
                for (_, stage, new, _) in &staged {
                    if new.verify_full(&upper, stage).is_ok() {
                        let _ = upper.remove_file(stage);
                    }
                }
                return Err(error);
            }
        }
    }
    // Once the driver is entered, leave every stage on an error: a failed save
    // may already have made intent durable. Recovery alone may consume it then.
    preparation_batch::commit_installs(
        dirs,
        &plan.policy,
        client,
        guard,
        &staged,
        &plan.inventory_paths,
        || {
            guard.validate(dirs, client)?;
            layers.verify_identity()?;
            for published in &plan.sources {
                confirm_source(&layers, published)?;
            }
            layers.verify_identity()
        },
    )
}
