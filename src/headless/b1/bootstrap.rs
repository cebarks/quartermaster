use super::*;
use anyhow::{bail, ensure, Context as _, Result};
use std::{
    io::Read,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

const CONFIG_PATH: &str = "BepInEx/config/com.fika.core.cfg";
const CONFIG_TIMEOUT: Duration = Duration::from_secs(180);

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub(crate) struct Attempt {
    pub id: String,
    pub phase: String,
}

fn advance(attempt: &mut Attempt, expected: &str, next: &str) -> Result<()> {
    if attempt.phase != expected {
        bail!(
            "bootstrap phase mismatch: expected {expected}, found {}",
            attempt.phase
        );
    }
    attempt.phase = next.to_owned();
    Ok(())
}

pub(crate) async fn wait_for_config(
    ctx: Context<'_>,
    view: &View,
    timeout: Duration,
) -> Result<()> {
    let path = ctx.dirs.headless_runtime(view.index).join(CONFIG_PATH);
    let headless = ctx.headless()?;
    let port = crate::client::converge::client_port(headless.base_udp_port, view.index)?;
    let version = fika_version(ctx)?;
    let deadline = Instant::now() + timeout;
    let mut reason = String::from("generated config is absent");
    while Instant::now() < deadline {
        ensure!(
            binding::inspect(ctx, view).await?,
            "config bootstrap container stopped before generating Fika config"
        );
        if let Some(bytes) = read_config(&path).context("read generated Fika config")? {
            match crate::client::converge::render_b1_fika_config(
                Some(&bytes),
                port,
                headless.force_ip.as_deref(),
                headless.use_upnp,
                version.clone(),
            ) {
                Ok(_) => return Ok(()),
                // Renderer errors contain only owned key names or encoding metadata, never values.
                Err(error) => reason = error.to_string().chars().take(160).collect(),
            }
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    bail!("timed out waiting for Fika config generation: {reason}")
}

#[cfg(test)]
mod readiness_tests {
    #[test]
    fn b1_readiness_production_timeout_is_180_seconds() {
        assert_eq!(super::CONFIG_TIMEOUT.as_secs(), 180);
    }
}

fn finish(ctx: Context<'_>, view: &mut View, attempt: &mut Attempt) -> Result<()> {
    attempt.phase = "complete".into();
    view.bootstrap = None;
    save_view(ctx.dirs, view)
}

fn config_path(ctx: Context<'_>, view: &View) -> PathBuf {
    if view.mount.is_some() {
        ctx.dirs.headless_runtime(view.index).join(CONFIG_PATH)
    } else {
        upper(ctx.dirs, view.index).join(CONFIG_PATH)
    }
}

fn read_config(path: &Path) -> Result<Option<Vec<u8>>> {
    let before = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    ensure!(
        before.is_file() && before.nlink() == 1,
        "Fika config is not a single-link regular file"
    );
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let after = file.metadata()?;
    ensure!(
        after.is_file()
            && after.nlink() == 1
            && (before.dev(), before.ino()) == (after.dev(), after.ino()),
        "Fika config changed while opening"
    );
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(Some(bytes))
}

async fn stop_config_boot(
    ctx: Context<'_>,
    t: &T,
    p: &P,
    view: &mut View,
    attempt: &mut Attempt,
) -> Result<Vec<u8>> {
    let merged_config = ctx.dirs.headless_runtime(view.index).join(CONFIG_PATH);
    read_config(&merged_config)?
        .context("generated config is absent from the mounted client view")?;
    attempt.phase = "config_stop_intent".into();
    view.bootstrap = Some(attempt.clone());
    save_view(ctx.dirs, view)?;
    let id = view
        .binding
        .as_ref()
        .context("bootstrap binding is missing")?
        .id
        .clone();
    ensure!(
        binding::inspect(ctx, view).await?,
        "config boot is no longer running"
    );
    ctx.manager.stop(&id).await?;
    ensure!(
        !binding::inspect(ctx, view).await?,
        "config boot stop is not proven"
    );
    switch::unmount(ctx, t, p, view).await?;
    let bytes = read_config(&config_path(ctx, view))?
        .context("config boot did not persist its private settings")?;
    attempt.phase = "stopped_unmounted".into();
    view.bootstrap = Some(attempt.clone());
    save_view(ctx.dirs, view)?;
    Ok(bytes)
}

fn fika_version(ctx: Context<'_>) -> Result<Option<String>> {
    Ok(ctx
        .db
        .lock()
        .get_mod_by_forge_id(crate::config::FIKA_CLIENT_FORGE_ID)?
        .map(|m| m.version))
}

fn patch_config(
    ctx: Context<'_>,
    view: &mut View,
    attempt: &mut Attempt,
    input: Option<&[u8]>,
) -> Result<()> {
    ensure!(
        view.mount.is_none() && view.start_id.is_none(),
        "cannot patch a mounted or starting client"
    );
    mount::unmounted(ctx.dirs, view.index)?;
    ensure!(
        view.private
            .get("patch_intent")
            .is_none_or(serde_json::Value::is_null),
        "private patch requires recovery"
    );
    attempt.phase = "patch_intent".into();
    view.bootstrap = Some(attempt.clone());
    save_view(ctx.dirs, view)?;
    let port = crate::client::converge::client_port(ctx.headless()?.base_udp_port, view.index)?;
    let output = crate::client::converge::render_b1_fika_config(
        input,
        port,
        ctx.headless()?.force_ip.as_deref(),
        ctx.headless()?.use_upnp,
        fika_version(ctx)?,
    )?;
    private::patch(ctx.dirs, view, std::path::Path::new(CONFIG_PATH), &output)?;
    attempt.phase = "patched".into();
    view.bootstrap = Some(attempt.clone());
    save_view(ctx.dirs, view)
}

pub(crate) async fn create_locked(
    ctx: Context<'_>,
    index: u32,
    opts: crate::container::CreateContainerOpts,
    profile_id: &str,
    t: &T,
    p: &P,
) -> Result<()> {
    create_inner(ctx, index, opts, profile_id, t, p).await?;
    Ok(())
}

async fn create_inner(
    ctx: Context<'_>,
    index: u32,
    mut opts: crate::container::CreateContainerOpts,
    profile_id: &str,
    t: &T,
    p: &P,
) -> Result<bool> {
    t.validate(ctx.dirs)?;
    p.validate(ctx.dirs, index)?;
    if read_view(ctx.dirs, index)?.is_some() {
        bail!("B1 instance receipt already exists; refusing duplicate creation");
    }
    ensure!(
        !profile_id.trim().is_empty()
            && opts
                .env
                .iter()
                .any(|(key, value)| key == "PROFILE_ID" && value == profile_id),
        "missing or inconsistent profile assignment"
    );
    let generation = generation::publish(ctx, t).await?;
    ensure!(
        generation.launch_eligible,
        "generation is missing required Fika plugins"
    );
    let mut view = View::new(index);
    view.roots["profile_id"] = serde_json::json!(profile_id);
    let mut attempt = Attempt {
        id: token(),
        phase: "create_pre_dispatch".into(),
    };
    view.bootstrap = Some(attempt.clone());
    binding::reserve(ctx.dirs, &ctx.dirs.headless_base, &mut view, &mut opts)?;
    create_reserved(ctx, t, p, &mut view, &mut attempt, opts, &generation).await?;

    // Config is observed through the merged B1 mount only. Never consult or
    // write the shared game base to decide whether this instance is initialized.
    let config_path = ctx.dirs.headless_runtime(index).join(CONFIG_PATH);
    let prior_config = read_config(&config_path).context("read existing config through B1 view")?;
    if prior_config.is_none() {
        advance(&mut attempt, "created", "config_start_intent")?;
        view.bootstrap = Some(attempt.clone());
        save_view(ctx.dirs, &view)?;
        switch::launch(ctx, t, p, &mut view, &generation).await?;
        advance(&mut attempt, "config_start_intent", "config_running")?;
        view.bootstrap = Some(attempt.clone());
        save_view(ctx.dirs, &view)?;
        return Ok(true);
    }

    switch::unmount(ctx, t, p, &mut view).await?;
    patch_config(ctx, &mut view, &mut attempt, prior_config.as_deref())?;
    let newest = generation::publish(ctx, t).await?;
    switch::mount_target(ctx, t, p, &mut view, &newest).await?;
    advance(&mut attempt, "patched", "playable_start_intent")?;
    view.bootstrap = Some(attempt.clone());
    save_view(ctx.dirs, &view)?;
    switch::launch(ctx, t, p, &mut view, &newest).await?;
    attempt.phase = "playable_observed".into();
    view.bootstrap = Some(attempt.clone());
    finish(ctx, &mut view, &mut attempt)?;
    Ok(false)
}

async fn create_reserved(
    ctx: Context<'_>,
    t: &T,
    p: &P,
    view: &mut View,
    attempt: &mut Attempt,
    opts: crate::container::CreateContainerOpts,
    generation: &Generation,
) -> Result<()> {
    verify_attempt(view, attempt, "create_pre_dispatch")?;
    binding::seed_wine_registry(ctx.dirs, view, t, p)?;
    // Cross the existing mount protocol's reserved boundary before any RPC.
    // A crash after seeding or inside mount/Create is deliberately not retried.
    advance(attempt, "create_pre_dispatch", "reserved")?;
    view.bootstrap = Some(attempt.clone());
    view.pending = Some(generation.selection());
    save_view(ctx.dirs, view)?;
    switch::mount_target(ctx, t, p, view, generation).await?;
    let id = ctx.manager.create_container(opts).await?;
    binding::seal(ctx, view, &id).await?;
    advance(attempt, "reserved", "created")?;
    view.bootstrap = Some(attempt.clone());
    save_view(ctx.dirs, view)
}

async fn continue_after_config(ctx: Context<'_>, index: u32, mut attempt: Attempt) -> Result<()> {
    let t = crate::server_transition::acquire(ctx.dirs).await?;
    let p = Arc::new(crate::headless::exclusions::PolicyOperationGuard::acquire(
        ctx.dirs, index,
    )?);
    let mut view = read_view(ctx.dirs, index)?.context("B1 view disappeared during bootstrap")?;
    verify_attempt(&view, &attempt, "config_running")?;
    let bytes = stop_config_boot(ctx, &t, &p, &mut view, &mut attempt).await?;
    patch_config(ctx, &mut view, &mut attempt, Some(&bytes))?;
    let newest = generation::publish(ctx, &t).await?;
    switch::mount_target(ctx, &t, &p, &mut view, &newest).await?;
    advance(&mut attempt, "patched", "playable_start_intent")?;
    view.bootstrap = Some(attempt.clone());
    save_view(ctx.dirs, &view)?;
    switch::launch(ctx, &t, &p, &mut view, &newest).await?;
    attempt.phase = "playable_observed".into();
    view.bootstrap = Some(attempt.clone());
    finish(ctx, &mut view, &mut attempt)
}

fn verify_attempt(view: &View, expected: &Attempt, phase: &str) -> Result<()> {
    let actual = view
        .bootstrap
        .as_ref()
        .context("bootstrap attempt is missing")?;
    ensure!(
        actual.id == expected.id && actual.phase == phase,
        "bootstrap attempt changed"
    );
    Ok(())
}

pub(crate) async fn resume(ctx: Context<'_>, index: u32, attempt_id: &str) -> Result<()> {
    resume_with_created_id(ctx, index, attempt_id, None).await
}

pub(crate) async fn resume_with_created_id(
    ctx: Context<'_>,
    index: u32,
    attempt_id: &str,
    created_id: Option<&str>,
) -> Result<()> {
    if attempt_id.is_empty() {
        bail!("bootstrap attempt ID is required");
    }
    let t = crate::server_transition::acquire(ctx.dirs).await?;
    let p = Arc::new(crate::headless::exclusions::PolicyOperationGuard::acquire(
        ctx.dirs, index,
    )?);
    let mut view = read_view(ctx.dirs, index)?.context("no B1 bootstrap exists for this client")?;
    let mut attempt = view
        .bootstrap
        .clone()
        .context("client has no bootstrap attempt")?;
    ensure!(attempt.id == attempt_id, "bootstrap attempt ID is stale");
    if attempt.phase == "create_pre_dispatch" {
        ensure!(
            created_id.is_none(),
            "pre-dispatch retry cannot adopt a Create outcome"
        );
        let profile_id = view
            .roots
            .get("profile_id")
            .and_then(serde_json::Value::as_str)
            .context("pre-dispatch reservation has no profile assignment")?;
        let topology = crate::numa::NumaTopology::detect()
            .unwrap_or_else(|_| crate::numa::NumaTopology::empty());
        let mut opts = crate::client::converge::client_create_options(
            ctx.dirs,
            ctx.config,
            ctx.headless()?,
            index,
            profile_id,
            Path::new("/dev/ntsync").exists(),
            &topology,
        )?;
        binding::prepare_retry_options(ctx.dirs, &view, &mut opts)?;
        let generation = generation::publish(ctx, &t).await?;
        create_reserved(ctx, &t, &p, &mut view, &mut attempt, opts, &generation).await?;
    }
    if view.binding.is_none() {
        ensure!(
            attempt.phase == "reserved" && view.start_id.is_none(),
            "unsealed binding is not an eligible reserved Create outcome"
        );
        let mounted = view
            .mount
            .as_ref()
            .context("unsealed Create outcome has no verified host mount")?;
        mount::verify(ctx.dirs, &ctx.dirs.headless_base, &view, mounted)?;
        binding::recover_created(ctx, &mut view, created_id).await?;
    } else if let Some(id) = created_id {
        ensure!(
            view.binding
                .as_ref()
                .is_some_and(|binding| binding.id == id),
            "supplied Create ID differs from the sealed binding"
        );
    }
    let (running, pid) = binding::inspect_process(ctx, &view).await?;

    // A persisted start intent is a dispatch record, not evidence that Start
    // failed. Reconcile it before phase recovery can unmount or dispatch again.
    // Running containers must prove both sides of the exact B1 mount first.
    if let Some(start_id) = view.start_id.as_ref() {
        ensure!(!start_id.is_empty(), "bootstrap start intent is invalid");
        if running {
            let mounted = view
                .mount
                .as_ref()
                .context("bootstrap process has no mount proof")?;
            mount::verify(ctx.dirs, &ctx.dirs.headless_base, &view, mounted)?;
            mount::verify_container_view(ctx.dirs, mounted, pid)?;
        }
        view.start_id = None;
        save_view(ctx.dirs, &view)?;
    }

    // Even after the dispatch was acknowledged, a running process is only
    // accepted when its host and container-visible mounts are still proven.
    if running {
        let mounted = view
            .mount
            .as_ref()
            .context("bootstrap process has no mount proof")?;
        mount::verify(ctx.dirs, &ctx.dirs.headless_base, &view, mounted)?;
        mount::verify_container_view(ctx.dirs, mounted, pid)?;
        if attempt.phase == "playable_start_intent" || attempt.phase == "playable_observed" {
            let mount = view
                .mount
                .as_ref()
                .context("playable bootstrap has no mount proof")?;
            mount::verify(ctx.dirs, &ctx.dirs.headless_base, &view, mount)?;
            attempt.phase = "playable_observed".into();
            view.bootstrap = Some(attempt.clone());
            return finish(ctx, &mut view, &mut attempt);
        }
        ensure!(
            attempt.phase == "config_start_intent"
                || attempt.phase == "config_running"
                || attempt.phase == "config_stop_intent",
            "refusing to stop a process not proven to be the config boot"
        );
        attempt.phase = "config_running".into();
        view.bootstrap = Some(attempt.clone());
        save_view(ctx.dirs, &view)?;
        drop(p);
        drop(t);
        wait_for_config(ctx, &view, CONFIG_TIMEOUT).await?;
        return continue_after_config(ctx, index, attempt).await;
    }

    // A stopped config Start may have flushed newer bytes than the old merged
    // view exposes. Detach before choosing config evidence, including no-file.
    if attempt.phase == "config_start_intent" {
        switch::unmount(ctx, &t, &p, &mut view).await?;
    }
    let phase = attempt.phase.clone();
    match phase.as_str() {
        "reserved" | "created" | "config_start_intent" => {
            let config_path = config_path(ctx, &view);
            let prior = read_config(&config_path)?;
            if prior.is_none() {
                let target = generation::publish(ctx, &t).await?;
                attempt.phase = "config_start_intent".into();
                view.bootstrap = Some(attempt.clone());
                save_view(ctx.dirs, &view)?;
                switch::mount_target(ctx, &t, &p, &mut view, &target).await?;
                switch::launch(ctx, &t, &p, &mut view, &target).await?;
                attempt.phase = "config_running".into();
                view.bootstrap = Some(attempt.clone());
                save_view(ctx.dirs, &view)?;
                drop(p);
                drop(t);
                wait_for_config(ctx, &view, CONFIG_TIMEOUT).await?;
                continue_after_config(ctx, index, attempt).await
            } else {
                if attempt.phase == "reserved" {
                    attempt.phase = "created".into();
                }
                switch::unmount(ctx, &t, &p, &mut view).await?;
                patch_config(ctx, &mut view, &mut attempt, prior.as_deref())?;
                start_playable(ctx, &t, &p, &mut view, &mut attempt).await
            }
        }
        "config_running" | "config_stop_intent" => {
            if view.mount.is_some() {
                switch::unmount(ctx, &t, &p, &mut view).await?;
            }
            let config_path = upper(ctx.dirs, index).join(CONFIG_PATH);
            let bytes = read_config(&config_path)?
                .context("stopped config boot has no private config evidence")?;
            attempt.phase = "stopped_unmounted".into();
            view.bootstrap = Some(attempt.clone());
            save_view(ctx.dirs, &view)?;
            patch_config(ctx, &mut view, &mut attempt, Some(&bytes))?;
            start_playable(ctx, &t, &p, &mut view, &mut attempt).await
        }
        "stopped_unmounted" | "patch_intent" => {
            let config_path = upper(ctx.dirs, index).join(CONFIG_PATH);
            let bytes = read_config(&config_path)?
                .context("config evidence unavailable in the private upper")?;
            patch_config(ctx, &mut view, &mut attempt, Some(&bytes))?;
            start_playable(ctx, &t, &p, &mut view, &mut attempt).await
        }
        "patched" | "playable_start_intent" => {
            start_playable(ctx, &t, &p, &mut view, &mut attempt).await
        }
        "playable_observed" => finish(ctx, &mut view, &mut attempt),
        "complete" => bail!("bootstrap attempt is already complete"),
        phase => bail!("unknown bootstrap phase '{phase}'"),
    }
}

async fn start_playable(
    ctx: Context<'_>,
    t: &T,
    p: &P,
    view: &mut View,
    attempt: &mut Attempt,
) -> Result<()> {
    let target = generation::publish(ctx, t).await?;
    switch::mount_target(ctx, t, p, view, &target).await?;
    attempt.phase = "playable_start_intent".into();
    view.bootstrap = Some(attempt.clone());
    save_view(ctx.dirs, view)?;
    switch::launch(ctx, t, p, view, &target).await?;
    attempt.phase = "playable_observed".into();
    finish(ctx, view, attempt)
}

#[cfg(test)]
mod tests {
    use super::{advance, patch_config, Attempt, Context, View};

    #[test]
    fn patch_config_refuses_mounted_or_starting_clients() {
        // A physical config edit must never be attempted through a live merged
        // view: the write would land on the mount instead of the durable
        // upper. The refusal precondition is the only guard, so pin it.
        let temp = tempfile::tempdir().unwrap();
        let dirs = crate::dirs::QumaDirs::from_root(temp.path().to_owned());
        std::fs::create_dir_all(&dirs.root).unwrap();
        let db = parking_lot::Mutex::new(crate::db::Database::open(&dirs.db_path()).unwrap());
        let manager = crate::container::ContainerManager::new(1).unwrap();
        let spt = crate::spt::server::SptClient::new("127.0.0.1", 1).unwrap();
        let config = crate::config::Config::default();
        let ctx = Context {
            dirs: &dirs,
            manager: &manager,
            db: &db,
            spt: &spt,
            config: &config,
        };
        let mut attempt = Attempt {
            id: "attempt".into(),
            phase: "created".into(),
        };

        let mut starting = View::new(1);
        starting.start_id = Some("attempt".into());
        let error = patch_config(ctx, &mut starting, &mut attempt, Some(b"x"))
            .err()
            .expect("a starting client must not be patched");
        assert!(error.to_string().contains("cannot patch"), "{error}");
        assert_eq!(
            attempt.phase, "created",
            "refusal must not advance the attempt"
        );
        assert!(
            starting
                .private
                .get("patch_intent")
                .is_none_or(serde_json::Value::is_null),
            "refusal must not record a patch intent"
        );

        let mut mounted = View::new(1);
        mounted.mount = Some(crate::headless::b1::mount::Mount::synthetic(
            "gen".into(),
            "nonce".into(),
            dirs.root.join("target"),
            dirs.root.join("upper"),
            dirs.root.join("work"),
            vec![dirs.root.join("lower")],
            1,
        ));
        let error = patch_config(ctx, &mut mounted, &mut attempt, Some(b"x"))
            .err()
            .expect("a mounted client must not be patched");
        assert!(error.to_string().contains("cannot patch"), "{error}");
        assert_eq!(
            attempt.phase, "created",
            "refusal must not advance the attempt"
        );
    }

    #[test]
    fn b1_boot_phases_reject_replay_and_out_of_order_advance() {
        let mut attempt = Attempt {
            id: "attempt".into(),
            phase: "created".into(),
        };
        assert!(advance(&mut attempt, "config_running", "config_stop_intent").is_err());
        assert_eq!(attempt.phase, "created");
        advance(&mut attempt, "created", "config_start_intent").unwrap();
        assert_eq!(attempt.phase, "config_start_intent");
        assert!(advance(&mut attempt, "created", "config_start_intent").is_err());
    }
}
