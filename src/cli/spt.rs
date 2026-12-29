use anyhow::{Context, Result};
use clap::Subcommand;

use crate::server_transition::require_no_restore_recovery;
use crate::spt::detect::read_spt_version;
use crate::spt::releases;

use super::common::CliContext;
mod update;

#[derive(Subcommand)]
pub enum SptAction {
    /// Show installed SPT server version
    Version,
    /// Check for SPT server updates
    Check,
    /// Update the SPT server to the latest version
    Update {
        /// Skip confirmation prompt
        #[arg(long, short)]
        yes: bool,
    },
}

pub async fn run(action: &SptAction, ctx: &CliContext) -> Result<()> {
    match action {
        SptAction::Version => version(ctx),
        SptAction::Check => check(ctx).await,
        SptAction::Update { yes } => update(ctx, *yes, releases::get_latest_release()).await,
    }
}

fn version(ctx: &CliContext) -> Result<()> {
    println!(
        "SPT {} (EFT {})",
        ctx.spt_info.spt_version, ctx.spt_info.tarkov_version
    );
    Ok(())
}

async fn check(ctx: &CliContext) -> Result<()> {
    let installed = &ctx.spt_info.spt_version;
    println!("Installed: SPT {installed}");
    println!("Checking for updates...");

    let latest = releases::get_latest_release().await?;
    if latest.version == *installed {
        println!("Already up to date.");
    } else {
        println!(
            "Update available: SPT {} → {} (EFT {})",
            installed, latest.version, latest.eft_version
        );
        println!("Run `quma spt update` to install.");
    }
    Ok(())
}

async fn update(
    ctx: &CliContext,
    skip_confirm: bool,
    latest_release: impl std::future::Future<Output = Result<releases::SptRelease>>,
) -> Result<()> {
    // A Restore hold must refuse before consulting the release provider or modifying the installation.
    require_no_restore_recovery(&ctx.dirs)?;
    let installed = read_spt_version(&ctx.dirs.spt_server)?;
    let latest = latest_release.await?;

    if latest.version == installed.spt_version {
        println!(
            "SPT {} is already the latest version.",
            installed.spt_version
        );
        return Ok(());
    }
    println!(
        "Update available: SPT {} → {} (EFT {})",
        installed.spt_version, latest.version, latest.eft_version
    );
    if !skip_confirm && !super::common::confirm("Proceed with update?")? {
        println!("Update cancelled.");
        return Ok(());
    }

    println!(
        "Downloading SPT {} (EFT {})...",
        latest.version, latest.eft_version
    );
    let last_log = std::sync::Mutex::new(std::time::Instant::now());
    let downloaded = releases::download_release(&latest, |downloaded, total| {
        let mut last = last_log.lock().expect("progress mutex poisoned");
        if last.elapsed().as_secs() >= 5 {
            let dl_mb = downloaded as f64 / 1_048_576.0;
            if let Some(total) = total {
                let total_mb = total as f64 / 1_048_576.0;
                println!(
                    "  {dl_mb:.1} / {total_mb:.1} MB ({:.0}%)",
                    dl_mb / total_mb * 100.0
                );
            } else {
                println!("  {dl_mb:.1} MB downloaded");
            }
            *last = std::time::Instant::now();
        }
    })
    .await?;
    downloaded.ensure_compatible(&ctx.dirs.spt_server)?;
    let original_layout = crate::spt::layout::detect_layout(&ctx.dirs.spt_server)?;
    apply_downloaded_update(ctx, &installed, original_layout, &latest, &downloaded).await
}

async fn apply_downloaded_update(
    ctx: &CliContext,
    installed: &crate::spt::detect::SptInfo,
    original_layout: crate::spt::layout::RuntimeLayout,
    latest: &releases::SptRelease,
    downloaded: &releases::DownloadedRelease,
) -> Result<()> {
    let staged = update::stage_release(&ctx.dirs, latest, downloaded)?;
    if crate::headless::b1::enabled(&ctx.config) {
        crate::headless::b1::release::discover_for_start(&ctx.dirs, &ctx.forge).await;
    }
    let transition = crate::server_transition::acquire(&ctx.dirs).await?;
    transition.validate(&ctx.dirs)?;
    let current = read_spt_version(&ctx.dirs.spt_server)?;
    anyhow::ensure!(
        current.spt_version == installed.spt_version
            && current.tarkov_version == installed.tarkov_version,
        "installed SPT/EFT identity changed during release download; refusing stale update"
    );
    anyhow::ensure!(
        crate::spt::layout::detect_layout(&ctx.dirs.spt_server)? == original_layout,
        "installed SPT runtime layout changed during release download; refusing stale update"
    );
    anyhow::ensure!(
        ctx.db.headless_publication()?.active.is_none(),
        "source publication is dirty; refusing SPT update"
    );
    update::validate_staged_release(&ctx.dirs, &ctx.db, &staged)?;

    // Inspection errors, incomplete ownership evidence, and failed ping are not proof of stopped.
    let (was_running, server_id) = match (&ctx.container_mgr, &ctx.config.server_container) {
        (Some(mgr), Some(container)) => {
            let info = mgr
                .docker()
                .inspect_container(
                    container,
                    None::<bollard::query_parameters::InspectContainerOptions>,
                )
                .await
                .context("cannot inspect managed server before SPT update")?;
            let server_id = update::verify_managed_server(&info, &ctx.dirs)?;
            let state = info.state.context("managed server state is unknown")?;
            let status = state
                .status
                .as_ref()
                .map(|status| format!("{status:?}").to_ascii_lowercase());
            (
                update::classify_managed_state(status.as_deref(), state.running)?,
                Some(server_id),
            )
        }
        (None, Some(_)) => {
            anyhow::bail!("Podman socket unavailable; cannot verify managed server state")
        }
        (_, None) => {
            anyhow::bail!("SPT update requires a configured managed server with verified ownership")
        }
    };
    if was_running {
        if let (Some(mgr), Some(container)) = (&ctx.container_mgr, &ctx.config.server_container) {
            println!("Stopping server...");
            mgr.stop(container).await?;
            println!("Server stopped.");
        }
    }
    let prepared = crate::server_transition::prepare_update(
        transition.clone(),
        &ctx.config,
        &ctx.dirs,
        ctx.container_mgr.as_ref(),
        None,
    )
    .await?;

    if let (Some(mgr), Some(container), Some(expected_id)) = (
        &ctx.container_mgr,
        &ctx.config.server_container,
        server_id.as_deref(),
    ) {
        let info = mgr
            .docker()
            .inspect_container(
                container,
                None::<bollard::query_parameters::InspectContainerOptions>,
            )
            .await
            .context("cannot re-inspect managed server after stop preparation")?;
        anyhow::ensure!(
            update::verify_managed_server(&info, &ctx.dirs)? == expected_id,
            "managed server identity changed during SPT update preparation"
        );
        let state = info.state.context("managed server state is unknown")?;
        let status = state
            .status
            .as_ref()
            .map(|status| format!("{status:?}").to_ascii_lowercase());
        anyhow::ensure!(
            !update::classify_managed_state(status.as_deref(), state.running)?,
            "managed server is not stopped after update preparation"
        );
    }

    // Auto-backup
    println!("Creating backup...");
    match crate::backup::backup_full(&ctx.db, &ctx.dirs, &ctx.config) {
        Ok(backup_id) => println!("Backup created (ID: {backup_id})."),
        Err(e) => {
            if ctx.config.backup.require_backup {
                return Err(e).context("backup failed and require_backup is enabled");
            }
            tracing::warn!(err = %e, "backup failed, continuing anyway");
        }
    }

    prepared.validate(&ctx.dirs)?;
    update::apply_staged_release_under_prepared(&ctx.dirs, &ctx.db, latest, staged, &prepared)
        .await?;

    // Verify new version
    let new_info = read_spt_version(&ctx.dirs.spt_server)?;
    println!(
        "Updated: SPT {} → {} (EFT {})",
        installed.spt_version, new_info.spt_version, new_info.tarkov_version
    );

    // Restart server if it was running
    if was_running {
        if let (Some(ref mgr), Some(ref container)) =
            (&ctx.container_mgr, &ctx.config.server_container)
        {
            if crate::headless::b1::enabled(&ctx.config) {
                crate::headless::b1::release::activate_release(&ctx.dirs, &ctx.db, &prepared)?;
            }
            println!("Restarting server...");
            crate::server_transition::start_prepared(prepared, &ctx.dirs, mgr, container).await?;
            println!("Server started.");
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        config::Config, db::Database, dirs::QumaDirs, forge::client::ForgeClient,
        spt::detect::SptInfo,
    };

    #[tokio::test]
    async fn spt_update_refuses_restore_recovery_before_release_lookup() {
        let root = tempfile::tempdir().unwrap();
        let marker = root
            .path()
            .join(crate::server_transition::RESTORE_RECOVERY_FILE);
        std::fs::write(&marker, "fixture inventory").unwrap();
        let ctx = CliContext {
            dirs: QumaDirs::from_legacy(root.path().into()),
            spt_info: SptInfo {
                root: root.path().into(),
                spt_version: "4.0.0".into(),
                tarkov_version: "1".into(),
            },
            config: Config::default(),
            db: Database::open_in_memory().unwrap(),
            forge: ForgeClient::with_base_url("http://127.0.0.1:1".into()).unwrap(),
            container_mgr: None,
        };
        let provider = async { anyhow::bail!("fixture provider was consulted") };
        let error = update(&ctx, true, provider).await.unwrap_err();
        assert!(error.to_string().contains("Restore recovery required"));
        assert_eq!(std::fs::read(marker).unwrap(), b"fixture inventory");
    }
}
