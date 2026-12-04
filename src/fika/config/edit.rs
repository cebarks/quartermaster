//! Authority for the four comment-preserving Fika configuration writers.
#[cfg(test)]
mod tests;

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{bail, Context, Result};
use jsonc_parser::cst::CstRootNode;

use crate::config::Config;
use crate::container::ContainerManager;
use crate::dirs::QumaDirs;
use crate::headless::exclusions::PolicyOperationGuard;
use crate::server_transition::{self, PreparedPublication, PreparedUpdate, TransitionGuard};

#[derive(Clone, Debug, PartialEq, Eq)]
enum Destination {
    MountedMerge,
    PrivateUpper,
    Publication,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Target {
    destination: Destination,
    path: PathBuf,
    relative: String,
}

fn resolve_target(dirs: &QumaDirs) -> Result<Target> {
    let relative = dirs.server_mod_relative_path("fika-server/assets/configs/fika.jsonc")?;
    let path = super::fika_config_path(dirs)?;
    let destination = if !dirs.is_legacy() && path == dirs.spt_runtime().join(&relative) {
        Destination::MountedMerge
    } else if !dirs.is_legacy() && path == dirs.runtime_upper().join(&relative) {
        Destination::PrivateUpper
    } else if path == dirs.mod_overlay().join(&relative) || path == dirs.spt_server.join(&relative)
    {
        Destination::Publication
    } else {
        bail!("unclassified Fika configuration destination");
    };
    // Classification must not be bypassed with an alias into another backing layer.
    let root = crate::spt::scoped::ScopedDir::open(&dirs.root)?;
    root.require_unaliased_directories(path.strip_prefix(&dirs.root)?)?;
    Ok(Target {
        destination,
        path,
        relative,
    })
}

/// Retains installation ownership through the CST worker. Only shared/base/legacy
/// destinations retain stopped-consumer publication authority; private edits do not.
pub(crate) struct FikaEditPermit {
    transition: Arc<TransitionGuard>,
    publication: Option<PreparedPublication>,
    target: Target,
}

impl FikaEditPermit {
    /// Revalidate destination/classification immediately before persistence inside
    /// the synchronous CST worker, under its existing config lock.
    pub(crate) fn path(&self, dirs: &QumaDirs) -> Result<PathBuf> {
        self.transition.validate(dirs)?;
        let current = resolve_target(dirs)?;
        if current != self.target {
            bail!("Fika configuration destination changed; retry the edit");
        }
        if let Some(publication) = &self.publication {
            publication.validate_paths(dirs, [current.relative.as_str()])?;
        }
        Ok(current.path)
    }

    pub(crate) fn write(&self, dirs: &QumaDirs, cst: &CstRootNode) -> Result<()> {
        super::write_fika_cst(cst, &self.path(dirs)?)
    }

    pub(crate) fn prepared_update(&self) -> Option<PreparedUpdate> {
        self.publication
            .as_ref()
            .map(|p| p.prepared_update().clone())
    }
}

/// Acquire async authority before taking Fika/SVM/DB locks. Convergence lends its
/// complete ascending client guard set; standalone web/service callers pass None.
pub(crate) async fn prepare_fika_edit(
    transition: Arc<TransitionGuard>,
    config: &Config,
    dirs: &QumaDirs,
    manager: Option<&ContainerManager>,
    svm: Option<Arc<parking_lot::RwLock<Option<crate::svm::SvmManager>>>>,
    guards: Option<&[Arc<PolicyOperationGuard>]>,
) -> Result<FikaEditPermit> {
    transition.validate(dirs)?;
    let held = transition.clone();
    let owned = dirs.clone();
    let target = tokio::task::spawn_blocking(move || {
        held.validate(&owned)?;
        resolve_target(&owned)
    })
    .await??;
    let publication = if target.destination == Destination::Publication {
        let guidance = "Fika configuration is shared/base publication; stop SPT and all managed headless clients, then retry";
        let prepared =
            server_transition::prepare_update(transition.clone(), config, dirs, manager, svm)
                .await
                .context(guidance)?;
        Some(
            match guards {
                Some(guards) => {
                    server_transition::prepare_publication_with_guards(
                        prepared,
                        dirs,
                        manager,
                        guards.to_vec(),
                    )
                    .await
                }
                None => server_transition::prepare_publication(prepared, dirs, manager).await,
            }
            .context(guidance)?,
        )
    } else {
        None
    };
    let permit = FikaEditPermit {
        transition,
        publication,
        target,
    };
    permit.path(dirs)?;
    Ok(permit)
}
