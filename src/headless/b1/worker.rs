use std::{collections::BTreeMap, time::Duration};

use crate::client::{ClientState, ContainerStatus};
use anyhow::Context as _;
use tokio_util::sync::CancellationToken;

use super::*;

const TICK_INTERVAL: Duration = Duration::from_secs(15);
const METADATA_INTERVAL: Duration = Duration::from_secs(60);
const RETRY_DELAYS: [u64; 6] = [15, 30, 60, 120, 240, 300];
const MAX_CLIENTS: usize = 16;

#[derive(Default)]
pub struct Worker {
    state: parking_lot::Mutex<WorkerState>,
}

#[derive(Default)]
struct WorkerState {
    last_metadata: Option<tokio::time::Instant>,
    last_boot: Option<inventory::Boot>,
    last_config: Option<Config>,
    server_ready: Option<bool>,
    desired: Option<Selection>,
    observations: BTreeMap<u32, ClientObservation>,
    pending: std::collections::BTreeSet<u32>,
    failures: BTreeMap<u32, Failure>,
    statuses: BTreeMap<u32, (&'static str, Option<&'static str>)>,
    cursor: u32,
    gc_pending: bool,
    gc_retry_at: Option<tokio::time::Instant>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ClientObservation {
    status: ClientStatus,
    restarting: bool,
    manually_stopped: bool,
    selected: Option<Selection>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ClientStatus {
    Running,
    Stopped,
    Unknown,
}

impl From<&ClientState> for ClientObservation {
    fn from(client: &ClientState) -> Self {
        let status = match &client.container_status {
            ContainerStatus::Running => ClientStatus::Running,
            ContainerStatus::Stopped => ClientStatus::Stopped,
            ContainerStatus::Unknown => ClientStatus::Unknown,
        };
        Self {
            status,
            restarting: client.restarting,
            manually_stopped: client.manually_stopped,
            selected: None,
        }
    }
}

#[derive(Clone, Copy)]
struct Failure {
    attempts: u32,
    retry_at: tokio::time::Instant,
}

impl Worker {
    /// Run independently of the monitor so publication and FUSE preparation never stall it.
    pub async fn run(
        self,
        cancel: CancellationToken,
        dirs: Arc<QumaDirs>,
        manager: ContainerManager,
        db: Arc<parking_lot::Mutex<crate::db::Database>>,
        config: Arc<parking_lot::RwLock<Config>>,
        clients: Arc<tokio::sync::RwLock<Vec<ClientState>>>,
    ) {
        let mut ticker = tokio::time::interval(TICK_INTERVAL);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = ticker.tick() => {
                    let snapshot = config.read().clone();
                    let (host, port) = crate::server_detect::resolve_server_addr(&snapshot, &dirs);
                    let Ok(spt) = crate::spt::server::SptClient::new(&host, port) else {
                        continue;
                    };
                    let ctx = Context {
                        dirs: &dirs,
                        manager: &manager,
                        db: &db,
                        spt: &spt,
                        config: &snapshot,
                    };
                    let current = clients.read().await.clone();
                    self.tick(ctx, &current).await;
                }
            }
        }
    }

    pub async fn tick(&self, ctx: Context<'_>, clients: &[ClientState]) {
        if !enabled(ctx.config) {
            return;
        }
        let now = tokio::time::Instant::now();
        let ready = ctx.spt.ping().await.is_ok_and(|result| result.ok);
        let (refresh, force) = {
            let mut state = self.state.lock();
            let config_changed = state.last_config.as_ref() != Some(ctx.config);
            let readiness_returned = ready && state.server_ready == Some(false);
            for client in clients {
                let mut next = ClientObservation::from(client);
                next.selected = read_view(ctx.dirs, client.index)
                    .ok()
                    .flatten()
                    .and_then(|view| view.selected);
                let previous = state.observations.insert(client.index, next.clone());
                if previous
                    .as_ref()
                    .is_none_or(|old| old.selected != next.selected)
                {
                    state.gc_pending = true;
                }
                if next.status == ClientStatus::Stopped
                    && previous
                        .as_ref()
                        .is_none_or(|old| old.status != ClientStatus::Stopped)
                {
                    state.pending.insert(client.index);
                }
            }
            if state
                .observations
                .keys()
                .any(|index| !clients.iter().any(|client| client.index == *index))
            {
                state.gc_pending = true;
            }
            state
                .observations
                .retain(|index, _| clients.iter().any(|client| client.index == *index));
            // Startup and explicit retirement must also collect when no clients remain.
            state.gc_pending |= state.last_config.is_none();

            let refresh_due = state
                .last_metadata
                .is_none_or(|last| now.duration_since(last) >= METADATA_INTERVAL);
            let refresh = ready && (config_changed || readiness_returned || refresh_due);
            if ready {
                state.server_ready = Some(true);
            } else {
                state.server_ready = Some(false);
            }
            state.last_config = Some(ctx.config.clone());

            (refresh, config_changed || readiness_returned)
        };

        // The daemon is not the only publisher. Compare with the last selection
        // this worker observed, not with the on-disk value just before publication.
        let desired = if refresh {
            match self.refresh_selection(ctx, force).await {
                Ok(selection) => {
                    self.state.lock().last_metadata = Some(now);
                    Some(selection)
                }
                Err(error) => {
                    tracing::warn!(error = %error, "B1 publication refresh deferred");
                    None
                }
            }
        } else {
            generation::selector(ctx.dirs).unwrap_or_else(|error| {
                tracing::warn!(error = %error, "B1 selection unreadable");
                None
            })
        };
        let (mut changed, due) = {
            let mut state = self.state.lock();
            let changed = desired.is_some() && state.desired != desired;
            if changed {
                state.desired.clone_from(&desired);
                state.pending.extend(
                    clients
                        .iter()
                        .filter(|c| c.container_status == ContainerStatus::Stopped)
                        .map(|c| c.index),
                );
            }
            state
                .pending
                .retain(|index| clients.iter().any(|client| client.index == *index));
            let due = state
                .pending
                .iter()
                .copied()
                .filter(|index| retry_due(&state, *index, now))
                .collect::<std::collections::BTreeSet<_>>();
            (changed, next_batch(&due, state.cursor))
        };
        if let Some(selection) = desired.as_ref().filter(|_| changed) {
            for client in clients
                .iter()
                .filter(|c| c.container_status == ContainerStatus::Running)
            {
                self.record_running_status(ctx.dirs, client.index, selection);
            }
        }

        for index in due.into_iter().take(MAX_CLIENTS) {
            if !ready {
                self.record_status(ctx.dirs, index, "waiting_for_server", None);
                continue;
            }
            let client = clients.iter().find(|client| client.index == index);
            if client.is_none_or(|client| {
                client.container_status != ContainerStatus::Stopped || client.restarting
            }) {
                continue;
            }
            match self.prepare(ctx, index).await {
                Ok(PrepareOutcome::Deferred) => {}
                Ok(outcome) => {
                    let mut state = self.state.lock();
                    state.failures.remove(&index);
                    state.pending.remove(&index);
                    state.cursor = index;
                    if let Some(observed) = state.observations.get_mut(&index) {
                        observed.selected = read_view(ctx.dirs, index)
                            .ok()
                            .flatten()
                            .and_then(|view| view.selected);
                    }
                    changed |= outcome == PrepareOutcome::Prepared;
                }
                Err(error) => {
                    let mut state = self.state.lock();
                    let failures = state.failures.entry(index).or_insert(Failure {
                        attempts: 0,
                        retry_at: now,
                    });
                    failures.attempts = failures.attempts.saturating_add(1);
                    let delay = retry_delay(failures.attempts);
                    failures.retry_at = now + delay;
                    let reason = if error.to_string().contains("bootstrap_incomplete") {
                        "bootstrap_incomplete"
                    } else {
                        "preparation_failed"
                    };
                    let _ = status::record(
                        ctx.dirs,
                        index,
                        "retrying",
                        Some(reason),
                        Some(delay.as_secs()),
                    );
                    state.statuses.insert(index, ("retrying", Some(reason)));
                    tracing::warn!(client = index, error = %error, "B1 client preparation deferred");
                }
            }
        }

        let collect = {
            let mut state = self.state.lock();
            state.gc_pending |= changed;
            state.gc_pending && state.gc_retry_at.is_none_or(|retry| now >= retry)
        };
        if collect {
            match gc::collect(ctx).await {
                Ok(_) => {
                    let mut state = self.state.lock();
                    state.gc_pending = false;
                    state.gc_retry_at = None;
                }
                Err(error) => {
                    self.state.lock().gc_retry_at = Some(now + METADATA_INTERVAL);
                    tracing::warn!(error = %error, "B1 generation collection deferred");
                }
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn expire_metadata(&self) {
        self.state.lock().last_metadata = None;
    }

    fn record_status(
        &self,
        dirs: &QumaDirs,
        index: u32,
        state_name: &'static str,
        reason: Option<&'static str>,
    ) {
        let mut state = self.state.lock();
        if state.statuses.get(&index) == Some(&(state_name, reason))
            && status::SyncStatus::read(dirs, index).state == state_name
        {
            return;
        }
        if status::record(dirs, index, state_name, reason, None).is_ok() {
            state.statuses.insert(index, (state_name, reason));
        }
    }

    fn record_running_status(&self, dirs: &QumaDirs, index: u32, desired: &Selection) {
        let state = match read_view(dirs, index) {
            Ok(Some(view)) if view.bootstrap.is_some() => ("blocked", Some("bootstrap_incomplete")),
            Ok(Some(view)) if view.binding.is_some() && view.selected.as_ref() == Some(desired) => {
                ("current", None)
            }
            Ok(Some(view)) if view.binding.is_some() => ("waiting_for_stop", None),
            _ => ("blocked", Some("mount_unproven")),
        };
        self.record_status(dirs, index, state.0, state.1);
    }

    async fn refresh_selection(&self, ctx: Context<'_>, force: bool) -> anyhow::Result<Selection> {
        let boot = inventory::boot(&ctx.source()).await?;
        let source = ctx.db.lock().headless_publication()?;
        ensure!(source.active.is_none(), "publication_incomplete");
        if !force && source.fence.is_none() && self.state.lock().last_boot.as_ref() == Some(&boot) {
            if let Some(selection) = generation::selector(ctx.dirs)? {
                if selection.lineage == source.stamp.lineage
                    && selection.revision == source.stamp.revision
                {
                    return Ok(selection);
                }
            }
        }
        let transition = crate::server_transition::acquire(ctx.dirs).await?;
        let selection = generation::publish(ctx, &transition).await?.selection();
        self.state.lock().last_boot = Some(boot);
        Ok(selection)
    }

    async fn prepare(&self, ctx: Context<'_>, index: u32) -> anyhow::Result<PrepareOutcome> {
        let Some(current) = generation::selector(ctx.dirs)? else {
            self.record_status(ctx.dirs, index, "waiting_for_publication", None);
            return Ok(PrepareOutcome::Deferred);
        };
        let view = read_view(ctx.dirs, index)?;
        if view.as_ref().is_some_and(|view| view.bootstrap.is_some()) {
            self.record_status(ctx.dirs, index, "blocked", Some("bootstrap_incomplete"));
            return Ok(PrepareOutcome::Settled);
        }
        if view.as_ref().and_then(|view| view.selected.as_ref()) == Some(&current) {
            self.record_status(ctx.dirs, index, "current", None);
            return Ok(PrepareOutcome::Settled);
        }
        self.record_status(ctx.dirs, index, "applying", None);
        let prepared = switch::prepare(ctx, index).await?;
        let selected = read_view(ctx.dirs, index)?.and_then(|view| view.selected);
        let latest =
            generation::desired(ctx.dirs)?.context("publication disappeared during preparation")?;
        ensure!(
            selected.as_ref() == Some(&prepared) && latest.selection() == prepared,
            "client selection changed during preparation"
        );
        self.record_status(ctx.dirs, index, "current", None);
        Ok(PrepareOutcome::Prepared)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PrepareOutcome {
    Settled,
    Prepared,
    Deferred,
}

fn retry_delay(attempts: u32) -> Duration {
    let index = attempts.saturating_sub(1) as usize;
    Duration::from_secs(RETRY_DELAYS[index.min(RETRY_DELAYS.len() - 1)])
}

fn retry_due(state: &WorkerState, index: u32, now: tokio::time::Instant) -> bool {
    state
        .failures
        .get(&index)
        .is_none_or(|failure| now >= failure.retry_at)
}

fn next_batch(pending: &std::collections::BTreeSet<u32>, cursor: u32) -> Vec<u32> {
    let mut indices = pending.iter().copied().collect::<Vec<_>>();
    if !indices.is_empty() {
        let split = indices.partition_point(|index| *index <= cursor);
        indices.rotate_left(split);
    }
    indices.truncate(MAX_CLIENTS);
    indices
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn b1_worker_retry_backoff_caps_at_five_minutes() {
        assert_eq!(
            (1..=7)
                .map(|n| retry_delay(n).as_secs())
                .collect::<Vec<_>>(),
            [15, 30, 60, 120, 240, 300, 300]
        );
    }

    #[test]
    fn b1_worker_batches_are_bounded_and_round_robin() {
        let pending = (1..=20).collect::<std::collections::BTreeSet<_>>();
        let batch = next_batch(&pending, 16);
        assert_eq!(batch.len(), 16);
        assert_eq!(
            batch,
            [17, 18, 19, 20, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12]
        );
        assert_eq!(pending.len(), 20, "deferred indices remain queued");
    }
}
