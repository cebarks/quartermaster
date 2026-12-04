//! Headless-only orchestration. Generic containers never acquire policy semantics.
use std::sync::Arc;

use anyhow::Result;
use parking_lot::Mutex;

use super::{runtime, PolicyOperationGuard, PolicySnapshot};
use crate::{container::ContainerManager, db::Database, dirs::QumaDirs};

pub(crate) fn acquire(dirs: &QumaDirs, client: u32) -> Result<Arc<PolicyOperationGuard>> {
    Ok(Arc::new(PolicyOperationGuard::acquire(dirs, client)?))
}

/// Acquire the bounded managed namespace in ascending order before destructive
/// multi-client work. Failure drops the partial set, before any lifecycle write.
pub(crate) fn acquire_all(dirs: &QumaDirs) -> Result<Vec<Arc<PolicyOperationGuard>>> {
    (1..=crate::config::MAX_HEADLESS_CLIENTS)
        .map(|client| acquire(dirs, client))
        .collect()
}

pub(crate) fn current_policy(db: &Mutex<Database>) -> Result<PolicySnapshot> {
    PolicySnapshot::load(&db.lock())
}

/// Once native Start is committed, retain both leases through its RPC even if
/// the caller is cancelled. Preparation itself never detaches a late start.
pub(crate) async fn start_owned(
    manager: &ContainerManager,
    dirs: &QumaDirs,
    client: u32,
    guard: Arc<PolicyOperationGuard>,
    transition: Arc<crate::server_transition::TransitionGuard>,
) -> Result<()> {
    transition.validate(dirs)?;
    guard.validate(dirs, client)?;
    let checked_dirs = dirs.clone();
    let checked_transition = transition.clone();
    let checked_guard = guard.clone();
    tokio::task::spawn_blocking(move || {
        checked_transition.validate(&checked_dirs)?;
        checked_guard.validate(&checked_dirs, client)?;
        runtime::require_host_view(&checked_dirs, client)
    })
    .await??;
    let manager = manager.clone();
    let dirs = dirs.clone();
    tokio::spawn(async move {
        transition.validate(&dirs)?;
        guard.validate(&dirs, client)?;
        manager.start(&format!("fika-headless-{client}")).await
    })
    .await?
}

/// Caller owns installation then client exclusion across preceding stop/start.
/// Dropping this future during preparation cannot issue a native Start request.
/// Pass the current desired affinity for private config preparation before mount.
pub(crate) async fn start_locked(
    manager: &ContainerManager,
    dirs: &QumaDirs,
    db: &Mutex<Database>,
    client: u32,
    physical_cores_only: Option<bool>,
    guard: Arc<PolicyOperationGuard>,
    transition: Arc<crate::server_transition::TransitionGuard>,
) -> Result<()> {
    transition.validate(dirs)?;
    guard.validate(dirs, client)?;
    let policy = current_policy(db)?;
    runtime::prepare_stopped_client(
        manager,
        dirs,
        policy,
        client,
        physical_cores_only,
        guard.clone(),
        transition.clone(),
    )
    .await?;
    start_owned(manager, dirs, client, guard, transition).await
}

pub(crate) async fn restart_locked(
    manager: &ContainerManager,
    dirs: &QumaDirs,
    db: &Mutex<Database>,
    client: u32,
    physical_cores_only: Option<bool>,
    guard: Arc<PolicyOperationGuard>,
    transition: Arc<crate::server_transition::TransitionGuard>,
) -> Result<()> {
    transition.validate(dirs)?;
    guard.validate(dirs, client)?;
    let name = format!("fika-headless-{client}");
    if manager.is_running(&name).await? {
        manager.stop(&name).await?;
    }
    start_locked(
        manager,
        dirs,
        db,
        client,
        physical_cores_only,
        guard,
        transition,
    )
    .await
}
