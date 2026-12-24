use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use futures_util::StreamExt;
use tokio::sync::RwLock;
use tokio::task::JoinHandle;
use tokio::time::interval;
use tokio_util::sync::CancellationToken;

use crate::client::{ClientHealth, ClientState, ContainerStatus};
use crate::config::{Config, HeadlessConfig, RestartPolicy};
use crate::container::ContainerManager;
use crate::spt::headless::{EHeadlessStatus, GetHeadlessesResponse};
use crate::spt::server::SptClient;

/// Shared context for exit watchers, avoiding long argument lists.
/// Config is read dynamically on each loop iteration so restart policy
/// changes take effect without restarting the supervisor.
struct ExitWatcherCtx {
    container_mgr: ContainerManager,
    dirs: Arc<crate::dirs::QumaDirs>,
    db: Arc<parking_lot::Mutex<crate::db::Database>>,
    state: Arc<RwLock<Vec<ClientState>>>,
    watcher_handles: Arc<RwLock<HashMap<u32, CancellationToken>>>,
    converging: Arc<AtomicBool>,
    cancel_token: CancellationToken,
    config: Arc<parking_lot::RwLock<Config>>,
}

pub struct ClientSupervisor {
    container_mgr: ContainerManager,
    dirs: Arc<crate::dirs::QumaDirs>,
    spt_client: SptClient,
    config: Arc<parking_lot::RwLock<Config>>,
    config_path: PathBuf,
    db: Arc<parking_lot::Mutex<crate::db::Database>>,
    converging: Arc<AtomicBool>,
    cancel_token: CancellationToken,
    state: Arc<RwLock<Vec<ClientState>>>,
    tick_interval: Duration,
    startup_pending: RwLock<HashSet<u32>>,
    watcher_handles: Arc<RwLock<HashMap<u32, CancellationToken>>>,
}

impl ClientSupervisor {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        container_mgr: ContainerManager,
        dirs: Arc<crate::dirs::QumaDirs>,
        spt_client: SptClient,
        config: Arc<parking_lot::RwLock<Config>>,
        config_path: PathBuf,
        db: Arc<parking_lot::Mutex<crate::db::Database>>,
        converging: Arc<AtomicBool>,
        cancel_token: CancellationToken,
    ) -> Self {
        let state = Arc::new(RwLock::new(Vec::new()));
        let startup_count = config
            .read()
            .headless
            .as_ref()
            .filter(|h| h.restart_policy == RestartPolicy::Auto)
            .map_or(0, HeadlessConfig::client_count);
        Self {
            container_mgr,
            dirs,
            spt_client,
            config,
            config_path,
            db,
            converging,
            cancel_token,
            state,
            tick_interval: Duration::from_secs(15),
            startup_pending: RwLock::new((1..=startup_count).collect()),
            watcher_handles: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    pub fn state(&self) -> Arc<RwLock<Vec<ClientState>>> {
        Arc::clone(&self.state)
    }

    pub fn run(self) -> JoinHandle<()> {
        let worker = crate::headless::b1::worker::Worker::default();
        let worker_task = tokio::spawn(worker.run(
            self.cancel_token.clone(),
            Arc::clone(&self.dirs),
            self.container_mgr.clone(),
            Arc::clone(&self.db),
            Arc::clone(&self.config),
            Arc::clone(&self.state),
        ));
        tokio::spawn(async move {
            self.monitor_loop().await;
            let _ = worker_task.await;
        })
    }

    async fn monitor_loop(self) {
        let mut ticker = interval(self.tick_interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        loop {
            tokio::select! {
                _ = self.cancel_token.cancelled() => {
                    tracing::info!("ClientSupervisor shutting down");
                    // Cancel all exit watchers
                    let handles = self.watcher_handles.read().await;
                    for token in handles.values() {
                        token.cancel();
                    }
                    break;
                }
                _ = ticker.tick() => {
                    if self.converging.load(Ordering::Relaxed) {
                        tracing::trace!("Skipping client monitor tick (convergence in progress)");
                        continue;
                    }
                    if let Err(e) = self.tick().await {
                        tracing::error!("Client monitor tick failed: {}", e);
                    }
                }
            }
        }
    }

    fn headless_config(&self) -> Option<HeadlessConfig> {
        self.config.read().headless.clone()
    }

    pub(crate) async fn tick(&self) -> anyhow::Result<()> {
        // Reload config from disk so out-of-band changes (e.g. CLI scale) are picked up.
        // This is the same Arc the web UI reads, so both stay in sync.
        match Config::load_with_env(&self.config_path) {
            Ok(fresh) => *self.config.write() = fresh,
            Err(e) => tracing::warn!(error = %e, "Failed to reload config on tick, using cached"),
        }

        let headless_config = match self.headless_config() {
            Some(hc) if hc.client_count() > 0 => hc,
            _ => {
                self.startup_pending.write().await.clear();
                for token in self.watcher_handles.read().await.values() {
                    token.cancel();
                }
                let mut state_lock = self.state.write().await;
                state_lock.clear();
                return Ok(());
            }
        };

        // Check server liveness first
        let server_up = match self.spt_client.ping().await {
            Ok(ping) => ping.ok,
            Err(e) => {
                tracing::warn!("Server ping failed: {}", e);
                false
            }
        };

        // Get Fika headless status if server is up
        let headlesses = if server_up {
            match self.spt_client.headless_clients().await {
                Ok(response) => Some(response),
                Err(e) => {
                    tracing::warn!("Failed to fetch headless clients: {}", e);
                    None
                }
            }
        } else {
            None
        };

        // Update each client's state
        let mut states = Vec::new();
        for i in 1..=headless_config.client_count() {
            let state = self
                .check_client(i, server_up, headlesses.as_ref(), &headless_config)
                .await?;
            states.push(state);
        }

        // Resource probes may finish after an exit watcher has already recovered or given up.
        let mut accepted = Vec::with_capacity(states.len());
        {
            let mut state_lock = self.state.write().await;
            let cfg = self.config.read();
            let desired = cfg
                .headless
                .as_ref()
                .map_or(0, HeadlessConfig::client_count);
            for new_state in states.iter().filter(|s| s.index <= desired) {
                if let Some(existing) = state_lock.iter_mut().find(|s| s.index == new_state.index) {
                    if !same_recovery_observation(new_state, existing) {
                        continue;
                    }
                    // Update fields owned by check_client
                    existing.container_status = new_state.container_status.clone();
                    existing.fika_status = new_state.fika_status.clone();
                    existing.players = new_state.players.clone();
                    existing.cpu_percent = new_state.cpu_percent;
                    existing.memory_mb = new_state.memory_mb;
                    existing.health = new_state.health.clone();
                    // Reset failure counter when container is running and healthy
                    // (handles recovery after manual restart outside of quartermaster)
                    if matches!(
                        new_state.health,
                        ClientHealth::Healthy | ClientHealth::Degraded
                    ) {
                        existing.consecutive_failures = 0;
                    }
                    accepted.push(existing.clone());
                } else {
                    // New client, add it
                    state_lock.push(new_state.clone());
                    accepted.push(new_state.clone());
                }
            }
            // Remove clients that no longer exist
            state_lock.retain(|s| s.index <= desired);
        }

        // Cancel watchers for removed clients
        {
            let handles = self.watcher_handles.read().await;
            let desired = self
                .config
                .read()
                .headless
                .as_ref()
                .map_or(0, HeadlessConfig::client_count);
            for (idx, token) in handles.iter() {
                if *idx > desired {
                    token.cancel();
                }
            }
        }

        // Spawn exit watchers for running containers that don't have one yet
        for state in &accepted {
            if state.container_status == ContainerStatus::Running {
                self.spawn_exit_watcher(state).await;
            }
        }

        self.admit_startup_clients(&accepted, server_up).await;

        // Proactive memory restart: restart idle clients whose memory exceeds the threshold.
        // Only restarts clients that are Ready (not in a raid) to avoid disrupting players.
        let threshold = headless_config.memory_restart_threshold;
        if threshold > 0 {
            let state_lock = self.state.read().await;
            for s in state_lock.iter() {
                if !accepted
                    .iter()
                    .any(|a| a.index == s.index && same_recovery_observation(a, s))
                    || s.container_status != ContainerStatus::Running
                    || s.restarting
                {
                    continue;
                }
                if s.fika_status != Some(crate::spt::headless::EHeadlessStatus::Ready) {
                    continue;
                }
                let Some(mem_mb) = s.memory_mb else {
                    continue;
                };
                if mem_mb < threshold as f64 {
                    continue;
                }
                let container_name = s.container_name.clone();
                let index = s.index;
                tracing::warn!(
                    container = %container_name,
                    memory_mb = mem_mb as u64,
                    threshold_mb = threshold,
                    "Idle client exceeds memory threshold, restarting"
                );
                drop(state_lock);
                if let Err(e) = self.restart_ready_client(index).await {
                    tracing::error!(container = %container_name, err = %e, "Failed to restart for memory threshold");
                }
                // Only restart one per tick to avoid thundering herd
                break;
            }
        }

        Ok(())
    }

    async fn restart_ready_client(&self, index: u32) -> anyhow::Result<()> {
        let config = self.config.read().clone();
        if crate::headless::b1::enabled(&config) {
            let states = self.state.read().await;
            let eligible = states.iter().any(|s| {
                s.index == index
                    && s.container_status == ContainerStatus::Running
                    && s.fika_status == Some(EHeadlessStatus::Ready)
                    && !s.restarting
                    && !s.manually_stopped
            });
            if !eligible
                || self.cancel_token.is_cancelled()
                || self.converging.load(Ordering::Acquire)
            {
                return Ok(());
            }
            let Some(expected_id) = crate::headless::b1::read_view(&self.dirs, index)?
                .and_then(|view| view.binding.map(|binding| binding.id))
            else {
                return Ok(());
            };
            drop(states);
            let ctx = crate::headless::b1::Context {
                dirs: &self.dirs,
                manager: &self.container_mgr,
                db: &self.db,
                spt: &self.spt_client,
                config: &config,
            };
            let mut first_check = true;
            return crate::headless::b1::switch::restart_if(ctx, index, expected_id, || {
                let require_running = std::mem::replace(&mut first_check, false);
                async move {
                    if self.cancel_token.is_cancelled() || self.converging.load(Ordering::Acquire) {
                        return false;
                    }
                    self.state.read().await.iter().any(|s| {
                        s.index == index
                            && (!require_running || s.container_status == ContainerStatus::Running)
                            && (!require_running || s.fika_status == Some(EHeadlessStatus::Ready))
                            && !s.restarting
                            && !s.manually_stopped
                    })
                }
            })
            .await;
        }

        anyhow::ensure!(
            crate::headless::b1::read_view(&self.dirs, index)?.is_none(),
            "native restart cannot start a generation-backed client"
        );
        let transition = crate::server_transition::acquire(&self.dirs).await?;
        let policy = crate::headless::exclusions::lifecycle::acquire(&self.dirs, index)?;
        let guard = crate::headless::exclusions::PreparationGuard::from_held(
            &self.dirs, index, transition, policy,
        )?;
        // Recheck after lock acquisition, before stopping. Do not hold a stale
        // tick snapshot across another lifecycle operation.
        let states = self.state.read().await;
        let eligible = states.iter().any(|s| {
            s.index == index
                && s.container_status == ContainerStatus::Running
                && s.fika_status == Some(EHeadlessStatus::Ready)
                && !s.restarting
                && !s.manually_stopped
        });
        if !eligible || self.cancel_token.is_cancelled() || self.converging.load(Ordering::Acquire)
        {
            return Ok(());
        }
        drop(states);
        let restart = async {
            let name = crate::client::converge::client_container_name(index);
            if self.container_mgr.is_running(&name).await? {
                self.container_mgr.stop(&name).await?;
            }
            let policy = crate::headless::exclusions::lifecycle::current_policy(&self.db)?;
            crate::headless::exclusions::runtime::prepare_stopped_client(
                &self.container_mgr,
                &self.dirs,
                &self.spt_client,
                policy,
                index,
                guard.clone(),
            )
            .await?;
            guard.validate(&self.dirs, index)?;
            let states = self.state.read().await;
            if self.cancel_token.is_cancelled()
                || !states.iter().any(|s| {
                    s.index == index
                        && !s.manually_stopped
                        && s.fika_status == Some(EHeadlessStatus::Ready)
                })
            {
                anyhow::bail!("headless memory restart no longer permitted");
            }
            drop(states);
            self.container_mgr.start(&name).await
        };
        tokio::select! {
            biased;
            _ = self.cancel_token.cancelled() => Ok(()),
            result = restart => result,
        }
    }

    async fn admit_startup_clients(&self, accepted: &[ClientState], server_up: bool) {
        let mut pending = self.startup_pending.write().await;
        {
            let cfg = self.config.read();
            pending.retain(|i| {
                cfg.headless.as_ref().is_some_and(|h| {
                    h.restart_policy == RestartPolicy::Auto && *i <= h.client_count()
                })
            });
        }
        if pending.is_empty() {
            return;
        }
        let ready = server_up && self.spt_client.loaded_server_mods().await.is_ok();
        for client in accepted {
            if !pending.contains(&client.index) {
                continue;
            }
            let no_start_needed = client.container_status == ContainerStatus::Running
                || client.manually_stopped
                || client.health == ClientHealth::GivenUp;
            if no_start_needed
                || (ready
                    && client.container_status == ContainerStatus::Stopped
                    && self.spawn_exit_watcher(client).await)
            {
                pending.remove(&client.index);
            }
        }
    }

    async fn check_client(
        &self,
        index: u32,
        server_up: bool,
        headlesses: Option<&GetHeadlessesResponse>,
        headless_config: &HeadlessConfig,
    ) -> anyhow::Result<ClientState> {
        let container_name = crate::client::converge::client_container_name(index);

        // Get current state or create new one
        let existing = {
            let state_lock = self.state.read().await;
            state_lock.iter().find(|s| s.index == index).cloned()
        };

        let mut state = existing.unwrap_or_else(|| ClientState {
            index,
            container_name: container_name.clone(),
            container_status: ContainerStatus::Unknown,
            fika_status: None,
            players: Vec::new(),
            cpu_percent: None,
            memory_mb: None,
            restart_count: 0,
            last_restart: None,
            health: ClientHealth::Down,
            restarting: false,
            consecutive_failures: 0,
            first_seen: Utc::now(),
            manually_stopped: false,
            profile_id: None,
            prev_fika_status: None,
        });

        // Check container status
        let inspection = self.container_mgr.inspect(&container_name).await.ok();
        state.container_status =
            classify_container_state(inspection.as_ref().and_then(|i| i.state.as_ref()));
        let container_running = state.container_status == ContainerStatus::Running;

        // Get PROFILE_ID from container inspect if running
        let profile_id = if container_running {
            match inspection {
                Some(inspect) => inspect.config.and_then(|c| c.env).and_then(|env| {
                    env.iter()
                        .find(|e| e.starts_with("PROFILE_ID="))
                        .and_then(|e| e.strip_prefix("PROFILE_ID="))
                        .map(String::from)
                }),
                None => None,
            }
        } else {
            None
        };

        // Store profile_id on state
        state.profile_id = profile_id.clone();

        // Save previous fika_status before updating
        state.prev_fika_status = state.fika_status.clone();

        // Match against Fika API
        if let (Some(pid), Some(headless_data)) = (profile_id.as_ref(), headlesses) {
            if let Some(client_info) = headless_data.headlesses.get(pid) {
                state.fika_status = Some(client_info.state.clone());
                state.players = client_info.players.clone();
            } else {
                state.fika_status = None;
                state.players.clear();
            }
        } else {
            state.fika_status = None;
            state.players.clear();
        }

        // Detect IN_RAID → READY transition and capture session stats
        if state.prev_fika_status == Some(EHeadlessStatus::InRaid)
            && state.fika_status == Some(EHeadlessStatus::Ready)
        {
            let container_name = state.container_name.clone();
            let db = self.db.clone();
            let index = state.index;
            let pid = state.profile_id.clone().unwrap_or_default();
            let mgr = self.container_mgr.clone();
            tokio::spawn(async move {
                if let Ok(log_text) = tail_container_logs(&mgr, &container_name, 100).await {
                    if let Some(stats) = crate::fika::stats::parse_session_stats(&log_text) {
                        let db = db.lock();
                        if let Err(e) = db.insert_session_stats(&stats, index, &pid) {
                            tracing::warn!(err = %e, client_index = index, "failed to store session stats");
                        } else {
                            tracing::info!(
                                client_index = index,
                                raid_time_seconds = stats.time_in_raid_seconds,
                                "captured session stats"
                            );
                        }
                    }
                }
            });
        }

        // Query resource usage for running containers
        if container_running {
            if let Some(bytes) = self
                .container_mgr
                .container_memory_bytes(&container_name)
                .await
            {
                state.memory_mb = Some(bytes as f64 / (1024.0 * 1024.0));
            }
            state.cpu_percent = self
                .container_mgr
                .container_cpu_percent(&container_name)
                .await;
        } else {
            state.memory_mb = None;
            state.cpu_percent = None;
        }

        // Compute health
        state.health = compute_health(container_running, state.fika_status.clone(), server_up);

        // consecutive_failures is managed exclusively by exit watchers —
        // check_client only reads the value to detect GivenUp state.

        // Check if given up
        if state.consecutive_failures >= headless_config.max_restart_attempts {
            state.health = ClientHealth::GivenUp;
        }

        Ok(state)
    }

    async fn spawn_exit_watcher(&self, accepted: &ClientState) -> bool {
        let index = accepted.index;
        let container_name = accepted.container_name.clone();
        let ctx = ExitWatcherCtx {
            container_mgr: self.container_mgr.clone(),
            dirs: self.dirs.clone(),
            db: self.db.clone(),
            state: Arc::clone(&self.state),
            watcher_handles: Arc::clone(&self.watcher_handles),
            converging: self.converging.clone(),
            cancel_token: self.cancel_token.clone(),
            config: Arc::clone(&self.config),
        };

        // Child token: cancelled when either the supervisor shuts down
        // (cancel_token) or this specific watcher is replaced/removed.
        let watcher_cancel = ctx.cancel_token.child_token();

        {
            let states = ctx.state.read().await;
            if !states.iter().any(|s| {
                s.index == index
                    && same_recovery_observation(accepted, s)
                    && s.container_status == accepted.container_status
                    && s.health != ClientHealth::GivenUp
                    && !s.manually_stopped
            }) {
                return false;
            }
            let mut handles = ctx.watcher_handles.write().await;
            let config = ctx.config.read();
            if !config.headless.as_ref().is_some_and(|h| {
                index <= h.client_count()
                    && (accepted.container_status == ContainerStatus::Running
                        || h.restart_policy == RestartPolicy::Auto)
            }) {
                return false;
            }
            let std::collections::hash_map::Entry::Vacant(slot) = handles.entry(index) else {
                return false;
            };
            slot.insert(watcher_cancel.clone());
        }

        tokio::spawn(async move {
            exit_watcher_loop(ctx, index, container_name, watcher_cancel).await;
        });
        true
    }
}

fn same_recovery_observation(a: &ClientState, b: &ClientState) -> bool {
    a.restart_count == b.restart_count
        && a.last_restart == b.last_restart
        && a.consecutive_failures == b.consecutive_failures
        && a.first_seen == b.first_seen
        && a.restarting == b.restarting
        && a.manually_stopped == b.manually_stopped
}

async fn exit_watcher_loop(
    ctx: ExitWatcherCtx,
    index: u32,
    container_name: String,
    cancel_token: CancellationToken,
) {
    let mut retry_delay = Duration::from_secs(1);
    let max_retry_delay = Duration::from_secs(30);

    loop {
        // Watch the container for exit
        let mut stream = ctx.container_mgr.wait_container(&container_name);

        let wait_result = tokio::select! {
            _ = cancel_token.cancelled() => {
                tracing::debug!(container = %container_name, "Exit watcher cancelled");
                // Clean up our handle
                ctx.watcher_handles.write().await.remove(&index);
                return;
            }
            result = stream.next() => result,
        };

        // Classify the result into (exit_code, is_clean_exit) or a transient
        // stream error that warrants a retry.
        //
        // Bollard quirk: `wait_container` converts non-zero exit codes into
        // `Err(DockerContainerWaitError { code, error })`, so `Ok(response)`
        // only fires for exit code 0.
        let (exit_code, mut is_clean_exit) = match wait_result {
            Some(Ok(response)) => {
                // Clean exit (code 0) — but may still be OOM killed
                retry_delay = Duration::from_secs(1);
                let code = response.status_code;
                tracing::info!(
                    container = %container_name,
                    exit_code = code,
                    "Container exited cleanly"
                );
                (code, true)
            }
            Some(Err(bollard::errors::Error::DockerContainerWaitError { code, error })) => {
                // Non-zero exit — this is a crash, not a stream error
                retry_delay = Duration::from_secs(1);
                tracing::info!(
                    container = %container_name,
                    exit_code = code,
                    error = %error,
                    "Container crashed"
                );
                (code, false)
            }
            Some(Err(e)) => {
                // Transient stream error (socket drop, etc.) — retry with backoff
                tracing::warn!(
                    container = %container_name,
                    error = %e,
                    "Exit watcher stream error, retrying in {:?}",
                    retry_delay
                );
                #[cfg(test)]
                startup_tests::hold_wait_error_for_reconfiguration(&ctx.dirs, index).await;
                tokio::select! {
                    biased;
                    _ = cancel_token.cancelled() => {
                        ctx.watcher_handles.write().await.remove(&index);
                        return;
                    }
                    _ = tokio::time::sleep(retry_delay) => (),
                }
                retry_delay = (retry_delay * 2).min(max_retry_delay);
                continue;
            }
            None => {
                // Stream ended without a result — unexpected
                tracing::warn!(
                    container = %container_name,
                    "Exit watcher stream ended unexpectedly"
                );
                ctx.watcher_handles.write().await.remove(&index);
                return;
            }
        };

        // Check for OOM kill: the kernel kills the game process but the
        // entrypoint exits cleanly (code 0). Without this check, OOM kills
        // look like normal restarts and never trigger backoff.
        if is_clean_exit && ctx.container_mgr.was_oom_killed(&container_name).await {
            is_clean_exit = false;
            tracing::warn!(
                container = %container_name,
                "Container was OOM killed (exit code 0 but OOMKilled=true)"
            );
        }

        // A container can stay running through multiple config reloads. Decide on
        // its exit using the effective settings now, not when its wait began.
        let settings = ctx
            .config
            .read()
            .headless
            .as_ref()
            .filter(|h| index <= h.client_count())
            .map(|h| {
                (
                    h.restart_policy.clone(),
                    h.max_restart_attempts,
                    h.restart_backoff_cap,
                )
            });
        let Some((restart_policy, max_restart_attempts, backoff_cap)) = settings else {
            ctx.watcher_handles.write().await.remove(&index);
            return;
        };
        // Update state with exit info
        let should_restart = {
            let mut state_lock = ctx.state.write().await;
            if let Some(s) = state_lock.iter_mut().find(|s| s.index == index) {
                s.container_status = ContainerStatus::Stopped;
                s.health = ClientHealth::Down;

                if !is_clean_exit {
                    let in_grace_period =
                        Utc::now().signed_duration_since(s.first_seen).num_seconds() < 180;
                    if !in_grace_period {
                        s.consecutive_failures += 1;
                    }
                }

                if s.consecutive_failures >= max_restart_attempts {
                    s.health = ClientHealth::GivenUp;
                }

                restart_policy == RestartPolicy::Auto
                    && !s.manually_stopped
                    && s.health != ClientHealth::GivenUp
                    && s.consecutive_failures < max_restart_attempts
            } else {
                false
            }
        };

        if !should_restart {
            let reason = {
                let state_lock = ctx.state.read().await;
                if let Some(s) = state_lock.iter().find(|s| s.index == index) {
                    if s.manually_stopped {
                        "manually stopped"
                    } else {
                        "policy or given up"
                    }
                } else {
                    "client removed"
                }
            };
            tracing::info!(
                container = %container_name,
                exit_code,
                "Not restarting ({reason})"
            );
            ctx.watcher_handles.write().await.remove(&index);
            return;
        }

        // Mark as restarting
        {
            let mut state_lock = ctx.state.write().await;
            if let Some(s) = state_lock.iter_mut().find(|s| s.index == index) {
                s.restarting = true;
            }
        }

        // Get failure count for backoff calculation
        let failures = {
            let state_lock = ctx.state.read().await;
            state_lock
                .iter()
                .find(|s| s.index == index)
                .map(|s| s.consecutive_failures)
                .unwrap_or(0)
        };

        // Apply backoff for crash restarts
        if !is_clean_exit && failures > 0 {
            let delay = backoff_duration(failures, backoff_cap);
            tracing::info!(
                container = %container_name,
                delay_secs = delay.as_secs(),
                failures,
                "Backing off before restart"
            );
            tokio::select! {
                biased;
                _ = cancel_token.cancelled() => (),
                _ = tokio::time::sleep(delay) => (),
            }
        }

        let keep_watching = !cancel_token.is_cancelled()
            && recover_stopped(&ctx, index, &container_name, &cancel_token, is_clean_exit).await;
        // Finish this recovery before either retiring the owner or observing another exit.
        if let Some(client) = ctx
            .state
            .write()
            .await
            .iter_mut()
            .find(|s| s.index == index)
        {
            client.restarting = false;
        }
        if !keep_watching {
            ctx.watcher_handles.write().await.remove(&index);
            return;
        }
    }
}

enum AutomaticStart {
    Started,
    AlreadyRunning,
    Deferred,
    Cancelled,
}

async fn eligible(ctx: &ExitWatcherCtx, index: u32) -> bool {
    let states = ctx.state.read().await;
    let cfg = ctx.config.read();
    cfg.headless.as_ref().is_some_and(|h| {
        h.restart_policy == RestartPolicy::Auto
            && index <= h.client_count()
            && states.iter().any(|s| {
                s.index == index
                    && !s.manually_stopped
                    && s.health != ClientHealth::GivenUp
                    && s.consecutive_failures < h.max_restart_attempts
            })
    })
}

fn busy(error: &anyhow::Error) -> bool {
    matches!(
        error.downcast_ref::<std::fs::TryLockError>(),
        Some(std::fs::TryLockError::WouldBlock)
    )
}

async fn automatic_start(
    ctx: &ExitWatcherCtx,
    index: u32,
    name: &str,
    cancel: &CancellationToken,
) -> anyhow::Result<AutomaticStart> {
    use AutomaticStart::*;
    if cancel.is_cancelled() || !eligible(ctx, index).await {
        return Ok(Cancelled);
    }
    if ctx.converging.load(Ordering::Acquire) {
        return Ok(Deferred);
    }
    let config = ctx.config.read().clone();
    if crate::headless::b1::enabled(&config) {
        let (host, port) = crate::server_detect::resolve_server_addr(&config, &ctx.dirs);
        let spt = SptClient::new(&host, port)?;
        if spt.loaded_server_mods().await.is_err() {
            return Ok(Deferred);
        }
        if cancel.is_cancelled()
            || !eligible(ctx, index).await
            || ctx.converging.load(Ordering::Acquire)
        {
            return Ok(Cancelled);
        }
        let b1_ctx = crate::headless::b1::Context {
            dirs: &ctx.dirs,
            manager: &ctx.container_mgr,
            db: &ctx.db,
            spt: &spt,
            config: &config,
        };
        return match crate::headless::b1::switch::start_if(b1_ctx, index, async {
            eligible(ctx, index).await
                && !cancel.is_cancelled()
                && !ctx.converging.load(Ordering::Acquire)
                && crate::headless::b1::enabled(&ctx.config.read())
        })
        .await
        {
            Ok(true) => Ok(Started),
            Ok(false) => Ok(Cancelled),
            Err(error) if busy(&error) => Ok(Deferred),
            Err(error) => Err(error),
        };
    }
    anyhow::ensure!(
        crate::headless::b1::read_view(&ctx.dirs, index)?.is_none(),
        "native automatic recovery cannot start a generation-backed client"
    );
    let transition = match crate::server_transition::acquire(&ctx.dirs).await {
        Err(e) if busy(&e) => return Ok(Deferred),
        other => other?,
    };
    let policy_guard = match crate::headless::exclusions::lifecycle::acquire(&ctx.dirs, index) {
        Err(e) if busy(&e) => return Ok(Deferred),
        other => other?,
    };
    let guard = crate::headless::exclusions::PreparationGuard::from_held(
        &ctx.dirs,
        index,
        transition,
        policy_guard,
    )?;
    let inspection = ctx.container_mgr.inspect(name).await.ok();
    match classify_container_state(inspection.as_ref().and_then(|i| i.state.as_ref())) {
        ContainerStatus::Stopped => (),
        ContainerStatus::Running => return Ok(AlreadyRunning),
        _ => return Ok(Deferred),
    }
    let (host, port) = crate::server_detect::resolve_server_addr(&ctx.config.read(), &ctx.dirs);
    let spt = SptClient::new(&host, port)?;
    if spt.loaded_server_mods().await.is_err() {
        return Ok(Deferred);
    }
    if cancel.is_cancelled() || !eligible(ctx, index).await {
        return Ok(Cancelled);
    }
    if ctx.converging.load(Ordering::Acquire) {
        return Ok(Deferred);
    }
    let policy = crate::headless::exclusions::lifecycle::current_policy(&ctx.db)?;
    crate::headless::exclusions::runtime::prepare_stopped_client(
        &ctx.container_mgr,
        &ctx.dirs,
        &spt,
        policy,
        index,
        guard.clone(),
    )
    .await?;
    guard.validate(&ctx.dirs, index)?;
    if cancel.is_cancelled() || !eligible(ctx, index).await {
        return Ok(Cancelled);
    }
    if ctx.converging.load(Ordering::Acquire) {
        return Ok(Deferred);
    }
    ctx.container_mgr.start(name).await?;
    Ok(Started)
}

async fn recover_stopped(
    ctx: &ExitWatcherCtx,
    index: u32,
    name: &str,
    cancel: &CancellationToken,
    clean: bool,
) -> bool {
    loop {
        let result = if ctx
            .config
            .read()
            .headless
            .as_ref()
            .is_some_and(|h| h.immutable_generations)
        {
            if cancel.is_cancelled() {
                return false;
            }
            automatic_start(ctx, index, name, cancel).await
        } else {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return false,
                r = automatic_start(ctx,index,name,cancel) => r,
            }
        };
        let delay = match result {
            Ok(AutomaticStart::Started) => {
                let mut states = ctx.state.write().await;
                if let Some(s) = states.iter_mut().find(|s| s.index == index) {
                    s.restart_count += 1;
                    s.first_seen = Utc::now();
                    s.last_restart = Some(s.first_seen);
                    s.restarting = false;
                    if clean {
                        s.consecutive_failures = 0;
                    }
                }
                tracing::info!(container = name, "Restarted successfully");
                return true;
            }
            Ok(AutomaticStart::AlreadyRunning) => return true,
            Ok(AutomaticStart::Cancelled) => return false,
            Ok(AutomaticStart::Deferred) => Duration::from_secs(1),
            Err(e) => {
                let mut states = ctx.state.write().await;
                let Some(s) = states.iter_mut().find(|s| s.index == index) else {
                    return false;
                };
                let cfg = ctx.config.read();
                let Some(h) = &cfg.headless else { return false };
                s.consecutive_failures = s.consecutive_failures.saturating_add(1);
                tracing::error!(container=name, err=%e, failures=s.consecutive_failures, "Failed to restart");
                if s.consecutive_failures >= h.max_restart_attempts {
                    s.health = ClientHealth::GivenUp;
                    s.restarting = false;
                    return false;
                }
                backoff_duration(s.consecutive_failures, h.restart_backoff_cap)
            }
        };
        tokio::select! {
            _ = cancel.cancelled() => return false,
            _ = tokio::time::sleep(delay) => (),
        }
    }
}

async fn tail_container_logs(
    mgr: &ContainerManager,
    container: &str,
    lines: usize,
) -> anyhow::Result<String> {
    let mut stream = mgr.log_stream(container, lines, false);
    let mut output = Vec::new();

    while let Some(log) = stream.next().await {
        match log? {
            bollard::container::LogOutput::StdOut { message } => {
                output.extend_from_slice(&message);
            }
            bollard::container::LogOutput::StdErr { message } => {
                output.extend_from_slice(&message);
            }
            _ => {}
        }
    }

    Ok(String::from_utf8_lossy(&output).to_string())
}

fn classify_container_state(state: Option<&bollard::models::ContainerState>) -> ContainerStatus {
    let Some(s) = state else {
        return ContainerStatus::Unknown;
    };
    if s.paused != Some(false) || s.restarting != Some(false) {
        return ContainerStatus::Unknown;
    }
    match (s.status.as_ref().map(|v| v.as_ref()), s.running, s.pid) {
        // Podman reports a container it has initialized (manual `podman init`
        // or an interrupted start) as `created` with the non-zero Pid of the
        // init process; Running=false is the positive stopped evidence.
        (Some("created"), Some(false), _) => ContainerStatus::Stopped,
        (Some("exited"), Some(false), Some(0)) => ContainerStatus::Stopped,
        (Some("running"), Some(true), Some(pid)) if pid > 0 => ContainerStatus::Running,
        _ => ContainerStatus::Unknown,
    }
}

pub fn compute_health(
    container_running: bool,
    fika_status: Option<EHeadlessStatus>,
    server_up: bool,
) -> ClientHealth {
    if !container_running {
        return ClientHealth::Down;
    }

    if !server_up {
        return ClientHealth::Degraded;
    }

    match fika_status {
        Some(EHeadlessStatus::Ready) | Some(EHeadlessStatus::InRaid) => ClientHealth::Healthy,
        Some(EHeadlessStatus::Unknown(_)) => ClientHealth::Degraded,
        None => ClientHealth::Degraded,
    }
}

pub fn backoff_duration(failures: u32, cap: u64) -> Duration {
    let base = 5u64;
    let power = 2u64.saturating_pow(failures);
    let exponential = base.saturating_mul(power);
    let capped = exponential.min(cap);
    Duration::from_secs(capped)
}

#[cfg(test)]
mod startup_tests;

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    #[test]
    fn podman_initialized_container_classifies_as_stopped() {
        // Podman maps an initialized container to `created` with the non-zero
        // Pid of its init process; the supervisor must see it as Stopped so
        // automatic recovery can prepare and start it instead of deferring
        // forever.
        let state = |json: serde_json::Value| {
            serde_json::from_value::<bollard::models::ContainerState>(json).unwrap()
        };
        assert_eq!(
            super::classify_container_state(Some(&state(serde_json::json!({
                "Status": "created", "Running": false, "Paused": false,
                "Restarting": false, "Pid": 1357
            })))),
            crate::client::ContainerStatus::Stopped
        );
        assert_eq!(
            super::classify_container_state(Some(&state(serde_json::json!({
                "Status": "created", "Running": true, "Paused": false,
                "Restarting": false, "Pid": 1357
            })))),
            crate::client::ContainerStatus::Unknown,
            "positive stopped evidence is still required"
        );
    }

    #[test]
    fn ready_memory_restart_uses_explicit_installation_not_external_config_root() {
        for case in ["memory", "memory-invalid", "memory-raid", "memory-manual"] {
            crate::headless::exclusions::test_support::run("client::supervisor::tests::ready_memory_restart_uses_explicit_installation_not_external_config_root",case,|f| async move {
                let case=std::env::var("QUMA_TASK2_CASE").unwrap();
                if case=="memory-invalid" {f.db.lock().conn().execute("DROP TABLE mod_groups",[]).unwrap();}
                let external=tempfile::tempdir().unwrap();
                let config=crate::config::Config { quma_dir:Some(external.path().to_owned()),headless:Some(crate::config::HeadlessConfig::default()),..Default::default()};
                let supervisor=super::ClientSupervisor::new(f.manager,std::sync::Arc::new(f.dirs.clone()),crate::spt::server::SptClient::new("127.0.0.1",1).unwrap(),std::sync::Arc::new(parking_lot::RwLock::new(config)),external.path().join("elsewhere.toml"),f.db,Default::default(),tokio_util::sync::CancellationToken::new());
                let mut state=recovery_state();state.container_status=crate::client::ContainerStatus::Running;state.fika_status=Some(crate::spt::headless::EHeadlessStatus::Ready);
                if case=="memory-raid" {state.fika_status=Some(crate::spt::headless::EHeadlessStatus::InRaid);}
                if case=="memory-manual" {state.manually_stopped=true;}
                supervisor.state.write().await.push(state);
                let result=supervisor.restart_ready_client(1).await;
                if case=="memory-invalid" {assert!(result.is_err());}else{result.unwrap();}
                assert!(!external.path().join("headless-policy").exists());
                if case=="memory" {assert!(f.dirs.root.join("headless-policy/client-1").is_dir());}
            });
        }
    }
    fn recovery_state() -> crate::client::ClientState {
        crate::client::ClientState {
            index: 1,
            container_name: "fika-headless-1".into(),
            container_status: crate::client::ContainerStatus::Stopped,
            fika_status: None,
            players: vec![],
            cpu_percent: None,
            memory_mb: None,
            restart_count: 0,
            last_restart: None,
            health: crate::client::ClientHealth::Down,
            restarting: false,
            consecutive_failures: 0,
            first_seen: chrono::Utc::now(),
            manually_stopped: false,
            profile_id: Some("profile".into()),
            prev_fika_status: None,
        }
    }

    #[test]
    fn clean_and_crash_recovery_refuse_invalid_policy() {
        for case in ["clean", "crash"] {
            crate::headless::exclusions::test_support::run(
                "client::supervisor::tests::clean_and_crash_recovery_refuse_invalid_policy",
                case,
                |f| async move {
                    f.db.lock()
                        .conn()
                        .execute("DROP TABLE mod_groups", [])
                        .unwrap();
                    let mut server = crate::headless::exclusions::test_support::OwnedManifest::start_for_supervisor(Arc::new(true.into()),Arc::new(true.into()));
                    let cfg = crate::config::Config {
                        headless: Some(HeadlessConfig {
                            clients: vec![Default::default()],
                            max_restart_attempts: 1,
                            restart_policy: RestartPolicy::Auto,
                            ..Default::default()
                        }),
                        server_host: Some("127.0.0.1".into()),
                        server_port: Some(server.port),
                        ..Default::default()
                    };
                    let state =
                        std::sync::Arc::new(tokio::sync::RwLock::new(vec![recovery_state()]));
                    let cancel = tokio_util::sync::CancellationToken::new();
                    let ctx = super::ExitWatcherCtx {
                        container_mgr: f.manager,
                        dirs: std::sync::Arc::new(f.dirs),
                        db: f.db,
                        state: state.clone(),
                        watcher_handles: Default::default(),
                        converging: Default::default(),
                        cancel_token: cancel.clone(),
                        config: std::sync::Arc::new(parking_lot::RwLock::new(cfg)),
                    };
                    let err = super::automatic_start(&ctx, 1, "fika-headless-1", &cancel)
                        .await
                        .err()
                        .expect("configured client must reach the invalid policy database");
                    assert!(
                        format!("{err:#}").contains("no such table: mod_groups"),
                        "wrong recovery refusal: {err:#}"
                    );
                    tokio::time::timeout(
                        std::time::Duration::from_secs(5),
                        super::exit_watcher_loop(ctx, 1, "fika-headless-1".into(), cancel),
                    )
                    .await
                    .unwrap();
                    let states = state.read().await;
                    assert_eq!(states[0].restart_count, 0);
                    assert_eq!(states[0].consecutive_failures, 1);
                    assert_eq!(states[0].health, ClientHealth::GivenUp);
                    assert_eq!(server.request_count(), 0);
                    server.stop_join().unwrap();
                },
            );
        }
    }
    use super::*;

    #[test]
    fn health_healthy_when_running_and_ready() {
        assert_eq!(
            compute_health(true, Some(EHeadlessStatus::Ready), true),
            ClientHealth::Healthy
        );
    }

    #[test]
    fn health_healthy_when_running_and_in_raid() {
        assert_eq!(
            compute_health(true, Some(EHeadlessStatus::InRaid), true),
            ClientHealth::Healthy
        );
    }

    #[test]
    fn health_degraded_when_running_but_not_connected() {
        assert_eq!(compute_health(true, None, true), ClientHealth::Degraded);
    }

    #[test]
    fn health_degraded_when_server_down() {
        assert_eq!(
            compute_health(true, Some(EHeadlessStatus::Ready), false),
            ClientHealth::Degraded
        );
    }

    #[test]
    fn health_down_when_container_stopped() {
        assert_eq!(compute_health(false, None, true), ClientHealth::Down);
    }

    #[test]
    fn backoff_exponential() {
        assert_eq!(backoff_duration(0, 300), Duration::from_secs(5));
        assert_eq!(backoff_duration(1, 300), Duration::from_secs(10));
        assert_eq!(backoff_duration(2, 300), Duration::from_secs(20));
        assert_eq!(backoff_duration(3, 300), Duration::from_secs(40));
    }

    #[test]
    fn backoff_capped() {
        assert_eq!(backoff_duration(10, 300), Duration::from_secs(300));
        assert_eq!(backoff_duration(100, 300), Duration::from_secs(300));
    }

    #[test]
    fn backoff_custom_cap() {
        assert_eq!(backoff_duration(10, 60), Duration::from_secs(60));
    }

    #[test]
    fn manually_stopped_prevents_restart_decision() {
        // The restart decision logic: policy == Auto && !manually_stopped && health != GivenUp
        let policy = RestartPolicy::Auto;
        let manually_stopped = true;
        let health = ClientHealth::Down;
        let consecutive_failures = 0u32;
        let max_restart_attempts = 5u32;

        let should_restart = policy == RestartPolicy::Auto
            && !manually_stopped
            && health != ClientHealth::GivenUp
            && consecutive_failures < max_restart_attempts;

        assert!(!should_restart);
    }
}
