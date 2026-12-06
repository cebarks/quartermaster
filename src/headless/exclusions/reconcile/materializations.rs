//! Read-only Install planning and confined staging. Replacement and retirement
//! remain separate proof-requiring operations, not digest-based adoption here.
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
    installs: Vec<(PathBuf, PublishedFile)>,
    // Includes pending seeds/cache paths: a later source conflict must precede
    // the first owned publication, not be discovered after an earlier install.
    sources: Vec<PublishedFile>,
}

pub(crate) fn plan_materializations(
    dirs: &QumaDirs,
    policy: &PolicySnapshot,
    client: u32,
    inventory: &PreparationInventory,
    _mode: VerificationMode,
) -> Result<MaterializationPlan> {
    let protected = provisioning_preflight(dirs, policy, client, inventory.files.keys())?;
    let upper = Scope::open(&dirs.headless_upper(client))?;
    let mut installs = Vec::new();
    let mut sources = Vec::new();
    for (path, published) in &inventory.files {
        if protected.contains(path) {
            continue;
        }
        upper.validate(path)?;
        if upper.identity(path)?.is_none() {
            if upper.scoped.blocks_lower_layer(path)? {
                bail!("private creation destination is masked: {}", path.display());
            }
            sources.push(published.clone());
            if materializable(path) {
                installs.push((path.clone(), published.clone()));
            }
        }
    }
    Ok(MaterializationPlan {
        client,
        policy: policy.clone(),
        installs,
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
    if plan.installs.is_empty() {
        return Ok(());
    }
    // A first v4 Install must satisfy native prerequisites before even creating
    // a stage. Incompatible legacy recovery stays durable as v3 on refusal.
    plan_install_activation(dirs, &plan.policy, client)?;
    let upper = ScopedDir::open(&dirs.headless_upper(client))?;
    let layers = LayeredFiles::open(dirs)?;
    let mut staged = Vec::new();
    for (path, published) in plan.installs {
        match stage_owned_materialization(&upper, &layers, &published, dirs, client, guard) {
            Ok((stage, new)) => staged.push((path, stage, new)),
            Err(error) => {
                // Before intent, remove only exact, fully verified stages that
                // this worker created. Unknown leftovers never get name-based GC.
                for (_, stage, new) in &staged {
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
    preparation_batch::commit_installs(dirs, &plan.policy, client, guard, &staged, || {
        guard.validate(dirs, client)?;
        layers.verify_identity()?;
        for published in &plan.sources {
            confirm_source(&layers, published)?;
        }
        layers.verify_identity()
    })
}
