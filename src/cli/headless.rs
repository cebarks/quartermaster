use anyhow::{bail, Context, Result};
use clap::Subcommand;
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::time::Duration;

use crate::client::{ClientHealth, ClientState, ContainerStatus};
use crate::config::is_fika_installed;
use crate::spt::headless::EHeadlessStatus;

use super::common::confirm;

#[derive(Debug)]
struct ClientInRaidError(String);
impl std::fmt::Display for ClientInRaidError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}
impl std::error::Error for ClientInRaidError {}

#[derive(Subcommand)]
pub enum HeadlessAction {
    /// Resume one interrupted first boot after reviewing the local attempt
    ResumeBootstrap {
        #[arg(value_parser=clap::value_parser!(u32).range(1..=16))]
        client: u32,
        #[arg(long)]
        attempt: String,
        /// Reviewed full ID of a never-started Create outcome missing from the journal
        #[arg(long)]
        created_id: Option<String>,
    },
    /// Review or quarantine an exact certified, untracked publication unit
    RetireUntracked {
        unit_id: String,
        #[arg(long, conflicts_with = "confirm", required_unless_present = "confirm")]
        check: bool,
        #[arg(long, required_unless_present = "check")]
        confirm: Option<String>,
    },
    /// Inspect a running/stopped client or backfill a stopped client's private payload
    Prepare {
        #[arg(value_parser = clap::value_parser!(u32).range(1..))]
        client: u32,
        /// Read-only: do not create a lock, receipt or payload
        #[arg(long)]
        check: bool,
        /// Rehash placed files; with --check also diagnose complete publication evidence
        #[arg(long)]
        full: bool,
    },
    /// Reconcile tracked headless exclusions offline (never stops or starts clients)
    ReconcileExclusions {
        #[arg(value_parser = clap::value_parser!(u32).range(1..))]
        client: u32,
        /// Plan only; do not create policy state, locks, masks or mounts
        #[arg(long)]
        check: bool,
    },
    /// Recheck one interrupted source publication using restored evidence only
    VerifyPublication {
        /// Opaque local publication write ID; force options are not accepted
        write_id: String,
    },
    /// Show headless client status
    Status {
        /// Client number for detailed view
        client: Option<u32>,
    },
    /// Create a new headless client
    Create,
    /// Delete a specific headless client
    Delete {
        /// Client number
        client: u32,
        /// Force delete even if client is in a raid
        #[arg(long)]
        force: bool,
    },
    /// Stream container logs for a client
    Logs {
        /// Client number
        client: u32,
        /// Follow log output
        #[arg(long, short)]
        follow: bool,
    },
    /// Stop a headless client
    Stop {
        /// Client number
        client: u32,
    },
    /// Start a headless client
    Start {
        /// Client number
        client: u32,
    },
    /// Restart a headless client
    Restart {
        /// Client number
        client: u32,
    },
    /// Gracefully restart a headless client via Fika ShutdownClient API
    GracefulRestart {
        /// Client number
        client: u32,
    },
    /// Rename a headless client (sets Fika alias)
    Rename {
        /// Client number
        client: u32,
        /// Display name (empty to clear)
        #[arg(default_value = "")]
        name: String,
    },
    /// Set the desired number of headless clients
    Scale {
        /// Desired number of clients (max 16)
        #[arg(value_parser = clap::value_parser!(u32).range(0..=16))]
        count: u32,
    },
    /// Tear down and recreate all headless client containers and overlays
    Rebuild,
}

struct HeadlessApiClient {
    client: reqwest::Client,
    base_url: String,
    token: String,
}

#[derive(Deserialize)]
struct OperationIdResponse {
    operation_id: u64,
}

#[derive(Deserialize)]
struct GracefulRestartResponse {
    result: String,
}

#[derive(Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum OperationStatus {
    Running,
    Completed,
    Failed { error: String },
}

#[derive(Deserialize)]
struct ErrorResponse {
    error: Option<String>,
    message: String,
}

#[derive(Serialize)]
struct ScaleRequest {
    count: u32,
    force: bool,
}

#[derive(Serialize)]
struct DeleteRequest {
    force: bool,
}

#[derive(Serialize)]
struct RebuildRequest {
    force: bool,
}

#[derive(Serialize)]
struct RenameRequest {
    name: String,
}

impl HeadlessApiClient {
    fn new(spt_dir: &Path) -> Result<Self> {
        let (token, url) = crate::web::api_auth::read_api_token(spt_dir)?;
        let client = reqwest::Client::builder()
            .danger_accept_invalid_certs(true)
            .timeout(Duration::from_secs(30))
            .build()?;
        Ok(Self {
            client,
            base_url: url,
            token,
        })
    }

    async fn check_server(&self) -> Result<()> {
        match self
            .client
            .get(format!("{}/quma/api/headless/status", self.base_url))
            .header("X-Quma-Token", &self.token)
            .timeout(Duration::from_secs(3))
            .send()
            .await
        {
            Ok(_) => Ok(()),
            Err(_) => bail!("Web server is not running. Start it with 'quma serve' first."),
        }
    }

    async fn get(&self, path: &str) -> Result<reqwest::Response> {
        let resp = self
            .client
            .get(format!("{}{}", self.base_url, path))
            .header("X-Quma-Token", &self.token)
            .send()
            .await?;

        if !resp.status().is_success() {
            let body: ErrorResponse = resp.json().await?;
            bail!("{}", body.message);
        }
        Ok(resp)
    }

    async fn post<T: Serialize>(&self, path: &str, body: Option<&T>) -> Result<reqwest::Response> {
        let mut req = self
            .client
            .post(format!("{}{}", self.base_url, path))
            .header("X-Quma-Token", &self.token);
        if let Some(b) = body {
            req = req.json(b);
        }
        let resp = req.send().await?;

        if resp.status() == 409 {
            let body: ErrorResponse = resp.json().await?;
            if body.error.as_deref() == Some("client_in_raid") {
                return Err(ClientInRaidError(body.message).into());
            }
            bail!("{}", body.message);
        }

        if !resp.status().is_success() {
            let body: ErrorResponse = resp.json().await?;
            bail!("{}", body.message);
        }
        Ok(resp)
    }

    async fn poll_operation(&self, op_id: u64) -> Result<()> {
        let timeout = Duration::from_secs(600);
        let start = std::time::Instant::now();
        print!("Operation in progress");
        std::io::Write::flush(&mut std::io::stdout())?;

        loop {
            if start.elapsed() > timeout {
                bail!("Operation timed out — check server logs");
            }
            tokio::time::sleep(Duration::from_millis(1500)).await;
            print!(".");
            std::io::Write::flush(&mut std::io::stdout())?;

            let resp = self
                .get(&format!("/quma/api/headless/operations/{}", op_id))
                .await?;
            let status: OperationStatus = resp.json().await?;
            match status {
                OperationStatus::Completed => {
                    println!(" done");
                    return Ok(());
                }
                OperationStatus::Failed { error } => bail!("Operation failed: {}", error),
                OperationStatus::Running => continue,
            }
        }
    }
}

pub async fn run(
    action: &HeadlessAction,
    dirs: &crate::dirs::QumaDirs,
    config_path: Option<&std::path::Path>,
) -> Result<()> {
    use crate::headless::b1;
    // Native exclusion repair is config-independent, including with broken TOML.
    if let HeadlessAction::ReconcileExclusions { client, check } = action {
        if b1::read_view(dirs, *client)?.is_none() {
            return cmd_reconcile_exclusions(dirs, *client, *check).await;
        }
    }
    if matches!(
        action,
        HeadlessAction::Prepare { .. }
            | HeadlessAction::ReconcileExclusions { .. }
            | HeadlessAction::ResumeBootstrap { .. }
            | HeadlessAction::RetireUntracked { .. }
    ) {
        let path = crate::config::Config::resolve_path(config_path, Some(&dirs.root));
        let config = crate::config::Config::load_read_only_with_env(&path)?;
        if b1::enabled(&config) {
            return generation_action(action, dirs, &config).await;
        }
        if let HeadlessAction::Prepare { client, .. }
        | HeadlessAction::ReconcileExclusions { client, .. } = action
        {
            if b1::read_view(dirs, *client)?.is_some() {
                bail!("immutable client cannot be prepared through the native backend");
            }
        } else {
            bail!("enable immutable_generations in a qualified headless installation first");
        }
    }
    if let HeadlessAction::Prepare {
        client,
        check,
        full,
    } = action
    {
        return cmd_prepare(dirs, config_path, *client, *check, *full).await;
    }
    if let HeadlessAction::ReconcileExclusions { client, check } = action {
        return cmd_reconcile_exclusions(dirs, *client, *check).await;
    }
    if let HeadlessAction::VerifyPublication { write_id } = action {
        return cmd_verify_publication(dirs, config_path, write_id).await;
    }
    if !is_fika_installed(dirs) {
        bail!(
            "Fika server mod is not installed.\n\
             Install Fika with: quma install fika-server\n\
             Or run setup: quma setup"
        );
    }

    let api = match HeadlessApiClient::new(&dirs.spt_server) {
        Ok(api) => api,
        Err(_) => bail!("Web server is not running. Start it with 'quma serve' first."),
    };
    api.check_server().await?;

    match action {
        HeadlessAction::Status { client } => cmd_status(&api, *client).await,
        HeadlessAction::Scale { count } => cmd_scale(&api, *count).await,
        HeadlessAction::Create => cmd_create(&api).await,
        HeadlessAction::Delete { client, force } => cmd_delete(&api, *client, *force).await,
        HeadlessAction::Stop { client } => cmd_stop(&api, *client).await,
        HeadlessAction::Start { client } => cmd_start(&api, *client).await,
        HeadlessAction::Restart { client } => cmd_restart(&api, *client).await,
        HeadlessAction::GracefulRestart { client } => cmd_graceful_restart(&api, *client).await,
        HeadlessAction::Rename { client, name } => cmd_rename(&api, *client, name).await,
        HeadlessAction::Logs { client, follow } => cmd_logs(&api, *client, *follow).await,
        HeadlessAction::Rebuild => cmd_rebuild(&api).await,
        HeadlessAction::ResumeBootstrap { .. }
        | HeadlessAction::RetireUntracked { .. }
        | HeadlessAction::ReconcileExclusions { .. }
        | HeadlessAction::Prepare { .. }
        | HeadlessAction::VerifyPublication { .. } => {
            bail!("offline command dispatch invariant")
        }
    }
}

async fn generation_action(
    action: &HeadlessAction,
    dirs: &crate::dirs::QumaDirs,
    config: &crate::config::Config,
) -> Result<()> {
    use crate::{db::Database, headless::b1};
    let check = matches!(
        action,
        HeadlessAction::Prepare { check: true, .. }
            | HeadlessAction::ReconcileExclusions { check: true, .. }
            | HeadlessAction::RetireUntracked { check: true, .. }
    );
    let db = if check {
        Database::open_read_only(&dirs.db_path())?
    } else {
        Database::open_existing_without_migration(&dirs.db_path())?
    };
    let schema_version: i32 = db
        .conn()
        .pragma_query_value(None, "user_version", |row| row.get(0))?;
    anyhow::ensure!(
        schema_version >= 26,
        "headless publication requires database migration 026; upgrade the database with a migration-capable Quartermaster command, then retry (this command does not migrate)"
    );
    if let HeadlessAction::RetireUntracked {
        unit_id,
        check: true,
        confirm: None,
    } = action
    {
        println!(
            "{}",
            serde_json::to_string_pretty(&b1::retirement::preview(dirs, &db, unit_id)?)?
        );
        return Ok(());
    }
    if let HeadlessAction::RetireUntracked {
        unit_id,
        check: false,
        confirm: Some(review),
    } = action
    {
        let manager = crate::container::ContainerManager::new(config.container_stop_timeout)?;
        return b1::retirement::apply(dirs, config, &manager, &db, unit_id, review).await;
    }
    let db = parking_lot::Mutex::new(db);
    let (host, port) = crate::server_detect::resolve_server_addr(config, dirs);
    let spt = crate::spt::server::SptClient::new(&host, port)?;
    let manager = crate::container::ContainerManager::new(config.container_stop_timeout)?;
    let ctx = b1::Context {
        dirs,
        manager: &manager,
        db: &db,
        spt: &spt,
        config,
    };
    ctx.headless()?;
    match action {
        HeadlessAction::Prepare { client, .. }
        | HeadlessAction::ReconcileExclusions { client, .. } => {
            if check {
                let report = b1::switch::diagnose(ctx, *client).await?;
                println!("{}", serde_json::to_string_pretty(&report)?);
                if report["ready"] != true {
                    bail!("headless view not ready; see diagnostic report");
                }
            } else {
                let selected = b1::switch::prepare(ctx, *client).await?;
                println!(
                    "Prepared client {client} at revision {} on generation {:.12}",
                    selected.revision, selected.id
                );
            }
        }
        HeadlessAction::ResumeBootstrap {
            client,
            attempt,
            created_id,
        } => {
            if let Some(id) = created_id {
                b1::bootstrap::resume_with_created_id(ctx, *client, attempt, Some(id)).await?
            } else {
                b1::bootstrap::resume(ctx, *client, attempt).await?
            }
        }
        _ => bail!("invalid generation command"),
    }
    Ok(())
}

async fn cmd_prepare(
    dirs: &crate::dirs::QumaDirs,
    config_path: Option<&std::path::Path>,
    client: u32,
    check: bool,
    full: bool,
) -> Result<()> {
    use crate::headless::{
        exclusions::{lifecycle, runtime, PolicySnapshot, PreparationGuard},
        provisioning::VerificationMode,
    };
    let mode = if full {
        VerificationMode::Full
    } else {
        VerificationMode::Cached
    };
    let guard = if check {
        None
    } else {
        let transition = crate::server_transition::acquire(dirs).await?;
        let policy = lifecycle::acquire(dirs, client)?;
        Some(PreparationGuard::from_held(
            dirs, client, transition, policy,
        )?)
    };
    let path = crate::config::Config::resolve_path(config_path, Some(&dirs.root));
    let config = crate::config::Config::load_read_only_with_env(&path)?;
    let (host, port) = crate::server_detect::resolve_server_addr(&config, dirs);
    let spt = crate::spt::server::SptClient::new(&host, port)?;
    let db = crate::db::Database::open_read_only(&dirs.db_path())?;
    let manager = crate::container::ContainerManager::new(30)?;
    if check && full {
        use crate::headless::provisioning::{inventory::Source, PublicationDiagnosis};
        let schema_version: i32 = db
            .conn()
            .pragma_query_value(None, "user_version", |row| row.get(0))?;
        if schema_version < 26 {
            let diagnosis = PublicationDiagnosis {
                unavailable: vec!["headless publication requires database migration 026; read-only check did not migrate".into()],
                ..Default::default()
            };
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({ "publication": diagnosis }))?
            );
            bail!("headless publication unavailable; see diagnostic report");
        }
        let db = parking_lot::Mutex::new(db);
        let source = Source {
            dirs,
            db: &db,
            spt: &spt,
            server_container: config.server_container.as_deref(),
            manager: &manager,
            #[cfg(test)]
            observation_counter: None,
        };
        let result = runtime::check_publication_client(&source, client).await;
        let report = match result {
            Ok(report) => report,
            Err(error) => {
                let diagnosis = PublicationDiagnosis {
                    unavailable: vec![error.to_string()],
                    ..Default::default()
                };
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "publication": diagnosis,
                    }))?
                );
                return Err(error);
            }
        };
        println!("{}", serde_json::to_string_pretty(&report)?);
        if !report.publication.as_ref().is_some_and(|p| p.complete) {
            bail!("headless publication unavailable or incomplete; see diagnostic report");
        }
        return Ok(());
    }
    let policy = PolicySnapshot::load(&db)?;
    if let Some(guard) = guard {
        runtime::prepare_stopped_client_with_mode(
            &manager, dirs, &spt, policy, client, guard, mode,
        )
        .await?;
        println!("Private preparation completed for client {client}");
    } else {
        let report =
            runtime::check_preparation_client(&manager, dirs, &spt, policy, client, mode).await?;
        println!("{}", serde_json::to_string_pretty(&report)?);
    }
    Ok(())
}

async fn cmd_verify_publication(
    dirs: &crate::dirs::QumaDirs,
    _config_path: Option<&std::path::Path>,
    write_id: &str,
) -> Result<()> {
    crate::headless::publication::validate_write_id(write_id)?;
    let db_path = dirs.db_path();
    anyhow::ensure!(
        db_path.is_file(),
        "Quartermaster database does not exist; verify-publication never creates it"
    );
    let db = crate::db::Database::open_existing_without_migration(&db_path)?;
    let initial = db.headless_publication().context(
        "headless publication requires database migration 026; diagnostics do not migrate",
    )?;
    anyhow::ensure!(
        initial.active.as_deref() == Some(write_id) && db.publication_intent(write_id)?.is_some(),
        "publication write ID is not the active unresolved write"
    );
    anyhow::ensure!(
        db.list_pending_updates()?.is_empty(),
        "pending filesystem recovery must be resolved before publication verification"
    );
    let transition = crate::server_transition::acquire(dirs).await?;
    let state = db.headless_publication()?;
    anyhow::ensure!(
        state == initial,
        "publication state changed while acquiring transition authority"
    );
    anyhow::ensure!(
        db.list_pending_updates()?.is_empty(),
        "pending filesystem recovery must be resolved before publication verification"
    );
    let db = std::sync::Arc::new(parking_lot::Mutex::new(db));
    let stamp = crate::headless::publication::verify_publication(dirs, &db, &transition, write_id)?;
    println!("publication sealed at revision {}", stamp.revision);
    Ok(())
}

async fn cmd_reconcile_exclusions(
    dirs: &crate::dirs::QumaDirs,
    client: u32,
    check: bool,
) -> Result<()> {
    use crate::headless::exclusions::{
        runtime, PolicyOperationGuard, PolicySnapshot, PreparationGuard,
    };
    use std::sync::Arc;
    if client == 0 {
        bail!("headless client indices start at 1");
    }
    let transition = if check {
        None
    } else {
        Some(crate::server_transition::acquire(dirs).await?)
    };
    let owned = dirs.clone();
    let (policy, guard) = tokio::task::spawn_blocking(move || -> Result<_> {
        let guard = match transition {
            None => None,
            Some(transition) => {
                let policy = Arc::new(PolicyOperationGuard::acquire(&owned, client)?);
                Some(PreparationGuard::from_held(
                    &owned, client, transition, policy,
                )?)
            }
        };
        let db = crate::db::Database::open_read_only(&owned.db_path())?;
        let policy = PolicySnapshot::load(&db)?;
        Ok((policy, guard))
    })
    .await??;
    // No config/API token/profile/Forge construction is needed for inspection.
    let manager = crate::container::ContainerManager::new(30)?;
    let report = if let Some(guard) = guard {
        runtime::reconcile_stopped_exclusions(&manager, dirs, policy, client, guard).await?
    } else {
        runtime::check_stopped_client(&manager, dirs, policy, client).await?
    };
    println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(())
}

async fn cmd_status(api: &HeadlessApiClient, client: Option<u32>) -> Result<()> {
    let resp = api.get("/quma/api/headless/status").await?;
    #[derive(Deserialize)]
    struct Row {
        #[serde(flatten)]
        client: ClientState,
        #[serde(default)]
        sync: Option<crate::headless::b1::status::SyncStatus>,
    }
    let rows: Vec<Row> = resp.json().await?;
    let states: Vec<_> = rows.iter().map(|r| &r.client).collect();
    let sync = |index| {
        rows.iter()
            .find(|r| r.client.index == index)
            .and_then(|r| r.sync.as_ref())
            .map(|s| {
                format!(
                    "{} selected={} desired={} revision={}/{} pins={} retry={} {}",
                    s.state,
                    s.generation.as_deref().unwrap_or("-"),
                    s.desired_generation.as_deref().unwrap_or("-"),
                    s.applied_revision
                        .map_or_else(|| "-".into(), |v| v.to_string()),
                    s.source_revision
                        .map_or_else(|| "-".into(), |v| v.to_string()),
                    s.pin_reasons.join(","),
                    s.retry_secs.map_or_else(|| "-".into(), |v| format!("{v}s")),
                    match (s.fika_update_staged, &s.reason) {
                        (Some(true), Some(reason)) => format!("{reason} fika_update_staged"),
                        (Some(true), None) => "fika_update_staged".to_owned(),
                        _ => s.reason.clone().unwrap_or_default(),
                    }
                )
            })
            .unwrap_or_default()
    };

    match client {
        None => {
            // Table of all clients
            println!(
                "{:<8} {:<20} {:<20} {:<15} {:<10} SYNC",
                "CLIENT", "CONTAINER", "STATUS", "HEALTH", "FIKA STATE"
            );
            println!("{}", "-".repeat(80));

            for cs in &states {
                let container_status_str = match cs.container_status {
                    ContainerStatus::Running => "running",
                    ContainerStatus::Stopped => "stopped",
                    ContainerStatus::Unknown => "unknown",
                };
                let health_str = match cs.health {
                    ClientHealth::Healthy => "healthy",
                    ClientHealth::Degraded => "degraded",
                    ClientHealth::Down => "down",
                    ClientHealth::GivenUp => "given up",
                };
                let fika_str = match &cs.fika_status {
                    Some(EHeadlessStatus::Ready) => "Ready".to_string(),
                    Some(EHeadlessStatus::InRaid) => "In Raid".to_string(),
                    Some(EHeadlessStatus::Unknown(v)) => format!("Unknown({})", v),
                    None => "no data".to_string(),
                };
                println!(
                    "{:<8} {:<20} {:<20} {:<15} {:<10} {}",
                    cs.index,
                    cs.container_name,
                    container_status_str,
                    health_str,
                    fika_str,
                    sync(cs.index)
                );
            }
        }
        Some(index) => {
            // Detailed single client view
            let cs = states
                .iter()
                .find(|s| s.index == index)
                .ok_or_else(|| anyhow::anyhow!("Client {} not found", index))?;

            println!("Client {}", cs.index);
            println!("  Sync: {}", sync(cs.index));
            println!("  Container: {}", cs.container_name);
            println!(
                "  Status: {}",
                match cs.container_status {
                    ContainerStatus::Running => "running",
                    ContainerStatus::Stopped => "stopped",
                    ContainerStatus::Unknown => "unknown",
                }
            );
            println!(
                "  Health: {}",
                match cs.health {
                    ClientHealth::Healthy => "healthy",
                    ClientHealth::Degraded => "degraded",
                    ClientHealth::Down => "down",
                    ClientHealth::GivenUp => "given up",
                }
            );
            println!("  Restart count: {}", cs.restart_count);
            if let Some(ref last) = cs.last_restart {
                println!("  Last restart: {}", last);
            }
            if let Some(ref fika) = cs.fika_status {
                let status_str = match fika {
                    EHeadlessStatus::Ready => "Ready".to_string(),
                    EHeadlessStatus::InRaid => "In Raid".to_string(),
                    EHeadlessStatus::Unknown(v) => format!("Unknown({})", v),
                };
                println!("  Fika status: {}", status_str);
            }
            if !cs.players.is_empty() {
                println!("  Players: {}", cs.players.join(", "));
            }
            if let Some(cpu) = cs.cpu_percent {
                println!("  CPU: {:.1}%", cpu);
            }
            if let Some(mem) = cs.memory_mb {
                println!("  Memory: {:.1} MB", mem);
            }
        }
    }

    Ok(())
}

async fn cmd_scale(api: &HeadlessApiClient, count: u32) -> Result<()> {
    let body = ScaleRequest {
        count,
        force: false,
    };

    match api.post("/quma/api/headless/scale", Some(&body)).await {
        Ok(resp) => {
            let op: OperationIdResponse = resp.json().await?;
            api.poll_operation(op.operation_id).await?;
            println!("Successfully scaled to {} client(s).", count);
            Ok(())
        }
        Err(e) => {
            if e.downcast_ref::<ClientInRaidError>().is_some() {
                let msg = e.to_string();
                if confirm(&format!("{} Scale down anyway?", msg))? {
                    let force_body = ScaleRequest { count, force: true };
                    let resp = api
                        .post("/quma/api/headless/scale", Some(&force_body))
                        .await?;
                    let op: OperationIdResponse = resp.json().await?;
                    api.poll_operation(op.operation_id).await?;
                    println!("Successfully scaled to {} client(s).", count);
                    return Ok(());
                } else {
                    println!("Scale operation cancelled.");
                    return Ok(());
                }
            }
            Err(e)
        }
    }
}

async fn cmd_create(api: &HeadlessApiClient) -> Result<()> {
    let resp = api.post("/quma/api/headless/create", None::<&()>).await?;
    let op: OperationIdResponse = resp.json().await?;
    api.poll_operation(op.operation_id).await?;
    println!("Client created successfully.");
    Ok(())
}

async fn cmd_delete(api: &HeadlessApiClient, client: u32, force: bool) -> Result<()> {
    let body = DeleteRequest { force };
    match api
        .post(
            &format!("/quma/api/headless/{}/delete", client),
            Some(&body),
        )
        .await
    {
        Ok(resp) => {
            let op: OperationIdResponse = resp.json().await?;
            api.poll_operation(op.operation_id).await?;
            println!("Client {} deleted successfully.", client);
            Ok(())
        }
        Err(e) => {
            if e.downcast_ref::<ClientInRaidError>().is_some() && !force {
                let msg = e.to_string();
                if confirm(&format!("{} Delete anyway?", msg))? {
                    let force_body = DeleteRequest { force: true };
                    let resp = api
                        .post(
                            &format!("/quma/api/headless/{}/delete", client),
                            Some(&force_body),
                        )
                        .await?;
                    let op: OperationIdResponse = resp.json().await?;
                    api.poll_operation(op.operation_id).await?;
                    println!("Client {} deleted successfully.", client);
                    return Ok(());
                } else {
                    println!("Delete operation cancelled.");
                    return Ok(());
                }
            }
            Err(e)
        }
    }
}

async fn cmd_stop(api: &HeadlessApiClient, client: u32) -> Result<()> {
    api.post(&format!("/quma/api/headless/{}/stop", client), None::<&()>)
        .await?;
    println!("Client {} stopped successfully.", client);
    Ok(())
}

async fn cmd_start(api: &HeadlessApiClient, client: u32) -> Result<()> {
    api.post(&format!("/quma/api/headless/{}/start", client), None::<&()>)
        .await?;
    println!("Client {} started successfully.", client);
    Ok(())
}

async fn cmd_restart(api: &HeadlessApiClient, client: u32) -> Result<()> {
    api.post(
        &format!("/quma/api/headless/{}/restart", client),
        None::<&()>,
    )
    .await?;
    println!("Client {} restarted successfully.", client);
    Ok(())
}

async fn cmd_graceful_restart(api: &HeadlessApiClient, client: u32) -> Result<()> {
    println!("Sending graceful shutdown to client {}...", client);
    let resp = api
        .post(
            &format!("/quma/api/headless/{}/graceful-restart", client),
            None::<&()>,
        )
        .await?;
    let result: GracefulRestartResponse = resp.json().await?;

    match result.result.as_str() {
        "exited" => {
            println!("Client {} shut down gracefully.", client);
            Ok(())
        }
        "timeout" => bail!(
            "Client {} did not shut down within 30s. Use force restart if needed.",
            client
        ),
        _ => bail!("Unexpected result: {}", result.result),
    }
}

async fn cmd_rename(api: &HeadlessApiClient, client: u32, name: &str) -> Result<()> {
    let body = RenameRequest {
        name: name.to_string(),
    };
    api.post(
        &format!("/quma/api/headless/{}/rename", client),
        Some(&body),
    )
    .await?;
    if name.is_empty() {
        println!("Cleared alias for client {}.", client);
    } else {
        println!("Renamed client {} to \"{}\".", client, name);
    }
    println!("Restart the SPT server for the in-game name to take effect.");
    Ok(())
}

async fn cmd_logs(api: &HeadlessApiClient, client: u32, follow: bool) -> Result<()> {
    let tail = 100;
    let url = format!(
        "{}/quma/api/headless/{}/logs?tail={}&follow={}",
        api.base_url, client, tail, follow
    );

    let resp = api
        .client
        .get(&url)
        .header("X-Quma-Token", &api.token)
        .send()
        .await?;

    if !resp.status().is_success() {
        let body: ErrorResponse = resp.json().await?;
        bail!("{}", body.message);
    }

    println!("Streaming logs for client {}...", client);

    let mut stream = resp.bytes_stream();
    let mut buffer = String::new();
    while let Some(chunk) = stream.next().await {
        let bytes = chunk?;
        buffer.push_str(&String::from_utf8_lossy(&bytes));
        while let Some(idx) = buffer.find("\n\n") {
            let event = buffer[..idx].to_string();
            buffer.drain(..idx + 2);
            for line in event.lines() {
                if let Some(data) = line.strip_prefix("data: ") {
                    println!("{}", data);
                }
            }
        }
    }

    Ok(())
}

async fn cmd_rebuild(api: &HeadlessApiClient) -> Result<()> {
    let body = RebuildRequest { force: false };
    match api.post("/quma/api/headless/rebuild", Some(&body)).await {
        Ok(resp) => {
            let op: OperationIdResponse = resp.json().await?;
            api.poll_operation(op.operation_id).await?;
            println!("Rebuild completed successfully.");
            Ok(())
        }
        Err(e) => {
            if e.downcast_ref::<ClientInRaidError>().is_some() {
                let msg = e.to_string();
                if confirm(&format!("{} Rebuild anyway?", msg))? {
                    let force_body = RebuildRequest { force: true };
                    let resp = api
                        .post("/quma/api/headless/rebuild", Some(&force_body))
                        .await?;
                    let op: OperationIdResponse = resp.json().await?;
                    api.poll_operation(op.operation_id).await?;
                    println!("Rebuild completed successfully.");
                    return Ok(());
                } else {
                    println!("Rebuild cancelled.");
                    return Ok(());
                }
            }
            Err(e)
        }
    }
}
