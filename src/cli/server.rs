use crate::server_transition::TransitionGuard;
use anyhow::{bail, Result};
use std::sync::Arc;

use crate::container::{ContainerManager, SPT_SERVER_IMAGE};
use crate::spt::server::SptClient;

use super::common::CliContext;
use super::ServerAction;

pub async fn run(action: &ServerAction, ctx: &CliContext) -> Result<()> {
    match action {
        ServerAction::Start { timeout } => start(ctx, *timeout).await,
        ServerAction::Stop => stop(ctx).await,
        ServerAction::Restart { drain, skip_queue } => restart(ctx, *drain, *skip_queue).await,
        ServerAction::Logs { follow } => logs(ctx, *follow).await,
        ServerAction::Recreate { pull } => recreate(ctx, *pull).await,
    }
}

async fn start(ctx: &CliContext, timeout_secs: u64) -> Result<()> {
    let (mgr, container) = require_container(ctx)?;
    if crate::headless::b1::enabled(&ctx.config) {
        crate::headless::b1::release::discover_for_start(&ctx.dirs, &ctx.forge).await;
    }
    let guard = crate::server_transition::acquire(&ctx.dirs).await?;
    let _prepared = crate::server_transition::prepare_update(
        guard.clone(),
        &ctx.config,
        &ctx.dirs,
        Some(mgr),
        None,
    )
    .await?;

    if ctx.config.auto_drain_on_lifecycle {
        drain_if_pending(ctx, guard.clone()).await?;
    }
    crate::server_transition::recover_and_require_clean(&_prepared, &ctx.db, &ctx.dirs)?;

    if crate::headless::b1::enabled(&ctx.config) {
        crate::headless::b1::release::activate_release(&ctx.dirs, &ctx.db, &_prepared)?;
    }
    println!("Starting SPT server container...");
    crate::server_transition::start_prepared(_prepared, &ctx.dirs, mgr, container).await?;

    wait_for_ping(ctx, timeout_secs).await
}

async fn stop(ctx: &CliContext) -> Result<()> {
    let (mgr, container) = require_container(ctx)?;
    let guard = crate::server_transition::acquire_for_stop(&ctx.dirs).await?;

    println!("Stopping SPT server container...");
    mgr.stop(container).await?;
    println!("Server stopped.");
    if crate::server_transition::restore_recovery_pending(&ctx.dirs) {
        println!("Restore recovery still required; skipped preparation and queue drain.");
        return Ok(());
    }

    let _prepared = crate::server_transition::prepare_update(
        guard.clone(),
        &ctx.config,
        &ctx.dirs,
        Some(mgr),
        None,
    )
    .await?;

    if ctx.config.auto_drain_on_lifecycle {
        drain_if_pending(ctx, guard.clone()).await?;
    }

    Ok(())
}

async fn restart(ctx: &CliContext, force_drain: bool, skip_queue: bool) -> Result<()> {
    let (mgr, container) = require_container(ctx)?;
    crate::server_transition::preflight_clean_publication(&ctx.db)?;
    if crate::headless::b1::enabled(&ctx.config) {
        crate::headless::b1::release::discover_for_start(&ctx.dirs, &ctx.forge).await;
    }
    let guard = crate::server_transition::acquire(&ctx.dirs).await?;

    println!("Stopping SPT server container...");
    mgr.stop(container).await?;
    println!("Server stopped.");

    let _prepared = crate::server_transition::prepare_update(
        guard.clone(),
        &ctx.config,
        &ctx.dirs,
        Some(mgr),
        None,
    )
    .await?;

    let should_drain = if skip_queue {
        false
    } else if force_drain {
        true
    } else {
        ctx.config.auto_drain_on_lifecycle
    };

    if should_drain {
        drain_if_pending(ctx, guard.clone()).await?;
    }
    crate::server_transition::recover_and_require_clean(&_prepared, &ctx.db, &ctx.dirs)?;

    if crate::headless::b1::enabled(&ctx.config) {
        crate::headless::b1::release::activate_release(&ctx.dirs, &ctx.db, &_prepared)?;
    }
    println!("Starting SPT server container...");
    crate::server_transition::start_prepared(_prepared, &ctx.dirs, mgr, container).await?;

    wait_for_ping(ctx, 60).await
}

async fn logs(ctx: &CliContext, follow: bool) -> Result<()> {
    let (mgr, container) = require_container(ctx)?;
    use futures_util::StreamExt;
    let mut stream = mgr.log_stream(container, 100, follow);
    while let Some(log) = stream.next().await {
        match log? {
            bollard::container::LogOutput::StdOut { message } => {
                print!("{}", String::from_utf8_lossy(&message));
            }
            bollard::container::LogOutput::StdErr { message } => {
                eprint!("{}", String::from_utf8_lossy(&message));
            }
            _ => {}
        }
    }
    Ok(())
}

async fn wait_for_ping(ctx: &CliContext, timeout_secs: u64) -> Result<()> {
    let (host, port) = crate::server_detect::resolve_server_addr(&ctx.config, &ctx.dirs);
    let spt_client = SptClient::new(&host, port)?;

    println!("Waiting for server to respond (timeout: {timeout_secs}s)...");
    let start_time = std::time::Instant::now();
    let timeout = std::time::Duration::from_secs(timeout_secs);

    loop {
        if start_time.elapsed() > timeout {
            bail!(
                "Server did not respond within {timeout_secs}s — check `quma server logs` for errors"
            );
        }

        let ping = spt_client.ping().await?;
        if ping.ok {
            println!("Server is ready (responded in {}ms).", ping.latency_ms);
            return Ok(());
        }

        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    }
}

fn require_container(ctx: &CliContext) -> Result<(&ContainerManager, &str)> {
    match (&ctx.config.server_container, &ctx.container_mgr) {
        (None, _) => bail!(
            "no server_container configured.\n\
             Set server_container in quartermaster.toml or run `quma setup`"
        ),
        (Some(_), None) => bail!(
            "failed to connect to Podman socket.\n\
             Ensure podman.socket is enabled:\n  \
             systemctl --user enable --now podman.socket"
        ),
        (Some(name), Some(mgr)) => Ok((mgr, name.as_str())),
    }
}

async fn recreate(ctx: &CliContext, pull: bool) -> Result<()> {
    let (mgr, container) = require_container(ctx)?;
    let container_name = container.to_string();
    crate::server_transition::preflight_clean_publication(&ctx.db)?;
    let guard = crate::server_transition::acquire(&ctx.dirs).await?;

    match mgr.stop(&container_name).await {
        Ok(()) => println!("Stopped container '{container_name}'."),
        Err(_) => println!("Container '{container_name}' not running (skipping stop)."),
    }
    match mgr.remove_container(&container_name).await {
        Ok(()) => println!("Removed container '{container_name}'."),
        Err(_) => println!("Container '{container_name}' not found (skipping remove)."),
    }

    if pull {
        println!("Pulling {SPT_SERVER_IMAGE}...");
        mgr.pull_image(SPT_SERVER_IMAGE).await?;
    }

    let opts = super::setup::create_container_opts(&ctx.dirs, &container_name);
    mgr.create_container(opts).await?;

    // Creation does not start the replacement. Prove it is stopped and remove
    // any leftover runtime mount before touching queued files under this owner.
    let _prepared = crate::server_transition::prepare_update(
        guard.clone(),
        &ctx.config,
        &ctx.dirs,
        Some(mgr),
        None,
    )
    .await?;
    crate::server_transition::recover_and_require_clean(&_prepared, &ctx.db, &ctx.dirs)?;
    if ctx.config.auto_drain_on_lifecycle {
        drain_if_pending(ctx, guard.clone()).await?;
    }

    println!("Container '{container_name}' recreated.");
    println!("Run `quma server start` to start it.");

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::sync::atomic::{AtomicBool, Ordering};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    // Draining before creation fails running/missing recreation; skipping stopped
    // preparation would consume the archive on a failed authoritative inspection.
    async fn recreation_case(initial: &str, create_fails: bool, preparation_fails: bool) {
        let http = MockServer::start().await;
        let created = Arc::new(AtomicBool::new(false));
        let created_response = created.clone();
        Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path_regex(r"/containers/create$"))
            .respond_with(move |_: &wiremock::Request| {
                if create_fails {
                    ResponseTemplate::new(500)
                        .set_body_json(serde_json::json!({"message":"create failed"}))
                } else {
                    created_response.store(true, Ordering::SeqCst);
                    ResponseTemplate::new(201)
                        .set_body_json(serde_json::json!({"Id":"replacement","Warnings":[]}))
                }
            })
            .mount(&http)
            .await;
        let exists = created.clone();
        let initially_missing = initial == "missing";
        let initial = initial.to_string();
        Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path_regex(r"/containers/test/json$"))
            .respond_with(move |_: &wiremock::Request| {
                if exists.load(Ordering::SeqCst) {
                    if preparation_fails {
                        ResponseTemplate::new(500)
                            .set_body_json(serde_json::json!({"message":"inspection failed"}))
                    } else {
                        ResponseTemplate::new(200).set_body_json(
                            serde_json::json!({"State":{"Status":"created","Running":false}}),
                        )
                    }
                } else if initial == "missing" {
                    ResponseTemplate::new(404)
                        .set_body_json(serde_json::json!({"message":"missing"}))
                } else {
                    ResponseTemplate::new(200).set_body_json(
                        serde_json::json!({"State":{"Status":"running","Running":true}}),
                    )
                }
            })
            .mount(&http)
            .await;
        Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path_regex(r"/containers/test/stop$"))
            .respond_with(if initially_missing {
                ResponseTemplate::new(404).set_body_json(serde_json::json!({"message":"missing"}))
            } else {
                ResponseTemplate::new(204)
            })
            .mount(&http)
            .await;
        Mock::given(wiremock::matchers::method("DELETE"))
            .and(wiremock::matchers::path_regex(r"/containers/test$"))
            .respond_with(if initially_missing {
                ResponseTemplate::new(404).set_body_json(serde_json::json!({"message":"missing"}))
            } else {
                ResponseTemplate::new(204)
            })
            .mount(&http)
            .await;
        let root = tempfile::tempdir().unwrap();
        let dirs = crate::dirs::QumaDirs::from_root(root.path().into());
        std::fs::create_dir_all(dirs.spt_server.join("SPT")).unwrap();
        let archive = root.path().join("queued.zip");
        let mut zip = zip::ZipWriter::new(std::fs::File::create(&archive).unwrap());
        zip.start_file(
            "SPT/user/mods/Queued/package.json",
            zip::write::SimpleFileOptions::default(),
        )
        .unwrap();
        zip.write_all(b"queued bytes").unwrap();
        zip.finish().unwrap();
        let queued_bytes = std::fs::read(&archive).unwrap();
        let db = crate::db::Database::open(&dirs.db_path()).unwrap();
        let ctx = CliContext {
            spt_info: crate::spt::detect::SptInfo {
                root: dirs.spt_server.clone(),
                spt_version: "4.0.13".into(),
                tarkov_version: "test".into(),
            },
            dirs,
            config: crate::config::Config {
                server_container: Some("test".into()),
                auto_drain_on_lifecycle: true,
                ..Default::default()
            },
            db,
            forge: crate::forge::client::ForgeClient::new().unwrap(),
            container_mgr: Some(crate::container::tests::manager(&http.uri())),
        };
        ctx.db
            .insert_pending_op(&crate::db::users::InsertPendingOp {
                origin: "cli",
                review_policy: crate::db::queue_review::ReviewPolicy::CliAutomatic,
                action: crate::db::users::QueueAction::Install,
                forge_mod_id: Some(9001),
                forge_version_id: Some(1),
                mod_name: "Queued",
                metadata: Some(r#"{"version":"1.0.0"}"#),
                queued_by: None,
                item_type: "mod",
                forge_addon_id: None,
                archive_path: archive.to_str(),
                source: "forge",
                source_url: None,
            })
            .unwrap();
        let result = recreate(&ctx, false).await;
        if create_fails || preparation_fails {
            assert!(result.is_err());
            assert_eq!(ctx.db.list_pending_ops().unwrap().len(), 1);
            assert_eq!(std::fs::read(&archive).unwrap(), queued_bytes);
            assert!(ctx.db.list_mods().unwrap().is_empty());
            assert!(!ctx
                .dirs
                .mod_overlay()
                .join("SPT/user/mods/Queued/package.json")
                .exists());
        } else {
            result.unwrap();
            assert!(created.load(Ordering::SeqCst));
            assert!(ctx.db.list_pending_ops().unwrap().is_empty());
            // Reviewed execution consumes private snapshots, never unlinks a mutable
            // producer pathname. The ownership-aware queue sweep handles originals.
            assert_eq!(std::fs::read(&archive).unwrap(), queued_bytes);
            assert_eq!(
                std::fs::read(
                    ctx.dirs
                        .mod_overlay()
                        .join("SPT/user/mods/Queued/package.json")
                )
                .unwrap(),
                b"queued bytes"
            );
            assert!(ctx.db.get_mod_by_forge_id(9001).unwrap().is_some());
        }
        let requests = http.received_requests().await.unwrap();
        assert!(!requests.iter().any(|r| r.url.path().ends_with("/start")));
        if create_fails || preparation_fails {
            assert!(
                requests
                    .iter()
                    .any(|r| r.url.path().ends_with("/containers/create")),
                "failure must be reached after replacement attempt"
            );
        }
    }

    #[tokio::test]
    async fn recreate_running_drains_after_replacement() {
        recreation_case("running", false, false).await;
    }
    #[tokio::test]
    async fn recreate_missing_drains_after_replacement() {
        recreation_case("missing", false, false).await;
    }
    #[tokio::test]
    async fn recreate_creation_failure_preserves_queue() {
        recreation_case("running", true, false).await;
    }
    #[tokio::test]
    async fn recreate_preparation_failure_preserves_queue() {
        recreation_case("missing", false, true).await;
    }
}

async fn drain_if_pending(ctx: &CliContext, guard: Arc<TransitionGuard>) -> Result<()> {
    let pending = ctx.db.list_pending_ops()?;
    if pending.is_empty() {
        return Ok(());
    }
    println!("\nDraining {} pending operation(s)...", pending.len());
    crate::cli::apply::drain_automatic_under_transition(ctx, guard).await?;
    Ok(())
}
