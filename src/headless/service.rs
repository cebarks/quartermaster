use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use bollard::container::LogOutput;
use futures_util::StreamExt;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tokio::sync::{broadcast, RwLock};

use crate::client::{ClientHealth, ClientState};
use crate::config::Config;
use crate::container::ContainerManager;
use crate::db::Database;
use crate::dirs::QumaDirs;
use crate::fika::client::FikaClient;
use crate::forge::client::ForgeClient;
use crate::headless::{HeadlessError, OperationTracker};
use crate::spt::headless::EHeadlessStatus;
use crate::web::sse::ServerEvent;

struct ConvergingServiceGuard(Arc<AtomicBool>);

impl Drop for ConvergingServiceGuard {
    fn drop(&mut self) {
        self.0.store(false, std::sync::atomic::Ordering::Release);
    }
}

fn native_mutation_allowed(b1_enabled: bool, has_b1_views: bool) -> bool {
    b1_enabled || !has_b1_views
}

// This operation receipt records the configuration delta and exact instances.
// Existing per-instance retirement receipts, not a second progress counter,
// establish which members have already been retired after an interruption.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct B1RetirementPlan {
    original: crate::config::HeadlessConfig,
    updated: crate::config::HeadlessConfig,
    indices: Vec<u32>,
    survivors: Vec<u32>,
    views: Vec<crate::headless::b1::View>,
}

fn b1_retirement_path(dirs: &QumaDirs) -> PathBuf {
    dirs.root.join("headless-policy/retirement-operation.json")
}

fn read_b1_retirement(dirs: &QumaDirs) -> anyhow::Result<Option<B1RetirementPlan>> {
    let Some(plan) = crate::headless::b1::read_json::<B1RetirementPlan>(&b1_retirement_path(dirs))?
    else {
        return Ok(None);
    };
    let count = plan.original.client_count();
    let first = plan.indices.first().copied().unwrap_or(0);
    anyhow::ensure!(
        plan.original.immutable_generations
            && plan.updated.immutable_generations
            && count <= crate::config::MAX_HEADLESS_CLIENTS
            && first > 0
            && first <= count
            && plan.indices == (first..=count).collect::<Vec<_>>()
            && plan.views.iter().map(|view| view.index).collect::<Vec<_>>() == plan.indices,
        "Invalid pending B1 retirement range; preserve the receipt"
    );
    let mut expected = plan.original.clone();
    expected.clients = plan
        .survivors
        .iter()
        .map(|&index| {
            plan.original
                .clients
                .get(index.wrapping_sub(1) as usize)
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("Invalid pending survivor index"))
        })
        .collect::<anyhow::Result<_>>()?;
    anyhow::ensure!(
        expected == plan.updated
            && plan
                .original
                .clients
                .iter()
                .all(|client| client.profile_id.is_some())
            && plan.survivors.windows(2).all(|pair| pair[0] < pair[1]),
        "Pending B1 survivor mapping differs from its original assignment"
    );
    for view in &plan.views {
        anyhow::ensure!(
            view.instance.len() == 32
                && view.instance.bytes().all(|byte| byte.is_ascii_hexdigit())
                && view
                    .binding
                    .as_ref()
                    .is_some_and(|binding| binding.id.len() == 64
                        && binding.id.bytes().all(|byte| byte.is_ascii_hexdigit()))
                && view
                    .roots
                    .get("profile_id")
                    .and_then(serde_json::Value::as_str)
                    == plan.original.clients[(view.index - 1) as usize]
                        .profile_id
                        .as_deref()
                && view.bootstrap.is_none()
                && view.pending.is_none()
                && view.start_id.is_none(),
            "Invalid exact instance in pending B1 retirement"
        );
    }
    Ok(Some(plan))
}

pub(crate) fn b1_retirement_pending(dirs: &QumaDirs) -> anyhow::Result<bool> {
    Ok(read_b1_retirement(dirs)?.is_some())
}

fn save_b1_config_locked(
    path: &std::path::Path,
    handle: &parking_lot::RwLock<Config>,
    expected: &crate::config::HeadlessConfig,
    replacement: &crate::config::HeadlessConfig,
) -> anyhow::Result<()> {
    let mut fresh = Config::load_with_env(path)?;
    anyhow::ensure!(fresh.headless.as_ref() == Some(expected), "Headless configuration changed; preserve the pending retirement and reconcile its configuration");
    fresh.headless = Some(replacement.clone());
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(std::path::Path::new("."));
    use std::{io::Write, os::unix::fs::PermissionsExt};
    let mut stage = tempfile::NamedTempFile::new_in(parent)?;
    stage
        .as_file()
        .set_permissions(std::fs::Permissions::from_mode(0o600))?;
    stage.write_all(toml::to_string_pretty(&fresh)?.as_bytes())?;
    stage.as_file().sync_all()?;
    stage.persist(path)?;
    std::fs::File::open(parent)?.sync_all()?;
    *handle.write() = fresh;
    Ok(())
}

#[cfg(test)]
fn save_b1_config(
    path: &std::path::Path,
    lock: &Mutex<()>,
    handle: &parking_lot::RwLock<Config>,
    expected: &crate::config::HeadlessConfig,
    replacement: &crate::config::HeadlessConfig,
) -> anyhow::Result<()> {
    let _lock = lock.lock();
    save_b1_config_locked(path, handle, expected, replacement)
}

#[derive(Debug, Clone, Copy)]
pub enum LifecycleAction {
    Start,
    Stop,
    Restart,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum GracefulResult {
    Exited,
    Timeout,
}

#[derive(Debug, Clone, Serialize)]
pub struct LogLine {
    pub stream: String,
    pub message: String,
}

pub struct HeadlessService {
    pub(crate) container_mgr: ContainerManager,
    pub(crate) config: Arc<parking_lot::RwLock<Config>>,
    pub(crate) config_path: PathBuf,
    pub(crate) config_lock: Arc<Mutex<()>>,
    pub(crate) dirs: Arc<QumaDirs>,
    pub(crate) db: Arc<Mutex<Database>>,
    pub(crate) converging: Arc<AtomicBool>,
    pub(crate) client_states: Arc<RwLock<Vec<ClientState>>>,
    pub(crate) fika_client: Option<Arc<FikaClient>>,
    pub(crate) fika_config_lock: Arc<Mutex<()>>,
    pub(crate) forge: ForgeClient,
    pub(crate) operations: OperationTracker,
    pub(crate) events: broadcast::Sender<ServerEvent>,
}

impl HeadlessService {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        container_mgr: ContainerManager,
        config: Arc<parking_lot::RwLock<Config>>,
        config_path: PathBuf,
        config_lock: Arc<Mutex<()>>,
        dirs: Arc<QumaDirs>,
        db: Arc<Mutex<Database>>,
        converging: Arc<AtomicBool>,
        client_states: Arc<RwLock<Vec<ClientState>>>,
        fika_client: Option<Arc<FikaClient>>,
        fika_config_lock: Arc<Mutex<()>>,
        forge: ForgeClient,
        events: broadcast::Sender<ServerEvent>,
    ) -> Self {
        Self {
            container_mgr,
            config,
            config_path,
            config_lock,
            dirs,
            db,
            converging,
            client_states,
            fika_client,
            fika_config_lock,
            forge,
            operations: OperationTracker::new(),
            events,
        }
    }

    pub fn client_states(&self) -> Arc<RwLock<Vec<ClientState>>> {
        Arc::clone(&self.client_states)
    }

    pub fn operations(&self) -> &OperationTracker {
        &self.operations
    }

    fn spt_client(&self) -> crate::spt::server::SptClient {
        let config = self.config.read();
        let (host, port) = crate::server_detect::resolve_server_addr(&config, &self.dirs);
        crate::spt::server::SptClient::new(&host, port)
            .expect("SptClient construction should not fail")
    }

    fn persist_config(&self, mutate: impl FnOnce(&mut Config)) -> Result<(), HeadlessError> {
        let _guard = self.config_lock.lock();
        if b1_retirement_pending(&self.dirs).map_err(HeadlessError::Internal)? {
            return Err(HeadlessError::Internal(anyhow::anyhow!("B1 retirement is pending; select Force Converge on the Headless page before changing clients")));
        }
        let mut fresh = Config::load_with_env(&self.config_path)
            .map_err(|e| HeadlessError::ConfigError(e.to_string()))?;
        mutate(&mut fresh);
        fresh
            .save(&self.config_path)
            .map_err(|e| HeadlessError::ConfigError(e.to_string()))?;
        *self.config.write() = fresh;
        Ok(())
    }

    fn spawn_convergence(
        &self,
        headless_config: crate::config::HeadlessConfig,
    ) -> crate::headless::OperationId {
        let op_id = self.operations.start();
        let mgr = self.container_mgr.clone();
        let config = self.config.read().clone();
        let dirs = Arc::clone(&self.dirs);
        let spt_client = self.spt_client();
        let forge = self.forge.clone();
        let converging = Arc::clone(&self.converging);
        let db = Arc::clone(&self.db);
        let ops = self.operations.clone();
        let client_states = self.client_states.clone();
        let events = self.events.clone();

        tokio::spawn(async move {
            let ctx = crate::client::converge::ConvergeContext {
                container_mgr: &mgr,
                headless_config: &headless_config,
                config: &config,
                dirs: &dirs,
                spt_client: &spt_client,
                forge: &forge,
                converging: &converging,
                db: &db,
                client_states: Some(client_states),
            };
            match crate::client::converge::converge(&ctx).await {
                Ok(()) => {
                    ops.complete(&op_id);
                    let _ = events.send(ServerEvent::HeadlessChanged);
                }
                Err(e) => {
                    ops.fail(&op_id, e.to_string());
                    let _ = events.send(ServerEvent::HeadlessChanged);
                }
            }
        });
        op_id
    }

    pub async fn status(&self) -> Vec<ClientState> {
        self.client_states.read().await.clone()
    }

    pub async fn client_lifecycle(
        &self,
        index: u32,
        action: LifecycleAction,
    ) -> Result<(), HeadlessError> {
        let container_name = {
            let states = self.client_states.read().await;
            states
                .iter()
                .find(|c| c.index == index)
                .map(|c| c.container_name.clone())
                .ok_or(HeadlessError::ClientNotFound(index))?
        };

        let config = self.config.read().clone();
        if crate::headless::b1::enabled(&config) {
            let spt = self.spt_client();
            let ctx = crate::headless::b1::Context {
                dirs: &self.dirs,
                manager: &self.container_mgr,
                db: &self.db,
                spt: &spt,
                config: &config,
            };
            let result = match action {
                LifecycleAction::Start => crate::headless::b1::switch::start(ctx, index).await,
                LifecycleAction::Stop => crate::headless::b1::switch::stop(ctx, index).await,
                LifecycleAction::Restart => {
                    let timeout = config.headless.as_ref().map_or(u32::MAX, |headless| {
                        u32::try_from(headless.server_ready_timeout).unwrap_or(u32::MAX)
                    });
                    crate::headless::b1::switch::restart(ctx, index, timeout).await
                }
            };
            result.map_err(|e| HeadlessError::ContainerError(e.to_string()))?;
            let mut states = self.client_states.write().await;
            if let Some(client) = states.iter_mut().find(|client| client.index == index) {
                match action {
                    LifecycleAction::Start | LifecycleAction::Restart => {
                        client.consecutive_failures = 0;
                        client.health = ClientHealth::Degraded;
                        client.manually_stopped = false;
                    }
                    LifecycleAction::Stop => client.manually_stopped = true,
                }
            }
            return Ok(());
        }

        let transition = if matches!(action, LifecycleAction::Stop) {
            None
        } else {
            Some(
                crate::server_transition::acquire(&self.dirs)
                    .await
                    .map_err(HeadlessError::Internal)?,
            )
        };
        let guard = crate::headless::exclusions::lifecycle::acquire(&self.dirs, index)
            .map_err(HeadlessError::Internal)?;
        let preparation = transition
            .map(|transition| {
                crate::headless::exclusions::PreparationGuard::from_held(
                    &self.dirs,
                    index,
                    transition,
                    guard.clone(),
                )
            })
            .transpose()
            .map_err(HeadlessError::Internal)?;

        let result = match action {
            LifecycleAction::Start => {
                crate::headless::exclusions::lifecycle::start_locked(
                    &self.container_mgr,
                    &self.dirs,
                    &self.spt_client(),
                    &self.db,
                    index,
                    preparation
                        .as_ref()
                        .expect("Start acquired preparation authority")
                        .clone(),
                )
                .await
            }
            LifecycleAction::Stop => self.container_mgr.stop(&container_name).await,
            LifecycleAction::Restart => {
                crate::headless::exclusions::lifecycle::restart_locked(
                    &self.container_mgr,
                    &self.dirs,
                    &self.spt_client(),
                    &self.db,
                    index,
                    preparation
                        .as_ref()
                        .expect("Restart acquired preparation authority")
                        .clone(),
                )
                .await
            }
        };

        result.map_err(|e| HeadlessError::ContainerError(e.to_string()))?;

        // Update client state
        let mut states = self.client_states.write().await;
        if let Some(client) = states.iter_mut().find(|c| c.index == index) {
            match action {
                LifecycleAction::Start | LifecycleAction::Restart => {
                    client.consecutive_failures = 0;
                    client.health = ClientHealth::Degraded;
                    client.manually_stopped = false;
                }
                LifecycleAction::Stop => {
                    client.manually_stopped = true;
                }
            }
        }

        Ok(())
    }

    async fn graceful_restart_b1(&self, index: u32) -> Result<GracefulResult, HeadlessError> {
        let (profile_id, fika_status, manually_stopped) = {
            let states = self.client_states.read().await;
            let client = states
                .iter()
                .find(|client| client.index == index)
                .ok_or(HeadlessError::ClientNotFound(index))?;
            (
                client.profile_id.clone(),
                client.fika_status.clone(),
                client.manually_stopped,
            )
        };
        if fika_status == Some(EHeadlessStatus::InRaid) {
            return Err(HeadlessError::ClientInRaid {
                clients: vec![index],
            });
        }
        let profile_id = profile_id
            .filter(|profile| !profile.is_empty())
            .ok_or_else(|| HeadlessError::Internal(anyhow::anyhow!("No profile ID")))?;
        let auto_restart = |config: &Config| {
            config.headless.as_ref().is_some_and(|headless| {
                headless.immutable_generations
                    && headless.restart_policy == crate::config::RestartPolicy::Auto
            })
        };
        let sealed = {
            let transition = crate::server_transition::acquire(&self.dirs)
                .await
                .map_err(HeadlessError::Internal)?;
            let policy = crate::headless::exclusions::lifecycle::acquire(&self.dirs, index)
                .map_err(HeadlessError::Internal)?;
            let view = crate::headless::b1::read_view(&self.dirs, index)
                .map_err(HeadlessError::Internal)?
                .ok_or_else(|| HeadlessError::Internal(anyhow::anyhow!("B1 view is missing")))?;
            if view.bootstrap.is_some()
                || view.start_id.is_some()
                || view.pending.is_some()
                || view
                    .roots
                    .get("profile_id")
                    .and_then(serde_json::Value::as_str)
                    != Some(profile_id.as_str())
            {
                return Err(HeadlessError::Internal(anyhow::anyhow!(
                    "B1 client/profile is unresolved; refusing graceful shutdown"
                )));
            }
            let config = self.config.read().clone();
            let spt = self.spt_client();
            let ctx = crate::headless::b1::Context {
                dirs: &self.dirs,
                manager: &self.container_mgr,
                db: &self.db,
                spt: &spt,
                config: &config,
            };
            if auto_restart(&config) && !manually_stopped {
                crate::headless::b1::binding::inspect_for_start(
                    ctx,
                    &view,
                    crate::client::ntsync::DeviceId::live_ntsync(),
                )
                .await
            } else {
                crate::headless::b1::binding::inspect(ctx, &view).await
            }
            .map_err(HeadlessError::Internal)?;
            self.fika_client
                .as_ref()
                .ok_or(HeadlessError::NoFikaClient)?
                .shutdown_headless(&profile_id)
                .await
                .map_err(|error| HeadlessError::FikaError(error.to_string()))?;
            drop(policy);
            drop(transition);
            view
        };

        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
        while tokio::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            let transition = crate::server_transition::acquire(&self.dirs)
                .await
                .map_err(HeadlessError::Internal)?;
            let policy = crate::headless::exclusions::lifecycle::acquire(&self.dirs, index)
                .map_err(HeadlessError::Internal)?;
            let current = crate::headless::b1::read_view(&self.dirs, index)
                .map_err(HeadlessError::Internal)?;
            if current.as_ref() != Some(&sealed) {
                return Err(HeadlessError::Internal(anyhow::anyhow!("B1 client view changed during graceful shutdown; refusing observation or automatic restart")));
            }
            let config = self.config.read().clone();
            let spt = self.spt_client();
            let ctx = crate::headless::b1::Context {
                dirs: &self.dirs,
                manager: &self.container_mgr,
                db: &self.db,
                spt: &spt,
                config: &config,
            };
            let (info, running) = crate::headless::b1::binding::inspect_with_running(ctx, &sealed)
                .await
                .map_err(HeadlessError::Internal)?;
            if !running {
                let stopped = manually_stopped
                    || self
                        .client_states
                        .read()
                        .await
                        .iter()
                        .find(|client| client.index == index)
                        .is_none_or(|client| client.manually_stopped);
                if !auto_restart(&config) || stopped {
                    return Ok(GracefulResult::Exited);
                }
                // Auto may have been enabled while waiting. Use the exit inspection
                // to validate the mapping without probing it on running polls.
                crate::headless::b1::binding::verify_start_mapping(
                    ctx,
                    &info,
                    crate::client::ntsync::DeviceId::live_ntsync(),
                )
                .map_err(HeadlessError::Internal)?;
                let configured = config
                    .headless
                    .as_ref()
                    .and_then(|headless| headless.clients.get((index - 1) as usize));
                if !configured.is_some_and(|client| {
                    client
                        .profile_id
                        .as_deref()
                        .is_none_or(|pin| pin == profile_id.as_str())
                }) || !crate::spt::profiles::has_headless_profile(&self.dirs, &profile_id)
                {
                    return Err(HeadlessError::Internal(anyhow::anyhow!("B1 profile assignment changed or is no longer headless; refusing automatic restart")));
                }
                // Keep the same T/P authority from identity comparison through
                // Start; releasing and reacquiring here could launch a new view.
                let generation = crate::headless::b1::generation::publish(ctx, &transition)
                    .await
                    .map_err(HeadlessError::Internal)?;
                let mut view = sealed.clone();
                crate::headless::b1::switch::mount_target(
                    ctx,
                    &transition,
                    &policy,
                    &mut view,
                    &generation,
                )
                .await
                .map_err(HeadlessError::Internal)?;
                crate::headless::b1::switch::launch(
                    ctx,
                    &transition,
                    &policy,
                    &mut view,
                    &generation,
                )
                .await
                .map_err(HeadlessError::Internal)?;
                if let Some(client) = self
                    .client_states
                    .write()
                    .await
                    .iter_mut()
                    .find(|client| client.index == index)
                {
                    client.consecutive_failures = 0;
                    client.health = ClientHealth::Degraded;
                    client.manually_stopped = false;
                }
                return Ok(GracefulResult::Exited);
            }
        }
        Ok(GracefulResult::Timeout)
    }

    pub async fn graceful_restart(&self, index: u32) -> Result<GracefulResult, HeadlessError> {
        if crate::headless::b1::enabled(&self.config.read()) {
            return self.graceful_restart_b1(index).await;
        }
        let transition = crate::server_transition::acquire(&self.dirs)
            .await
            .map_err(HeadlessError::Internal)?;
        let policy = crate::headless::exclusions::lifecycle::acquire(&self.dirs, index)
            .map_err(HeadlessError::Internal)?;
        let guard = crate::headless::exclusions::PreparationGuard::from_held(
            &self.dirs, index, transition, policy,
        )
        .map_err(HeadlessError::Internal)?;
        let (profile_id, fika_status) = {
            let states = self.client_states.read().await;
            let client = states
                .iter()
                .find(|c| c.index == index)
                .ok_or(HeadlessError::ClientNotFound(index))?;
            (client.profile_id.clone(), client.fika_status.clone())
        };

        if fika_status == Some(EHeadlessStatus::InRaid) {
            return Err(HeadlessError::ClientInRaid {
                clients: vec![index],
            });
        }

        let profile_id = profile_id
            .filter(|p| !p.is_empty())
            .ok_or_else(|| HeadlessError::Internal(anyhow::anyhow!("No profile ID")))?;

        let fika_client = self
            .fika_client
            .as_ref()
            .ok_or(HeadlessError::NoFikaClient)?;

        fika_client
            .shutdown_headless(&profile_id)
            .await
            .map_err(|e| HeadlessError::FikaError(e.to_string()))?;

        // Poll for exit (2s interval, 30s timeout)
        let container_name = crate::client::converge::client_container_name(index);
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
        while tokio::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            if !self
                .container_mgr
                .is_running(&container_name)
                .await
                .unwrap_or(true)
            {
                // This endpoint historically delegated the restart to the Auto
                // exit watcher. Keep that policy/manual-stop decision, but own
                // the complete guarded sequence instead of racing that watcher.
                let auto = self
                    .config
                    .read()
                    .headless
                    .as_ref()
                    .is_some_and(|h| h.restart_policy == crate::config::RestartPolicy::Auto);
                let manually_stopped = self
                    .client_states
                    .read()
                    .await
                    .iter()
                    .find(|c| c.index == index)
                    .is_none_or(|c| c.manually_stopped);
                if !auto || manually_stopped {
                    return Ok(GracefulResult::Exited);
                }
                crate::headless::exclusions::lifecycle::start_locked(
                    &self.container_mgr,
                    &self.dirs,
                    &self.spt_client(),
                    &self.db,
                    index,
                    guard.clone(),
                )
                .await
                .map_err(HeadlessError::Internal)?;
                if let Some(client) = self
                    .client_states
                    .write()
                    .await
                    .iter_mut()
                    .find(|c| c.index == index)
                {
                    client.consecutive_failures = 0;
                    client.health = ClientHealth::Degraded;
                    client.manually_stopped = false;
                }
                return Ok(GracefulResult::Exited);
            }
        }

        Ok(GracefulResult::Timeout)
    }

    pub async fn rename(&self, index: u32, name: &str) -> Result<(), HeadlessError> {
        let profile_id = {
            let states = self.client_states.read().await;
            states
                .iter()
                .find(|c| c.index == index)
                .and_then(|c| c.profile_id.clone())
                .ok_or(HeadlessError::ClientNotFound(index))?
        };

        let dirs = Arc::clone(&self.dirs);
        let new_name = name.trim().to_string();
        let fika_config_lock = Arc::clone(&self.fika_config_lock);

        tokio::task::spawn_blocking(move || {
            let _guard = fika_config_lock.lock();
            let path = crate::fika::config::fika_config_path(&dirs)
                .map_err(|e| HeadlessError::ConfigError(e.to_string()))?;

            let config = crate::fika::config::read_fika_config(&path)
                .map_err(|e| HeadlessError::ConfigError(e.to_string()))?;
            let mut aliases = config.headless.profiles.aliases;

            if new_name.is_empty() {
                aliases.remove(&profile_id);
            } else {
                aliases.insert(profile_id.clone(), new_name);
            }

            let cst = crate::fika::config::read_fika_cst(&path)
                .map_err(|e| HeadlessError::ConfigError(e.to_string()))?;
            let root = cst.object_value_or_set();
            if let Some(headless) = root.object_value("headless") {
                if let Some(profiles) = headless.object_value("profiles") {
                    let alias_entries: Vec<(String, jsonc_parser::cst::CstInputValue)> = aliases
                        .into_iter()
                        .map(|(k, v)| (k, jsonc_parser::cst::CstInputValue::String(v)))
                        .collect();
                    match profiles.get("aliases") {
                        Some(prop) => {
                            prop.set_value(jsonc_parser::cst::CstInputValue::Object(alias_entries))
                        }
                        None => {
                            profiles.append(
                                "aliases",
                                jsonc_parser::cst::CstInputValue::Object(alias_entries),
                            );
                        }
                    }
                }
            }
            crate::fika::config::write_fika_cst(&cst, &path)
                .map_err(|e| HeadlessError::ConfigError(e.to_string()))?;

            Ok::<(), HeadlessError>(())
        })
        .await
        .map_err(|e| HeadlessError::Internal(e.into()))?
    }

    pub async fn set_image(&self, index: u32, image: Option<String>) -> Result<(), HeadlessError> {
        let _guard = self.config_lock.lock();
        let mut config = Config::load_with_env(&self.config_path)
            .map_err(|e| HeadlessError::ConfigError(e.to_string()))?;

        let headless = config
            .headless
            .as_mut()
            .ok_or(HeadlessError::NotConfigured)?;

        let client_index = (index as usize)
            .checked_sub(1)
            .ok_or(HeadlessError::ClientNotFound(index))?;
        if client_index >= headless.clients.len() {
            return Err(HeadlessError::ClientNotFound(index));
        }
        if b1_retirement_pending(&self.dirs).map_err(HeadlessError::Internal)? {
            return Err(HeadlessError::Internal(anyhow::anyhow!("B1 retirement is pending; select Force Converge on the Headless page before changing clients")));
        }
        let client_def = &mut headless.clients[client_index];

        client_def.image = match image {
            Some(img) if !img.is_empty() && img != headless.image => Some(img),
            _ => None,
        };

        config
            .save(&self.config_path)
            .map_err(|e| HeadlessError::ConfigError(e.to_string()))?;

        *self.config.write() = config;

        Ok(())
    }

    pub async fn start_raid(
        &self,
        index: u32,
        location_id: &str,
        time: i32,
        use_event: bool,
    ) -> Result<(), HeadlessError> {
        let profile_id = {
            let states = self.client_states.read().await;
            let client = states
                .iter()
                .find(|c| c.index == index)
                .ok_or(HeadlessError::ClientNotFound(index))?;

            if client.fika_status != Some(EHeadlessStatus::Ready) {
                return Err(HeadlessError::Internal(anyhow::anyhow!(
                    "Client {index} is not READY"
                )));
            }

            client
                .profile_id
                .clone()
                .ok_or_else(|| HeadlessError::Internal(anyhow::anyhow!("No profile ID")))?
        };

        let fika_client = self
            .fika_client
            .as_ref()
            .ok_or(HeadlessError::NoFikaClient)?;

        let req = crate::fika::client::StartHeadlessRaidRequest {
            headless_session_id: profile_id,
            location_id: location_id.to_string(),
            time,
            time_and_weather_settings: None,
            use_event,
            side: 0,
            spawn_place: 0,
            metabolism_disabled: false,
            bot_settings: None,
            waves_settings: None,
            custom_raid_settings: None,
        };

        let resp = fika_client
            .start_headless_raid(&req)
            .await
            .map_err(|e| HeadlessError::FikaError(e.to_string()))?;

        if let Some(err) = resp.error {
            return Err(HeadlessError::FikaError(err));
        }

        Ok(())
    }

    pub fn logs(
        &self,
        index: u32,
        tail: usize,
        follow: bool,
    ) -> impl futures_util::Stream<Item = LogLine> {
        let container_name = crate::client::converge::client_container_name(index);
        self.container_mgr
            .log_stream(&container_name, tail, follow)
            .filter_map(|result| async {
                match result {
                    Ok(LogOutput::StdOut { message }) => Some(LogLine {
                        stream: "stdout".into(),
                        message: String::from_utf8_lossy(&message).into_owned(),
                    }),
                    Ok(LogOutput::StdErr { message }) => Some(LogLine {
                        stream: "stderr".into(),
                        message: String::from_utf8_lossy(&message).into_owned(),
                    }),
                    _ => None,
                }
            })
    }

    fn spawn_b1_retirement(
        &self,
        mut updated_config: crate::config::HeadlessConfig,
        indices: Vec<u32>,
        survivors: Vec<u32>,
        force: bool,
    ) -> crate::headless::OperationId {
        if indices.is_empty() {
            return self.spawn_convergence(updated_config);
        }
        let op_id = self.operations.start();
        let mgr = self.container_mgr.clone();
        let config = self.config.read().clone();
        let config_path = self.config_path.clone();
        let config_lock = Arc::clone(&self.config_lock);
        let config_handle = Arc::clone(&self.config);
        let dirs = Arc::clone(&self.dirs);
        let spt = self.spt_client();
        let db = Arc::clone(&self.db);
        let converging = Arc::clone(&self.converging);
        let forge = self.forge.clone();
        let ops = self.operations.clone();
        let events = self.events.clone();
        let client_states = Arc::clone(&self.client_states);

        tokio::spawn(async move {
            let fail = |error: String| {
                ops.fail(&op_id, error);
                let _ = events.send(ServerEvent::HeadlessChanged);
            };
            if converging
                .compare_exchange(
                    false,
                    true,
                    std::sync::atomic::Ordering::Acquire,
                    std::sync::atomic::Ordering::Relaxed,
                )
                .is_err()
            {
                fail("Convergence already in progress".into());
                return;
            }
            let _converging = ConvergingServiceGuard(converging.clone());
            let transition = match crate::server_transition::acquire(&dirs).await {
                Ok(transition) => transition,
                Err(error) => {
                    fail(format!("Server transition is busy or unsafe: {error}"));
                    return;
                }
            };
            let policies = match crate::headless::exclusions::lifecycle::acquire_all(&dirs) {
                Ok(guards) => guards,
                Err(error) => {
                    fail(format!("Headless lifecycle is busy or unsafe: {error}"));
                    return;
                }
            };
            if !crate::headless::b1::enabled(&config) {
                fail("B1 client state requires immutable generations to remain enabled".into());
                return;
            }
            if !force {
                let states = client_states.read().await;
                let in_raid = states
                    .iter()
                    .filter(|client| {
                        indices.contains(&client.index)
                            && matches!(client.fika_status, Some(EHeadlessStatus::InRaid))
                    })
                    .map(|client| client.index)
                    .collect::<Vec<_>>();
                if !in_raid.is_empty() {
                    fail(format!("Clients in raid cannot be retired: {in_raid:?}"));
                    return;
                }
            }
            let b1 = crate::headless::b1::Context {
                dirs: &dirs,
                manager: &mgr,
                db: &db,
                spt: &spt,
                config: &config,
            };
            // Do not stop or archive any client before proving the replacement
            // inventory, including both required Fika plugins, is available.
            if let Err(error) = crate::headless::b1::generation::publish(b1, &transition).await {
                fail(format!(
                    "Cannot certify the active headless release: {error}"
                ));
                return;
            }
            let prepare = async {
                use crate::headless::b1;
                if let Some(plan) = read_b1_retirement(&dirs)? {
                    anyhow::ensure!(
                        plan.indices == indices
                            && plan.survivors == survivors
                            && plan.updated == updated_config,
                        "A different B1 retirement is pending; select Force Converge on the Headless page"
                    );
                    return Ok::<_, anyhow::Error>(plan);
                }
                let original = config
                    .headless
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("Headless is not configured"))?;
                anyhow::ensure!(
                    original.client_count() <= crate::config::MAX_HEADLESS_CLIENTS,
                    "B1 client count exceeds guarded capacity"
                );
                let pinned = crate::client::converge::b1_profile_pins(
                    &crate::client::converge::ConvergeContext {
                        container_mgr: &mgr,
                        headless_config: original,
                        config: &config,
                        dirs: &dirs,
                        spt_client: &spt,
                        forge: &forge,
                        converging: &converging,
                        db: &db,
                        client_states: Some(Arc::clone(&client_states)),
                    },
                )
                .await?;
                anyhow::ensure!(
                    pinned
                        .clients
                        .iter()
                        .all(|client| client.profile_id.is_some()),
                    "Cannot retain every B1 profile assignment before retirement"
                );
                for index in 1..=original.client_count() {
                    anyhow::ensure!(
                        b1::read_view(&dirs, index)?.is_some(),
                        "Configured B1 client {index} has no durable view; refusing retirement"
                    );
                }
                anyhow::ensure!(
                    survivors.len() == updated_config.clients.len(),
                    "Invalid B1 survivor mapping"
                );
                for (client, old_index) in updated_config.clients.iter_mut().zip(&survivors) {
                    client.profile_id = pinned
                        .clients
                        .get((*old_index - 1) as usize)
                        .ok_or_else(|| anyhow::anyhow!("Invalid B1 survivor index"))?
                        .profile_id
                        .clone();
                }
                let views = indices
                    .iter()
                    .map(|&index| {
                        b1::read_view(&dirs, index)?
                            .ok_or_else(|| anyhow::anyhow!("B1 client {index} has no durable view"))
                    })
                    .collect::<anyhow::Result<Vec<_>>>()?;
                anyhow::ensure!(
                    views.iter().all(|view| view.bootstrap.is_none()
                        && view.start_id.is_none()
                        && view.pending.is_none()),
                    "Unresolved B1 lifecycle operation; reconcile it before retirement"
                );
                let plan = B1RetirementPlan {
                    original: pinned,
                    updated: updated_config.clone(),
                    indices: indices.clone(),
                    survivors: survivors.clone(),
                    views,
                };
                {
                    let _lock = config_lock.lock();
                    save_b1_config_locked(&config_path, &config_handle, original, &plan.original)?;
                    b1::write_json(&b1_retirement_path(&dirs), &plan)?;
                }
                Ok(plan)
            }
            .await;
            let plan = match prepare {
                Ok(plan) => plan,
                Err(error) => {
                    fail(format!(
                        "Cannot preserve B1 retirement assignments: {error:#}"
                    ));
                    return;
                }
            };
            if let Err(error) =
                crate::client::converge::validate_b1_profile_pins(&dirs, &plan.original).and_then(
                    |()| crate::client::converge::validate_b1_profile_pins(&dirs, &plan.updated),
                )
            {
                fail(format!("Cannot validate retained profiles: {error:#}"));
                return;
            }
            let fresh = {
                let _lock = config_lock.lock();
                Config::load_with_env(&config_path)
            };
            let fresh = match fresh {
                Ok(fresh) => fresh,
                Err(error) => {
                    fail(format!(
                        "Cannot reload the pending retirement configuration: {error:#}"
                    ));
                    return;
                }
            };
            let current = fresh.headless.clone();
            if current.as_ref() != Some(&plan.original) && current.as_ref() != Some(&plan.updated) {
                fail("Headless configuration differs from the pending retirement; preserve all receipts".into());
                return;
            }
            *config_handle.write() = fresh;
            updated_config = plan.updated.clone();
            for expected in &plan.views {
                let index = expected.index;
                let t = transition.clone();
                let p = policies[(index - 1) as usize].clone();
                match crate::headless::b1::switch::resume_retirement_locked(b1, expected, &t, &p)
                    .await
                {
                    Ok(true) => continue,
                    Ok(false) => (),
                    Err(error) => {
                        fail(format!(
                            "Cannot resume retired B1 client {index}: {error:#}"
                        ));
                        return;
                    }
                }
                let view = match crate::headless::b1::read_view(&dirs, index) {
                    Ok(Some(view)) => view,
                    Ok(None) => {
                        fail(format!("B1 client {index} has neither a live view nor proven retirement; preserve its receipts"));
                        return;
                    }
                    Err(error) => {
                        fail(format!("Cannot read B1 client {index} view: {error}"));
                        return;
                    }
                };
                let mut permitted = expected.clone();
                permitted.mount = view.mount.clone();
                if view != permitted {
                    fail(format!("B1 client {index} changed since retirement was recorded; preserve its receipts"));
                    return;
                }
                match crate::headless::b1::binding::inspect(b1, &view).await {
                    Ok(true) => {
                        let Some(binding) = view.binding.as_ref() else {
                            fail(format!("B1 client {index} binding missing"));
                            return;
                        };
                        if let Err(error) = mgr.stop(&binding.id).await {
                            fail(format!("Failed to stop exact B1 client {index}: {error}"));
                            return;
                        }
                    }
                    Ok(false) => (),
                    Err(error) => {
                        fail(format!(
                            "Cannot prove B1 client {index} identity/state: {error}"
                        ));
                        return;
                    }
                }
                if let Err(error) =
                    crate::headless::b1::switch::retire_locked(b1, index, &t, &p).await
                {
                    fail(format!("Failed to retire B1 client {index}: {error}"));
                    return;
                }
            }
            let commit = {
                let _lock = config_lock.lock();
                save_b1_config_locked(
                    &config_path,
                    &config_handle,
                    current
                        .as_ref()
                        .expect("pending plan checked configured headless"),
                    &updated_config,
                )
                .and_then(|()| {
                    std::fs::remove_file(b1_retirement_path(&dirs))?;
                    std::fs::File::open(crate::headless::b1::policy(&dirs))?.sync_all()?;
                    Ok(())
                })
            };
            if let Err(error) = commit {
                fail(format!("Failed to commit B1 retirement configuration; resume the recorded operation: {error:#}"));
                return;
            }
            drop(policies);
            drop(transition);
            drop(_converging);
            let config = config_handle.read().clone();
            let ctx = crate::client::converge::ConvergeContext {
                container_mgr: &mgr,
                headless_config: &updated_config,
                config: &config,
                dirs: &dirs,
                spt_client: &spt,
                forge: &forge,
                converging: &converging,
                db: &db,
                client_states: Some(client_states),
            };
            match crate::client::converge::converge(&ctx).await {
                Ok(()) => {
                    ops.complete(&op_id);
                    let _ = events.send(ServerEvent::HeadlessChanged);
                }
                Err(error) => fail(error.to_string()),
            }
        });
        op_id
    }

    pub async fn scale(
        &self,
        target: u32,
        force: bool,
    ) -> Result<crate::headless::OperationId, HeadlessError> {
        if target > crate::config::MAX_HEADLESS_CLIENTS {
            return Err(HeadlessError::MaxClientsReached);
        }

        let mut headless_config = self
            .config
            .read()
            .headless
            .clone()
            .ok_or(HeadlessError::NotConfigured)?;

        let current = headless_config.client_count();
        let b1_enabled = crate::headless::b1::enabled(&self.config.read());
        let has_b1_views = (1..=crate::config::MAX_HEADLESS_CLIENTS)
            .map(|index| crate::headless::b1::read_view(&self.dirs, index))
            .collect::<Result<Vec<_>, _>>()
            .map_err(HeadlessError::Internal)?
            .into_iter()
            .any(|view| view.is_some());
        if has_b1_views && !b1_enabled {
            return Err(HeadlessError::Internal(anyhow::anyhow!(
                "B1 client state exists while immutable generations are disabled; refusing native mutation"
            )));
        }
        let current_state_count = self.client_states.read().await.len() as u32;

        if target < current_state_count && !force {
            let in_raid_clients: Vec<u32> = self
                .client_states
                .read()
                .await
                .iter()
                .filter(|c| matches!(c.fika_status, Some(EHeadlessStatus::InRaid)))
                .filter(|c| c.index >= target)
                .map(|c| c.index)
                .collect();

            if !in_raid_clients.is_empty() {
                return Err(HeadlessError::ClientInRaid {
                    clients: in_raid_clients,
                });
            }
        }

        if target > current {
            for _ in 0..(target - current) {
                headless_config
                    .clients
                    .push(crate::config::HeadlessClientDef::default());
            }
        } else if target < current {
            headless_config.clients.truncate(target as usize);
        }

        let updated_config = headless_config.clone();
        if target < current && b1_enabled {
            return Ok(self.spawn_b1_retirement(
                updated_config,
                (target + 1..=current).collect(),
                (1..=target).collect(),
                force,
            ));
        }
        self.persist_config(|cfg| {
            if let Some(ref mut headless) = cfg.headless {
                let current = headless.client_count();
                if target > current {
                    for _ in 0..(target - current) {
                        headless
                            .clients
                            .push(crate::config::HeadlessClientDef::default());
                    }
                } else if target < current {
                    headless.clients.truncate(target as usize);
                }
            }
        })?;

        Ok(self.spawn_convergence(updated_config))
    }

    pub async fn create(&self) -> Result<crate::headless::OperationId, HeadlessError> {
        let mut headless_config = self
            .config
            .read()
            .headless
            .clone()
            .ok_or(HeadlessError::NotConfigured)?;

        if headless_config.client_count() >= crate::config::MAX_HEADLESS_CLIENTS {
            return Err(HeadlessError::MaxClientsReached);
        }

        headless_config
            .clients
            .push(crate::config::HeadlessClientDef::default());

        let updated_config = headless_config.clone();
        self.persist_config(|cfg| {
            if let Some(ref mut headless) = cfg.headless {
                headless
                    .clients
                    .push(crate::config::HeadlessClientDef::default());
            }
        })?;

        Ok(self.spawn_convergence(updated_config))
    }

    pub async fn delete(
        &self,
        index: u32,
        force: bool,
    ) -> Result<crate::headless::OperationId, HeadlessError> {
        let headless_config = self
            .config
            .read()
            .headless
            .clone()
            .ok_or(HeadlessError::NotConfigured)?;

        if index == 0 || index > headless_config.client_count() {
            return Err(HeadlessError::ClientNotFound(index));
        }
        let b1_enabled = crate::headless::b1::enabled(&self.config.read());
        let has_b1_views = (1..=crate::config::MAX_HEADLESS_CLIENTS)
            .map(|client| crate::headless::b1::read_view(&self.dirs, client))
            .collect::<Result<Vec<_>, _>>()
            .map_err(HeadlessError::Internal)?
            .into_iter()
            .any(|view| view.is_some());
        if has_b1_views && !b1_enabled {
            return Err(HeadlessError::Internal(anyhow::anyhow!(
                "B1 client state exists while immutable generations are disabled; refusing native mutation"
            )));
        }

        if !native_mutation_allowed(b1_enabled, has_b1_views) {
            return Err(HeadlessError::Internal(anyhow::anyhow!(
                "B1 client state exists while immutable generations are disabled; refusing native mutation"
            )));
        }

        if !force {
            let states = self.client_states.read().await;
            if let Some(client) = states.iter().find(|c| c.index == index) {
                if matches!(client.fika_status, Some(EHeadlessStatus::InRaid))
                    && !client.players.is_empty()
                {
                    return Err(HeadlessError::ClientInRaid {
                        clients: vec![index],
                    });
                }
            }
        }

        if b1_enabled {
            let mut updated = headless_config.clone();
            updated.clients.remove((index - 1) as usize);
            return Ok(self.spawn_b1_retirement(
                updated,
                (index..=headless_config.client_count()).collect(),
                (1..=headless_config.client_count())
                    .filter(|&client| client != index)
                    .collect(),
                force,
            ));
        }

        let op_id = self.operations.start();
        let mgr = self.container_mgr.clone();
        let config = self.config.read().clone();
        let config_path = self.config_path.clone();
        let config_lock = Arc::clone(&self.config_lock);
        let config_handle = Arc::clone(&self.config);
        let dirs = Arc::clone(&self.dirs);
        let spt_client = self.spt_client();
        let forge = self.forge.clone();
        let converging = Arc::clone(&self.converging);
        let db = Arc::clone(&self.db);
        let ops = self.operations.clone();
        let client_states = self.client_states.clone();
        let events = self.events.clone();

        let mut updated_config = headless_config;
        updated_config.clients.remove((index - 1) as usize);

        tokio::spawn(async move {
            let transition = match crate::server_transition::acquire(&dirs).await {
                Ok(transition) => transition,
                Err(e) => {
                    ops.fail(&op_id, format!("Server transition is busy or unsafe: {e}"));
                    let _ = events.send(ServerEvent::HeadlessChanged);
                    return;
                }
            };
            let guards = match crate::headless::exclusions::lifecycle::acquire_all(&dirs) {
                Ok(guards) => guards,
                Err(e) => {
                    ops.fail(&op_id, format!("Headless lifecycle is busy or unsafe: {e}"));
                    return;
                }
            };
            if let Err(e) =
                crate::client::converge::remove_all_managed_containers(&mgr, &dirs, &guards).await
            {
                ops.fail(&op_id, format!("Failed to remove containers: {e}"));
                let _ = events.send(ServerEvent::HeadlessChanged);
                return;
            }

            // Keep the configured selection available for retry if teardown fails.
            if let Err(e) = crate::headless::exclusions::destroy_private_overlay(
                &dirs,
                index,
                &guards[(index - 1) as usize],
            ) {
                ops.fail(&op_id, format!("Failed to retire selected overlay: {e}"));
                let _ = events.send(ServerEvent::HeadlessChanged);
                return;
            }

            {
                let _guard = config_lock.lock();
                match Config::load_with_env(&config_path) {
                    Ok(mut fresh_config) => {
                        if let Some(ref mut headless) = fresh_config.headless {
                            if (index as usize) <= headless.clients.len() && index > 0 {
                                headless.clients.remove((index - 1) as usize);
                            }
                        }
                        if let Err(e) = fresh_config.save(&config_path) {
                            ops.fail(&op_id, format!("Failed to save config: {e}"));
                            let _ = events.send(ServerEvent::HeadlessChanged);
                            return;
                        }
                        *config_handle.write() = fresh_config;
                    }
                    Err(e) => {
                        ops.fail(&op_id, format!("Failed to reload config: {e}"));
                        let _ = events.send(ServerEvent::HeadlessChanged);
                        return;
                    }
                }
            }

            drop(guards);

            let ctx = crate::client::converge::ConvergeContext {
                container_mgr: &mgr,
                headless_config: &updated_config,
                config: &config,
                dirs: &dirs,
                spt_client: &spt_client,
                forge: &forge,
                converging: &converging,
                db: &db,
                client_states: Some(client_states),
            };
            match crate::client::converge::converge_locked(&ctx, transition).await {
                Ok(()) => {
                    ops.complete(&op_id);
                    let _ = events.send(ServerEvent::HeadlessChanged);
                }
                Err(e) => {
                    ops.fail(&op_id, e.to_string());
                    let _ = events.send(ServerEvent::HeadlessChanged);
                }
            }
        });

        Ok(op_id)
    }

    pub async fn rebuild(
        &self,
        force: bool,
    ) -> Result<crate::headless::OperationId, HeadlessError> {
        let headless_config = self
            .config
            .read()
            .headless
            .clone()
            .ok_or(HeadlessError::NotConfigured)?;

        if headless_config.client_count() == 0 {
            return Err(HeadlessError::NotConfigured);
        }

        let b1_enabled = crate::headless::b1::enabled(&self.config.read());
        let has_b1_views = (1..=crate::config::MAX_HEADLESS_CLIENTS)
            .map(|index| crate::headless::b1::read_view(&self.dirs, index))
            .collect::<Result<Vec<_>, _>>()
            .map_err(HeadlessError::Internal)?
            .into_iter()
            .any(|view| view.is_some());
        if has_b1_views && !b1_enabled {
            return Err(HeadlessError::Internal(anyhow::anyhow!(
                "B1 client state exists while immutable generations are disabled; refusing native mutation"
            )));
        }

        if !native_mutation_allowed(b1_enabled, has_b1_views) {
            return Err(HeadlessError::Internal(anyhow::anyhow!(
                "B1 client state exists while immutable generations are disabled; refusing native mutation"
            )));
        }

        if !force {
            let in_raid_clients: Vec<u32> = self
                .client_states
                .read()
                .await
                .iter()
                .filter(|c| matches!(c.fika_status, Some(EHeadlessStatus::InRaid)))
                .map(|c| c.index)
                .collect();

            if !in_raid_clients.is_empty() {
                return Err(HeadlessError::ClientInRaid {
                    clients: in_raid_clients,
                });
            }
        }

        if b1_enabled {
            return Ok(self.spawn_b1_retirement(
                headless_config.clone(),
                (1..=headless_config.client_count()).collect(),
                (1..=headless_config.client_count()).collect(),
                force,
            ));
        }

        let op_id = self.operations.start();
        let mgr = self.container_mgr.clone();
        let config = self.config.read().clone();
        let dirs = Arc::clone(&self.dirs);
        let spt_client = self.spt_client();
        let forge = self.forge.clone();
        let converging = Arc::clone(&self.converging);
        let db = Arc::clone(&self.db);
        let ops = self.operations.clone();
        let client_states = self.client_states.clone();
        let events = self.events.clone();

        tokio::spawn(async move {
            if converging
                .compare_exchange(
                    false,
                    true,
                    std::sync::atomic::Ordering::Acquire,
                    std::sync::atomic::Ordering::Relaxed,
                )
                .is_err()
            {
                ops.fail(&op_id, "Convergence already in progress".into());
                let _ = events.send(ServerEvent::HeadlessChanged);
                return;
            }
            // Hold the converging flag for the whole operation: a supervisor
            // convergence racing a per-client teardown would resurrect exactly
            // the stale state this rebuild is trying to replace.
            let _converging = ConvergingServiceGuard(converging.clone());

            let transition = match crate::server_transition::acquire(&dirs).await {
                Ok(transition) => transition,
                Err(e) => {
                    ops.fail(&op_id, format!("Server transition is busy or unsafe: {e}"));
                    let _ = events.send(ServerEvent::HeadlessChanged);
                    return;
                }
            };

            let ctx = crate::client::converge::ConvergeContext {
                container_mgr: &mgr,
                headless_config: &headless_config,
                config: &config,
                dirs: &dirs,
                spt_client: &spt_client,
                forge: &forge,
                converging: &converging,
                db: &db,
                client_states: Some(client_states),
            };

            // Rebuild one client at a time: tear the client down, reconverge so
            // its replacement is created, bootstrapped and validated, and only
            // then touch the next client. A failed replacement stops the loop,
            // leaving the remaining clients running and untouched instead of
            // destroying every client before proving any replacement can exist.
            let mut rebuilt: Vec<u32> = Vec::new();
            let mut failure: Option<String> = None;
            for index in 1..=headless_config.client_count() {
                let guards = match crate::headless::exclusions::lifecycle::acquire_all(&dirs) {
                    Ok(guards) => guards,
                    Err(e) => {
                        failure = Some(format!("Headless lifecycle is busy or unsafe: {e}"));
                        break;
                    }
                };
                let teardown = async {
                    crate::client::converge::remove_managed_client_container(
                        &mgr,
                        &dirs,
                        &guards[(index - 1) as usize],
                        index,
                    )
                    .await
                    .map_err(|e| format!("Failed to remove client {index}: {e}"))?;
                    crate::headless::exclusions::destroy_private_overlay(
                        &dirs,
                        index,
                        &guards[(index - 1) as usize],
                    )
                    .map_err(|e| {
                        format!("Failed to retire rebuilt overlay for client {index}: {e}")
                    })
                }
                .await;
                drop(guards);
                if let Err(message) = teardown {
                    failure = Some(message);
                    break;
                }
                if let Err(e) =
                    crate::client::converge::converge_with_converging_held(&ctx, transition.clone())
                        .await
                {
                    failure = Some(format!("Client {index} rebuild failed: {e}"));
                    break;
                }
                let name = crate::client::converge::client_container_name(index);
                if !mgr.is_running(&name).await.unwrap_or(false) {
                    failure = Some(format!("Client {index} was recreated but is not running"));
                    break;
                }
                rebuilt.push(index);
            }
            match failure {
                None => ops.complete(&op_id),
                Some(message) => {
                    let state = if rebuilt.is_empty() {
                        "no client was rebuilt; remaining clients were left untouched".to_string()
                    } else {
                        format!(
                            "clients {rebuilt:?} were rebuilt; remaining clients were left untouched"
                        )
                    };
                    ops.fail(&op_id, format!("{message} ({state})"));
                }
            }
            let _ = events.send(ServerEvent::HeadlessChanged);
        });

        Ok(op_id)
    }

    pub async fn converge(&self) -> Result<crate::headless::OperationId, HeadlessError> {
        if let Some(plan) = read_b1_retirement(&self.dirs).map_err(HeadlessError::Internal)? {
            return Ok(self.spawn_b1_retirement(plan.updated, plan.indices, plan.survivors, false));
        }
        let headless_config = self
            .config
            .read()
            .headless
            .clone()
            .ok_or(HeadlessError::NotConfigured)?;

        Ok(self.spawn_convergence(headless_config))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod lifecycle_tests {
    use super::*;

    fn retirement_config_fixture() -> (
        tempfile::TempDir,
        PathBuf,
        Config,
        crate::config::HeadlessConfig,
        crate::config::HeadlessConfig,
    ) {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("config/quartermaster.toml");
        let original = crate::config::HeadlessConfig {
            immutable_generations: true,
            clients: vec![
                crate::config::HeadlessClientDef {
                    profile_id: Some("profile-3".into()),
                    image: Some("local:client-1".into()),
                    ..Default::default()
                },
                crate::config::HeadlessClientDef {
                    profile_id: Some("profile-2".into()),
                    image: Some("local:client-2".into()),
                    ..Default::default()
                },
                crate::config::HeadlessClientDef {
                    profile_id: Some("profile-1".into()),
                    image: Some("local:client-3".into()),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let mut replacement = original.clone();
        replacement.clients.remove(1);
        let config = Config {
            headless: Some(original.clone()),
            web_bind: "127.0.0.1".into(),
            web_port: 9190,
            session_secret: "disposable retirement config fixture".into(),
            ..Default::default()
        };
        config.save(&path).unwrap();
        (root, path, config, original, replacement)
    }

    #[test]
    fn b1_review_retirement_config_replacement_keeps_original_descriptor_bytes() {
        use std::io::Read;
        use std::os::unix::fs::MetadataExt;
        let (_root, path, config, original, replacement) = retirement_config_fixture();
        let mut held = std::fs::File::open(&path).unwrap();
        let before = std::fs::read(&path).unwrap();
        let identity = held.metadata().unwrap();
        let handle = parking_lot::RwLock::new(config);
        save_b1_config(&path, &Mutex::new(()), &handle, &original, &replacement).unwrap();
        let mut descriptor_bytes = Vec::new();
        held.read_to_end(&mut descriptor_bytes).unwrap();
        assert_eq!(
            descriptor_bytes, before,
            "retirement truncated the sole config inode instead of atomically replacing it"
        );
        let published = std::fs::metadata(&path).unwrap();
        assert_ne!(
            (published.dev(), published.ino()),
            (identity.dev(), identity.ino()),
            "the new configuration still occupies the original inode"
        );
        let disk = Config::load(&path).unwrap();
        assert_eq!(disk.headless, Some(replacement));
        assert_eq!(*handle.read(), disk);
    }

    #[test]
    fn b1_review_retirement_config_replacement_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let (_root, path, config, original, replacement) = retirement_config_fixture();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let handle = parking_lot::RwLock::new(config);
        save_b1_config(&path, &Mutex::new(()), &handle, &original, &replacement).unwrap();
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let disk = Config::load(&path).unwrap();
        assert_eq!(disk.headless, Some(replacement));
        assert_eq!(disk.session_secret, "disposable retirement config fixture");
        assert_eq!(
            std::fs::read_dir(path.parent().unwrap()).unwrap().count(),
            1,
            "configuration replacement left unpublished temporary files"
        );
    }

    #[test]
    fn b1_review_retirement_config_replacement_preserves_fresh_unrelated_fields() {
        let (_root, path, config, original, replacement) = retirement_config_fixture();
        let handle = parking_lot::RwLock::new(config.clone());
        // An unrelated writer committed after the service cached its config.
        let mut fresh = config;
        fresh.web_port = 19234;
        fresh.web_bind = "127.0.0.9".into();
        fresh.auto_start_server = false;
        fresh.session_secret = "new disposable fixture value".into();
        fresh.save(&path).unwrap();
        save_b1_config(&path, &Mutex::new(()), &handle, &original, &replacement).unwrap();
        fresh.headless = Some(replacement);
        assert_eq!(
            Config::load(&path).unwrap(),
            fresh,
            "retirement overwrote unrelated on-disk settings"
        );
        assert_eq!(
            *handle.read(),
            fresh,
            "in-memory config did not adopt the complete committed file"
        );
    }

    #[test]
    fn b1_review_retirement_config_failure_before_rename_preserves_file_and_handle() {
        use std::io::Read;
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let (_root, path, config, original, replacement) = retirement_config_fixture();
        let mut held = std::fs::File::open(&path).unwrap();
        let before = std::fs::read(&path).unwrap();
        let identity = held.metadata().unwrap();
        let handle = parking_lot::RwLock::new(config.clone());
        let parent = path.parent().unwrap();
        let permissions = std::fs::metadata(parent).unwrap().permissions();
        // The old file stays writable, but staging/renaming in its parent is
        // denied. In-place truncation incorrectly succeeds at this boundary.
        std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o500)).unwrap();
        let result = save_b1_config(&path, &Mutex::new(()), &handle, &original, &replacement);
        std::fs::set_permissions(parent, permissions).unwrap();
        assert!(
            result.is_err(),
            "retirement bypassed a failed pre-rename publication by writing the old inode"
        );
        assert_eq!(
            std::fs::read(&path).unwrap(),
            before,
            "failed replacement damaged the sole config file"
        );
        let mut descriptor_bytes = Vec::new();
        held.read_to_end(&mut descriptor_bytes).unwrap();
        assert_eq!(descriptor_bytes, before);
        let after = std::fs::metadata(&path).unwrap();
        assert_eq!((after.dev(), after.ino()), (identity.dev(), identity.ino()));
        assert_eq!(after.permissions().mode() & 0o777, 0o600);
        assert_eq!(
            *handle.read(),
            config,
            "failed publication changed the service config handle"
        );
        assert_eq!(
            std::fs::read_dir(parent).unwrap().count(),
            1,
            "failed staging leaked a temporary file"
        );
    }

    #[test]
    fn known_b1_views_never_fall_through_to_native_mutation() {
        assert!(native_mutation_allowed(false, false));
        assert!(native_mutation_allowed(true, true));
        assert!(!native_mutation_allowed(false, true));
    }

    #[test]
    fn destructive_service_paths_retire_only_destroyed_generations_before_reuse() {
        for case in ["generation-delete", "generation-rebuild"] {
            crate::headless::exclusions::test_support::run(
                "headless::service::lifecycle_tests::destructive_service_paths_retire_only_destroyed_generations_before_reuse",
                case,
                |f| async move {
                    use std::os::unix::fs::MetadataExt;
                    crate::headless::exclusions::test_support::seed_generation(&f, &[1, 2]);
                    let peer_journal = f.dirs.root.join("headless-policy/client-2/journal.json");
                    let peer_before = std::fs::read(&peer_journal).unwrap();
                    let lock = f.dirs.root.join("headless-policy/client-1.lock");
                    let lock_inode = std::fs::metadata(&lock).unwrap().ino();
                    let peer_lock = f.dirs.root.join("headless-policy/client-2.lock");
                    let peer_inode = std::fs::metadata(&peer_lock).unwrap().ino();
                    let hc = crate::config::HeadlessConfig {
                        clients: vec![Default::default(), Default::default()],
                        ..Default::default()
                    };
                    let config = Config { headless: Some(hc), ..Default::default() };
                    config.save(&f.dirs.config_path()).unwrap();
                    let (events, _) = broadcast::channel(8);
                    let svc = HeadlessService::new(
                        f.manager.clone(), Arc::new(parking_lot::RwLock::new(config)),
                        f.dirs.config_path(), Arc::new(Mutex::new(())), Arc::new(f.dirs.clone()),
                        f.db.clone(), Default::default(), Default::default(), None,
                        Arc::new(Mutex::new(())), ForgeClient::new().unwrap(), events,
                    );
                    let operation = if std::env::var("QUMA_TASK2_CASE").unwrap() == "generation-delete" {
                        svc.delete(1, false).await.unwrap()
                    } else {
                        svc.rebuild(false).await.unwrap()
                    };
                    tokio::time::timeout(std::time::Duration::from_secs(10), async {
                        loop {
                            match svc.operations.poll(operation.0) {
                                Some(crate::headless::operations::OperationStatus::Failed { error }) => {
                                    assert!(error.contains("Podman 3.0"), "unexpected teardown failure: {error}");
                                    break;
                                }
                                Some(crate::headless::operations::OperationStatus::Completed) => panic!("fixture must bound external convergence"),
                                _ => tokio::task::yield_now().await,
                            }
                        }
                    }).await.unwrap();
                    assert!(!f.dirs.headless_overlay(1).exists());
                    if std::env::var("QUMA_TASK2_CASE").unwrap() == "generation-delete" {
                        assert!(f.dirs.headless_upper(2).exists());
                        assert_eq!(std::fs::read(peer_journal).unwrap(), peer_before);
                    } else {
                        // Sequential rebuild stops at the first client whose
                        // replacement failed, so a later client's private
                        // runtime data must survive a failed rebuild intact.
                        assert!(
                            f.dirs.headless_overlay(2).exists(),
                            "a failed rebuild destroyed an untouched client's overlay"
                        );
                        assert_eq!(std::fs::read(peer_journal).unwrap(), peer_before);
                    }
                    assert_eq!(std::fs::metadata(peer_lock).unwrap().ino(), peer_inode);
                    assert_eq!(std::fs::metadata(lock).unwrap().ino(), lock_inode);
                    for client in [1, 2] {
                        let quarantine = f.dirs.root.join(format!("headless-policy/client-{client}/quarantine/BepInEx/plugins/Excluded.dll"));
                        let backup = std::fs::read_dir(quarantine).unwrap().next().unwrap().unwrap().path();
                        assert_eq!(std::fs::read(backup).unwrap(), b"published");
                    }
                    std::fs::create_dir_all(f.dirs.headless_upper(1)).unwrap();
                    std::fs::create_dir_all(f.dirs.headless_work(1)).unwrap();
                    let guard = crate::headless::exclusions::test_support::preparation_guard(&f.dirs, 1).unwrap();
                    crate::headless::exclusions::lifecycle::start_locked(&f.manager, &f.dirs, &svc.spt_client(), &f.db, 1, guard).await.unwrap();
                },
            );
        }
    }

    #[test]
    fn graceful_restart_prepares_and_preserves_raid_and_manual_stop_checks() {
        for case in [
            "graceful-valid",
            "graceful-invalid",
            "graceful-raid",
            "graceful-manual",
        ] {
            crate::headless::exclusions::test_support::run("headless::service::lifecycle_tests::graceful_restart_prepares_and_preserves_raid_and_manual_stop_checks",case,|f| async move {
                let case=std::env::var("QUMA_TASK2_CASE").unwrap();
                let server=wiremock::MockServer::start().await;
                wiremock::Mock::given(wiremock::matchers::method("POST")).and(wiremock::matchers::path("/fika/api/restartheadless")).respond_with(wiremock::ResponseTemplate::new(200)).expect(if case=="graceful-raid" {0}else{1}).mount(&server).await;
                if case=="graceful-invalid" {f.db.lock().conn().execute("DROP TABLE mod_groups",[]).unwrap();}
                let cfg=Config{headless:Some(crate::config::HeadlessConfig::default()),..Default::default()};
                let states=Arc::new(RwLock::new(vec![crate::client::ClientState{index:1,container_name:"fika-headless-1".into(),container_status:crate::client::ContainerStatus::Running,fika_status:Some(if case=="graceful-raid"{EHeadlessStatus::InRaid}else{EHeadlessStatus::Ready}),players:vec![],cpu_percent:None,memory_mb:None,restart_count:0,last_restart:None,health:ClientHealth::Healthy,restarting:false,consecutive_failures:0,first_seen:chrono::Utc::now(),manually_stopped:case=="graceful-manual",profile_id:Some("profile".into()),prev_fika_status:None}]));
                let (events,_)=broadcast::channel(8);
                let fika=Arc::new(FikaClient::new(&server.uri(),"fixture".into()).unwrap());
                let svc=HeadlessService::new(f.manager,Arc::new(parking_lot::RwLock::new(cfg)),f.dirs.config_path(),Arc::new(Mutex::new(())),Arc::new(f.dirs),f.db,Default::default(),states.clone(),Some(fika),Arc::new(Mutex::new(())),ForgeClient::new().unwrap(),events);
                let result=svc.graceful_restart(1).await;
                if case=="graceful-raid" {assert!(matches!(result,Err(HeadlessError::ClientInRaid{..})));}
                else if case=="graceful-invalid" {assert!(result.is_err());}
                else {assert!(matches!(result,Ok(GracefulResult::Exited)));}
                if case=="graceful-manual" {assert!(states.read().await[0].manually_stopped);}
            });
        }
    }

    #[test]
    fn busy_preparation_blocks_scale_delete_rebuild_and_preserves_stop_intent() {
        for case in ["busy-scale", "busy-delete", "busy-rebuild", "busy-stop"] {
            crate::headless::exclusions::test_support::run("headless::service::lifecycle_tests::busy_preparation_blocks_scale_delete_rebuild_and_preserves_stop_intent",case,|f| async move {
                let case=std::env::var("QUMA_TASK2_CASE").unwrap();
                let hc=crate::config::HeadlessConfig{clients:vec![Default::default()],..Default::default()};
                let cfg=Config{headless:Some(hc),..Default::default()};cfg.save(&f.dirs.config_path()).unwrap();
                let sentinel=f.dirs.headless_upper(1).join("preserve");std::fs::write(&sentinel,b"unchanged").unwrap();
                let states=Arc::new(RwLock::new(vec![crate::client::ClientState{index:1,container_name:"fika-headless-1".into(),container_status:crate::client::ContainerStatus::Stopped,fika_status:None,players:vec![],cpu_percent:None,memory_mb:None,restart_count:0,last_restart:None,health:ClientHealth::Down,restarting:false,consecutive_failures:0,first_seen:chrono::Utc::now(),manually_stopped:true,profile_id:Some("profile".into()),prev_fika_status:None}]));
                let (events,_)=broadcast::channel(8);
                let svc=HeadlessService::new(f.manager,Arc::new(parking_lot::RwLock::new(cfg)),f.dirs.config_path(),Arc::new(Mutex::new(())),Arc::new(f.dirs.clone()),f.db,Default::default(),states.clone(),None,Arc::new(Mutex::new(())),ForgeClient::new().unwrap(),events);
                // Multi-client acquisition must roll back client 1 when client 2
                // is busy, before any destructive API or upper-directory change.
                let index=if case=="busy-stop" {1}else{2};
                let held=crate::headless::exclusions::PolicyOperationGuard::acquire(&f.dirs,index).unwrap();
                if case=="busy-stop" {
                    assert!(svc.client_lifecycle(1,LifecycleAction::Stop).await.is_err());
                    assert!(states.read().await[0].manually_stopped);
                }else{
                    let op=match case.as_str(){"busy-scale"=>svc.scale(0,false).await.unwrap(),"busy-delete"=>svc.delete(1,false).await.unwrap(),_=>svc.rebuild(false).await.unwrap()};
                    tokio::time::timeout(std::time::Duration::from_secs(5),async {loop {match svc.operations.poll(op.0){Some(crate::headless::operations::OperationStatus::Failed{error})=>{assert!(error.contains("busy"));break},Some(crate::headless::operations::OperationStatus::Completed)=>panic!("destructive operation bypassed busy guard"),_=>tokio::task::yield_now().await}}}).await.unwrap();
                    let first=crate::headless::exclusions::PolicyOperationGuard::acquire(&f.dirs,1).unwrap();drop(first);
                }
                assert_eq!(std::fs::read(sentinel).unwrap(),b"unchanged");drop(held);
            });
        }
    }
}
