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
        "unresolved Start; verify the existing process before retrying"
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
            mount::verify(d, &d.headless_base, v, m)?;
            mount::detach(d, &d.headless_base, v, m)?;
        }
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
    let running = binding::inspect(ctx, &v).await?;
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
    if binding::inspect(ctx, &v).await? {
        ctx.manager
            .stop(&v.binding.as_ref().context("missing binding")?.id)
            .await?;
    }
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
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&archive)?;
    let overlay = ctx.dirs.headless_overlay(index);
    let saved = ctx
        .dirs
        .overlays
        .join("headless")
        .join(format!("retired-{}", v.instance));
    ensure!(
        !saved.try_exists()? && !archive.join("client").try_exists()?,
        "existing retired instance"
    );
    write_json(&archive.join("retiring.json"), &v)?;
    ctx.manager.remove_container_exact_nonforced(id).await?;
    binding::verify_unmounted_roots(&v)?;
    fs::remove_dir(&runtime)?;
    File::open(runtime.parent().context("runtime parent")?)?.sync_all()?;
    fs::rename(&overlay, &saved)?;
    File::open(saved.parent().context("archive parent")?)?.sync_all()?;
    fs::rename(client_dir(ctx.dirs, index), archive.join("client"))?;
    File::open(archive)?.sync_all()?;
    File::open(policy(ctx.dirs))?.sync_all()?;
    Ok(())
}
