//! The sole selection boundary for the sync worker, operator prepare and Start.
use super::*;
use crate::headless::exclusions::lifecycle;
use anyhow::Context as _;
use std::future::Future;

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn pending_switch_pins_old_and_new_until_verified() {
        let mut v = View::new(1);
        let a = Selection {
            id: token(),
            certificate: "first".into(),
            revision: 5,
            lineage: "local".into(),
        };
        let b = Selection {
            id: token(),
            certificate: "second".into(),
            revision: 8,
            lineage: "local".into(),
        };
        v.selected = Some(a.clone());
        begin(&mut v, &b).unwrap();
        assert_eq!(v.selected.as_ref(), Some(&a));
        assert_eq!(v.pending.as_ref(), Some(&b));
        assert!(begin(&mut v, &a).is_err());
        v.start_id = Some(token());
        assert!(begin(&mut v, &b).is_err());
    }
}

fn begin(v: &mut View, target: &Selection) -> Result<()> {
    ensure!(
        v.start_id.is_none(),
        "outstanding Start requires reconciliation"
    );
    ensure!(
        v.pending.as_ref().is_none_or(|pending| pending == target),
        "different switch is pending"
    );
    v.pending = Some(target.clone());
    Ok(())
}
fn owned(dirs: &QumaDirs, index: u32) -> Result<View> {
    let v = read_view(dirs, index)?
        .context("no B1 client receipt; native :O containers require an isolated cutover")?;
    ensure!(
        v.bootstrap.is_none(),
        "bootstrap_incomplete: use headless resume-bootstrap"
    );
    ensure!(
        v.start_id.is_none(),
        "unresolved Start; use headless stop {index} to reconcile the exact binding before retrying"
    );
    ensure!(v.binding.is_some(), "unsealed client binding");
    Ok(v)
}
fn guards(ctx: Context<'_>, t: &T, p: &P, v: &View) -> Result<()> {
    ctx.headless()?;
    t.validate(ctx.dirs)?;
    p.validate(ctx.dirs, v.index)?;
    ensure!(
        read_view(ctx.dirs, v.index)?
            .as_ref()
            .is_some_and(|old| old.instance == v.instance),
        "client instance changed"
    );
    Ok(())
}
async fn stopped(ctx: Context<'_>, v: &View) -> Result<()> {
    if v.binding.is_some() {
        ensure!(!binding::inspect(ctx, v).await?, "waiting_for_stop");
    } else {
        ensure!(
            v.bootstrap.as_ref().is_some_and(|a| a.phase == "reserved"),
            "unowned client"
        );
    }
    Ok(())
}
// A cancelled waiter must not release either guard before its blocking mount or I/O finishes.
async fn guarded<R: Send + 'static>(
    ctx: Context<'_>,
    t: &T,
    p: &P,
    v: &mut View,
    action: impl FnOnce(&QumaDirs, &mut View) -> Result<R> + Send + 'static,
) -> Result<R> {
    let (dirs, t, p, mut next) = (ctx.dirs.clone(), t.clone(), p.clone(), v.clone());
    let (next, result) = tokio::task::spawn_blocking(move || -> Result<_> {
        t.validate(&dirs)?;
        p.validate(&dirs, next.index)?;
        let result = action(&dirs, &mut next)?;
        save_view(&dirs, &next)?;
        Ok((next, result))
    })
    .await??;
    *v = next;
    Ok(result)
}
pub(crate) async fn unmount(ctx: Context<'_>, t: &T, p: &P, v: &mut View) -> Result<()> {
    guards(ctx, t, p, v)?;
    stopped(ctx, v).await?;
    ensure!(
        v.start_id.is_none(),
        "outstanding Start pins mounted generation"
    );
    guarded(ctx, t, p, v, |d, v| {
        if let Some(m) = &v.mount {
            mount::detach_or_verify_absent(d, &d.headless_base, v, m)?;
        }
        binding::verify_unmounted_roots(v)?;
        mount::unmounted(d, v.index)?;
        v.mount = None;
        Ok(())
    })
    .await
}
pub(crate) async fn mount_target(
    ctx: Context<'_>,
    t: &T,
    p: &P,
    v: &mut View,
    g: &Generation,
) -> Result<()> {
    guards(ctx, t, p, v)?;
    stopped(ctx, v).await?;
    ensure!(
        g.launch_eligible,
        "generation is missing required Fika plugins"
    );
    let target = g.selection();
    begin(v, &target)?;
    let generation = g.clone();
    guarded(ctx, t, p, v, move |d, v| {
        let baseline = private::preflight(d, &d.headless_base, v, &generation)?;
        v.baseline = baseline;
        Ok(())
    })
    .await?;
    unmount(ctx, t, p, v).await?;
    let next = g.clone();
    let affinity = ctx.headless()?.physical_cores_only;
    guarded(ctx, t, p, v, move |d, v| {
        let base = &d.headless_base;
        v.baseline = private::preflight(d, base, v, &next)?;
        private::apply_client_setup(d, base, v, affinity)?;
        private::prepare(d, base, v, &next)?;
        save_view(d, v)?;
        let mounted = mount::attach(d, base, v, &next)?;
        v.mount = Some(mounted);
        save_view(d, v)?;
        verify_view(d, v, &next)
    })
    .await?;
    generation::revalidate(ctx, t, g).await?;
    stopped(ctx, v).await?;
    v.selected = Some(target);
    v.pending = None;
    save_view(ctx.dirs, v)?;
    super::status::invalidate(ctx.dirs, v.index)
}
fn verify_view(d: &QumaDirs, v: &View, g: &Generation) -> Result<()> {
    let mounted = v.mount.as_ref().context("mount_unproven")?;
    ensure!(mounted.generation == g.id, "mount uses another generation");
    mount::verify(d, &d.headless_base, v, mounted)?;
    private::verify(d, &d.headless_base, v, g)
}
pub(crate) async fn prepare_locked(
    ctx: Context<'_>,
    index: u32,
    t: &T,
    p: &P,
    g: &Generation,
) -> Result<Selection> {
    let mut v = owned(ctx.dirs, index)?;
    mount_target(ctx, t, p, &mut v, g).await?;
    unmount(ctx, t, p, &mut v).await?;
    Ok(g.selection())
}
pub(crate) async fn prepare(ctx: Context<'_>, index: u32) -> Result<Selection> {
    let t = crate::server_transition::acquire(ctx.dirs).await?;
    let p = lifecycle::acquire(ctx.dirs, index)?;
    stopped(ctx, &owned(ctx.dirs, index)?).await?;
    let g = generation::publish(ctx, &t).await?;
    prepare_locked(ctx, index, &t, &p, &g).await
}
pub(crate) async fn launch(
    ctx: Context<'_>,
    t: &T,
    p: &P,
    v: &mut View,
    g: &Generation,
) -> Result<()> {
    launch_if(ctx, t, p, v, g, async { true }).await.map(|_| ())
}
async fn launch_if(
    ctx: Context<'_>,
    t: &T,
    p: &P,
    v: &mut View,
    g: &Generation,
    admission: impl Future<Output = bool>,
) -> Result<bool> {
    guards(ctx, t, p, v)?;
    ensure!(
        g.launch_eligible
            && v.selected.as_ref() == Some(&g.selection())
            && v.pending.is_none()
            && v.start_id.is_none(),
        "unverified launch selection"
    );
    let id = v
        .binding
        .as_ref()
        .context("client binding missing")?
        .id
        .clone();
    generation::revalidate(ctx, t, g).await?;
    let verified = g.clone();
    guarded(ctx, t, p, v, move |d, v| verify_view(d, v, &verified)).await?;
    stopped(ctx, v).await?;
    if !admission.await {
        unmount(ctx, t, p, v).await?;
        return Ok(false);
    }
    v.start_id = Some(token());
    save_view(ctx.dirs, v)?;
    ctx.manager.start(&id).await?;
    let (running, pid) = binding::inspect_process(ctx, v).await?;
    ensure!(running, "Start outcome not proven");
    let mounted = v.mount.as_ref().context("mount_unproven")?;
    mount::verify(ctx.dirs, &ctx.dirs.headless_base, v, mounted)?;
    mount::verify_container_view(ctx.dirs, mounted, pid)?;
    v.start_id = None;
    save_view(ctx.dirs, v)?;
    Ok(true)
}
async fn start_inner<F, Fut>(
    ctx: Context<'_>,
    index: u32,
    restart: bool,
    expected_id: Option<&str>,
    mut admission: F,
) -> Result<bool>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = bool>,
{
    let t = crate::server_transition::acquire(ctx.dirs).await?;
    let p = lifecycle::acquire(ctx.dirs, index)?;
    let mut v = owned(ctx.dirs, index)?;
    let id = v.binding.as_ref().context("unbound client")?.id.clone();
    if let Some(expected_id) = expected_id {
        ensure!(id == expected_id, "authorized restart binding changed");
    }
    let running =
        binding::inspect_for_start(ctx, &v, crate::client::ntsync::DeviceId::live_ntsync()).await?;
    ensure!(!running || restart, "client already running");
    if expected_id.is_some() && (!running || !admission().await) {
        return Ok(false);
    }
    let g = generation::publish(ctx, &t).await?;
    ensure!(
        g.launch_eligible,
        "generation is missing required Fika plugins"
    );
    if running {
        ctx.manager.stop(&id).await?;
    }
    ensure!(
        v.binding.as_ref().is_some_and(|binding| binding.id == id),
        "authorized restart binding changed"
    );
    mount_target(ctx, &t, &p, &mut v, &g).await?;
    launch_if(ctx, &t, &p, &mut v, &g, admission()).await
}
pub(crate) async fn start_if(
    ctx: Context<'_>,
    index: u32,
    admission: impl Future<Output = bool>,
) -> Result<bool> {
    let mut admission = Some(admission);
    start_inner(ctx, index, false, None, || {
        admission.take().expect("start admission is evaluated once")
    })
    .await
}
pub(crate) async fn start(ctx: Context<'_>, index: u32) -> Result<()> {
    start_if(ctx, index, async { true }).await.map(|_| ())
}
pub(crate) async fn restart(ctx: Context<'_>, index: u32, _timeout: u32) -> Result<()> {
    start_inner(ctx, index, true, None, || async { true })
        .await
        .map(|_| ())
}
pub(crate) async fn restart_if<F, Fut>(
    ctx: Context<'_>,
    index: u32,
    expected_id: String,
    admission: F,
) -> Result<()>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = bool>,
{
    start_inner(ctx, index, true, Some(&expected_id), admission)
        .await
        .map(|_| ())
}
pub(crate) async fn stop(ctx: Context<'_>, index: u32) -> Result<()> {
    let t = crate::server_transition::acquire(ctx.dirs).await?;
    let p = lifecycle::acquire(ctx.dirs, index)?;
    let mut v = read_view(ctx.dirs, index)?.context("missing client view")?;
    guards(ctx, &t, &p, &v)?;
    if let Some(start_id) = v.start_id.as_deref() {
        ensure!(
            v.bootstrap.is_none(),
            "bootstrap_incomplete: use headless resume-bootstrap"
        );
        ensure!(valid_token(start_id), "invalid unresolved Start intent");
    }
    if binding::inspect(ctx, &v).await? {
        ctx.manager
            .stop(&v.binding.as_ref().context("missing binding")?.id)
            .await?;
    }
    if v.start_id.is_some() {
        let id = &v.binding.as_ref().context("missing binding")?.id;
        let info = ctx.manager.inspect(id).await?;
        ensure!(
            info.id.as_ref() == Some(id),
            "stopped container identity changed"
        );
        let state = info
            .state
            .as_ref()
            .context("stopped container state missing")?;
        ensure!(
            state.running == Some(false)
                && matches!(
                    state.status.as_ref().map(ToString::to_string).as_deref(),
                    Some("created" | "exited")
                )
                && state.pid.is_none_or(|pid| pid == 0)
                && state.paused != Some(true)
                && state.restarting != Some(true)
                && state.dead != Some(true),
            "unresolved Start has no unambiguous stopped outcome"
        );
    }
    // This is only an in-memory acknowledgement. Unmount rechecks the exact
    // stopped binding and saves it with mount=None only after all root/absence proofs.
    v.start_id = None;
    unmount(ctx, &t, &p, &mut v).await
}

pub(crate) async fn diagnose(ctx: Context<'_>, index: u32) -> Result<serde_json::Value> {
    use crate::headless::publication;
    let src = ctx.source();
    let prior = generation::prior(ctx.dirs)?;
    let (before, facts, _) = publication::diagnostic_snapshot(ctx.db, prior.as_ref())?;
    let observation = inventory::observe(&src, facts).await?;
    let report =
        publication::diagnostic_verdict_with_prior(&src, &before, &observation, prior.as_ref())?;
    let desired = generation::desired(ctx.dirs)?;
    let view = read_view(ctx.dirs, index)?;
    let mut ready = false;
    let mut action = "waiting_for_publication";
    if let (Some(v), Some(g)) = (&view, &desired) {
        let running = binding::inspect(ctx, v).await?;
        if running || v.mount.is_some() {
            let mounted = v.mount.as_ref().context("mount_unproven")?;
            // A running client may intentionally retain an older physical tree.
            if mounted.generation == g.id {
                verify_view(ctx.dirs, v, g)?;
            } else {
                let pinned = generation::reopen(ctx.dirs, &mounted.generation)?;
                verify_view(ctx.dirs, v, &pinned)?;
            }
        } else {
            mount::unmounted(ctx.dirs, index)?;
            private::preflight(ctx.dirs, &ctx.dirs.headless_base, v, g)?;
        }
        ready = report.complete
            && report.launch_eligible
            && g.lineage == before.stamp.lineage
            && g.revision == before.stamp.revision
            && g.certificate == digest(&publication::digest_observation(&before, &observation)?)
            && v.selected.as_ref() == Some(&g.selection())
            && v.pending.is_none()
            && v.bootstrap.is_none()
            && v.start_id.is_none();
        action = if ready {
            "current"
        } else if v.bootstrap.is_some() {
            "resume_bootstrap"
        } else if !report.complete || !report.launch_eligible {
            "blocked"
        } else if running {
            "waiting_for_stop"
        } else {
            "prepare"
        };
    }
    let files = &observation.inventory.files;
    Ok(serde_json::json!({
        "ready": ready, "action": action, "publication": report,
        "selected": view.as_ref().and_then(|v| v.selected.as_ref()),
        "desired": desired.map(|g| g.selection()),
        "bootstrap": view.and_then(|v| v.bootstrap),
        "payload_paths": files.keys().collect::<Vec<_>>(),
        "payload_bytes": files.values().map(|file| file.size).sum::<u64>(),
        "default_paths": observation.defaults.keys().collect::<Vec<_>>(),
        "units": retirement::units(ctx.dirs)?,
    }))
}
// Unlike try_exists, this rejects aliased parents and observes dangling entries.
fn retirement_entry(path: &Path) -> Result<Option<fs::Metadata>> {
    for parent in path
        .ancestors()
        .skip(1)
        .filter(|p| !p.as_os_str().is_empty())
    {
        match fs::symlink_metadata(parent) {
            Ok(metadata) => ensure!(metadata.is_dir(), "aliased retirement directory"),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        }
    }
    match fs::symlink_metadata(path) {
        Ok(metadata) => Ok(Some(metadata)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn verify_retirement_roots(dirs: &QumaDirs, v: &View, overlay: &Path) -> Result<bool> {
    let request = &v.roots["b1_binding_request"];
    let sealed = &v.roots["b1_binding_sealed"];
    let id = &v.binding.as_ref().context("missing retired binding")?.id;
    ensure!(
        request["index"].as_u64() == Some(u64::from(v.index))
            && request["instance"].as_str() == Some(v.instance.as_str())
            && sealed["instance"].as_str() == Some(v.instance.as_str())
            && sealed["id"].as_str() == Some(id.as_str())
            && request["request_hash"].as_str().is_some()
            && sealed["request_hash"] == request["request_hash"],
        "retirement binding proof differs from its instance"
    );
    for (key, original, relative, identity) in [
        (
            "upper_source",
            upper(dirs, v.index),
            "b1/upper",
            "upper_root",
        ),
        ("work_source", work(dirs, v.index), "b1/work", "work_root"),
        (
            "wine_source",
            dirs.headless_wine_prefix(v.index),
            "wine-prefix",
            "wine_root",
        ),
    ] {
        ensure!(
            request[key].as_str() == original.to_str(),
            "retirement private path differs from its index"
        );
        let metadata = retirement_entry(&overlay.join(relative))?
            .context("missing retirement private root")?;
        let proof = &request[identity];
        ensure!(
            metadata.is_dir()
                && proof["device"].as_u64() == Some(metadata.dev())
                && proof["inode"].as_u64() == Some(metadata.ino())
                && sealed[identity] == *proof,
            "retirement private root identity changed"
        );
    }
    let runtime = dirs.headless_runtime(v.index);
    ensure!(
        request["game_source"].as_str() == runtime.to_str()
            && request["runtime_root"]["device"].as_u64().is_some()
            && request["runtime_root"]["inode"].as_u64().is_some()
            && sealed["runtime_root"] == request["runtime_root"],
        "retirement runtime proof differs from its index"
    );
    let parent = retirement_entry(runtime.parent().context("runtime parent")?)?
        .context("missing runtime parent")?;
    ensure!(parent.is_dir(), "aliased runtime parent");
    let Some(metadata) = retirement_entry(&runtime)? else {
        return Ok(false);
    };
    ensure!(
        metadata.is_dir()
            && request["runtime_root"]["device"].as_u64() == Some(metadata.dev())
            && request["runtime_root"]["inode"].as_u64() == Some(metadata.ino())
            && fs::read_dir(&runtime)?.next().is_none(),
        "retirement runtime root changed or is populated"
    );
    binding::verify_unmounted_roots(v)?;
    Ok(true)
}

/// `expected` is the exact view retained by the service's durable operation.
/// A receipt plus a full-ID 404 permits archival, never another DELETE.
/// A still-present binding must instead pass the ordinary stopped retirement.
pub(crate) async fn resume_retirement_locked(
    ctx: Context<'_>,
    expected: &View,
    t: &T,
    p: &P,
) -> Result<bool> {
    ctx.headless()?;
    t.validate(ctx.dirs)?;
    p.validate(ctx.dirs, expected.index)?;
    expected.validate(expected.index)?;
    ensure!(
        expected.bootstrap.is_none() && expected.pending.is_none() && expected.start_id.is_none(),
        "unresolved lifecycle operation in retirement proof"
    );
    let id = &expected
        .binding
        .as_ref()
        .context("missing retired binding")?
        .id;
    ensure!(
        id.len() == 64 && id.bytes().all(|byte| byte.is_ascii_hexdigit()),
        "retirement requires an exact container ID"
    );
    let archive = policy(ctx.dirs).join("retired").join(&expected.instance);
    let overlay = ctx.dirs.headless_overlay(expected.index);
    let saved = ctx
        .dirs
        .overlays
        .join("headless")
        .join(format!("retired-{}", expected.instance));
    let archived_client = archive.join("client");
    let Some(receipt) = read_json::<View>(&archive.join("retiring.json"))? else {
        ensure!(
            retirement_entry(&saved)?.is_none() && retirement_entry(&archived_client)?.is_none(),
            "missing exact per-instance retirement receipt; preserve the operation"
        );
        return Ok(false);
    };
    let mut unmounted = expected.clone();
    unmounted.mount = None;
    ensure!(
        receipt == unmounted,
        "per-instance retirement receipt differs from the recorded operation"
    );
    let live = read_view(ctx.dirs, expected.index)?;
    let archived = read_json::<View>(&archived_client.join("view.json"))?;
    let live_client = client_dir(ctx.dirs, expected.index);
    let live_entry = retirement_entry(&live_client)?;
    let archived_entry = retirement_entry(&archived_client)?;
    ensure!(
        live_entry.is_some() != archived_entry.is_some()
            && live_entry
                .iter()
                .chain(archived_entry.iter())
                .all(|m| m.is_dir())
            && (if live_entry.is_some() {
                live.as_ref()
            } else {
                archived.as_ref()
            }) == Some(&receipt),
        "live or archived retirement view differs from its exact receipt"
    );
    let source = retirement_entry(&overlay)?;
    let target = retirement_entry(&saved)?;
    ensure!(
        source.is_some() != target.is_some()
            && source.iter().chain(target.iter()).all(|m| m.is_dir()),
        "retirement overlay is missing, aliased or duplicated"
    );
    let runtime_present = verify_retirement_roots(
        ctx.dirs,
        &receipt,
        if source.is_some() { &overlay } else { &saved },
    )?;
    ensure!(
        (source.is_some() || !runtime_present)
            && (live_entry.is_some() || (target.is_some() && !runtime_present)),
        "retirement roots are out of order or an index was reused"
    );
    match ctx.manager.inspect(id).await {
        Err(error)
            if error.chain().any(|cause| {
                matches!(
                    cause.downcast_ref::<bollard::errors::Error>(),
                    Some(bollard::errors::Error::DockerResponseServerError {
                        status_code: 404,
                        ..
                    })
                )
            }) => {}
        Ok(_) => {
            ensure!(
                live_entry.is_some() && source.is_some() && runtime_present,
                "retired exact container reappeared; preserve its receipts"
            );
            return Ok(false);
        }
        Err(error) => return Err(error.context("cannot prove exact retired container absence")),
    }
    // Inspect is an await boundary; recheck custody before moving any local state.
    ensure!(
        read_view(ctx.dirs, expected.index)? == live
            && read_json::<View>(&archived_client.join("view.json"))? == archived,
        "retirement client receipt changed during exact absence inspection"
    );
    let runtime_present = verify_retirement_roots(
        ctx.dirs,
        &receipt,
        if source.is_some() { &overlay } else { &saved },
    )?;
    if runtime_present {
        ensure!(
            source.is_some() && live_entry.is_some(),
            "runtime reappeared after retirement rename"
        );
        mount::unmounted(ctx.dirs, expected.index)?;
        fs::remove_dir(ctx.dirs.headless_runtime(expected.index))?;
    }
    File::open(
        ctx.dirs
            .headless_runtime(expected.index)
            .parent()
            .context("runtime parent")?,
    )?
    .sync_all()?;
    // A missing runtime entry, with the matching unmounted receipt and T -> P
    // held, is the committed remove_dir boundary, not a fresh unmount request.
    let scope = crate::spt::scoped::ScopedDir::open(&ctx.dirs.root)?;
    if source.is_some() {
        scope.rename_noreplace(
            overlay.strip_prefix(&ctx.dirs.root)?,
            saved.strip_prefix(&ctx.dirs.root)?,
        )?;
    }
    // Also sync already-renamed parents: a previous process may have died before fsync.
    File::open(saved.parent().context("overlay parent")?)?.sync_all()?;
    if live_entry.is_some() {
        scope.rename_noreplace(
            live_client.strip_prefix(&ctx.dirs.root)?,
            archived_client.strip_prefix(&ctx.dirs.root)?,
        )?;
    }
    File::open(&archive)?.sync_all()?;
    File::open(archive.parent().context("retired parent")?)?.sync_all()?;
    File::open(policy(ctx.dirs))?.sync_all()?;
    Ok(true)
}

pub(crate) async fn retire_locked(ctx: Context<'_>, index: u32, t: &T, p: &P) -> Result<()> {
    let mut v = owned(ctx.dirs, index)?;
    ensure!(v.pending.is_none(), "incomplete generation switch");
    unmount(ctx, t, p, &mut v).await?;
    let runtime = ctx.dirs.headless_runtime(index);
    binding::verify_unmounted_roots(&v)?;
    ensure!(
        fs::read_dir(&runtime)?.next().is_none(),
        "unexpected runtime contents"
    );
    let id = &v.binding.as_ref().context("missing binding")?.id;
    let archive = policy(ctx.dirs).join("retired").join(&v.instance);
    let receipt = archive.join("retiring.json");
    match read_json::<View>(&receipt)? {
        Some(recorded) => ensure!(
            recorded == v,
            "existing retirement receipt differs from the exact client"
        ),
        None => {
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&archive)?;
            // Publish the intent without ever replacing another instance's evidence.
            let mut stage = tempfile::NamedTempFile::new_in(&archive)?;
            serde_json::to_writer(stage.as_file_mut(), &v)?;
            stage.as_file().sync_all()?;
            stage.persist_noclobber(&receipt)?;
            File::open(&archive)?.sync_all()?;
            File::open(archive.parent().context("retired parent")?)?.sync_all()?;
            File::open(policy(ctx.dirs))?.sync_all()?;
        }
    }
    let saved = ctx
        .dirs
        .overlays
        .join("headless")
        .join(format!("retired-{}", v.instance));
    ensure!(
        retirement_entry(&saved)?.is_none() && retirement_entry(&archive.join("client"))?.is_none(),
        "existing retired instance"
    );
    ctx.manager.remove_container_exact_nonforced(id).await?;
    ensure!(
        resume_retirement_locked(ctx, &v, t, p).await?,
        "exact retirement did not complete"
    );
    Ok(())
}
