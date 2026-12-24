//! Managed stopped-container boundary for the offline reconciler.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use super::{PolicySnapshot, PreparationGuard, ReconcileReport};
use crate::{container::ContainerManager, dirs::QumaDirs};
use anyhow::{bail, Context, Result};
use bollard::models::ContainerInspectResponse;

/// Proof of inspected identity, not an authorization to start indefinitely later.
/// All lifecycle participants must hold the same guard and leave the filesystem
/// namespace stable. External `podman start` bypasses that cooperation contract.
#[derive(Debug, PartialEq, Eq)]
pub struct StoppedClient {
    id: String,
    backing: Vec<(PathBuf, u64, u64)>,
    resolved_merge: Option<PathBuf>,
    running: bool,
}
impl StoppedClient {
    pub fn container_id(&self) -> &str {
        &self.id
    }
}

fn directory_identity(path: &Path) -> Result<(PathBuf, u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let absolute = std::path::absolute(path)?;
    let canonical = path.canonicalize()?;
    if absolute.as_os_str() != canonical.as_os_str() {
        bail!("aliased or noncanonical headless backing path");
    }
    let mut current = PathBuf::new();
    for component in absolute.components() {
        current.push(component);
        if std::fs::symlink_metadata(&current)?
            .file_type()
            .is_symlink()
        {
            bail!("symlinked headless backing ancestor");
        }
    }
    let m = std::fs::metadata(path)?;
    if !m.is_dir() {
        bail!("headless backing is not a directory");
    }
    Ok((canonical, m.dev(), m.ino()))
}

/// Podman records this descriptor after exit but may remove its entire numeric
/// overlay directory. It is not a durable backing layer and must never be made
/// to exist by inspection. Bind it to the inspected original container ID and
/// validate lexical shape, all existing ancestors and durable-layer separation.
fn resolved_merge_descriptor(
    source: &str,
    id: &str,
    backing: &[(PathBuf, u64, u64)],
) -> Result<PathBuf> {
    use std::os::unix::fs::MetadataExt;
    let path = Path::new(source);
    let components: Vec<_> = path.components().collect();
    let normalized: PathBuf = components.iter().collect();
    if !path.is_absolute()
        || normalized.as_os_str() != path.as_os_str()
        || components.iter().any(|c| {
            !matches!(
                c,
                std::path::Component::RootDir | std::path::Component::Normal(_)
            )
        })
        || components.len() < 7
    {
        bail!("unsupported resolved merge descriptor");
    }
    let names: Vec<_> = components.iter().map(|c| c.as_os_str()).collect();
    let tail = &names[names.len() - 6..];
    if tail[0] != "overlay-containers"
        || tail[1] != id
        || tail[2] != "userdata"
        || tail[3] != "overlay"
        || tail[5] != "merge"
        || !tail[4]
            .to_str()
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
    {
        bail!("resolved merge descriptor does not belong to original container");
    }
    if backing
        .iter()
        .any(|b| path.starts_with(&b.0) || b.0.starts_with(path))
    {
        bail!("conflicting resolved merge path");
    }
    let mut current = PathBuf::new();
    for component in components {
        current.push(component);
        match std::fs::symlink_metadata(&current) {
            Ok(m) if m.is_dir() && !m.file_type().is_symlink() => {
                if current == path && backing.iter().any(|b| (m.dev(), m.ino()) == (b.1, b.2)) {
                    bail!("resolved merge aliases a durable backing layer");
                }
            }
            Ok(_) => bail!("aliased or non-directory resolved merge ancestor"),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
            Err(e) => return Err(e.into()),
        }
    }
    Ok(path.to_owned())
}

fn game_overlap(destination: &str) -> bool {
    let p = Path::new(destination);
    p.starts_with("/opt/tarkov") || Path::new("/opt/tarkov").starts_with(p)
}

fn validate_inspection(
    info: &ContainerInspectResponse,
    dirs: &QumaDirs,
    client: u32,
) -> Result<StoppedClient> {
    validate_inspection_state(info, dirs, client, false)
}

/// Running state is admitted only for read-only diagnostics, never preparation.
fn validate_inspection_state(
    info: &ContainerInspectResponse,
    dirs: &QumaDirs,
    client: u32,
    allow_running: bool,
) -> Result<StoppedClient> {
    if client == 0 || dirs.is_legacy() {
        bail!("unsupported headless client/layout");
    }
    let expected_name = format!("fika-headless-{client}");
    if info.name.as_deref() != Some(&format!("/{expected_name}")) {
        bail!("unexpected headless container name");
    }
    let labels = info
        .config
        .as_ref()
        .and_then(|c| c.labels.as_ref())
        .context("missing managed labels")?;
    for (key, expected) in [
        ("managed-by", "quma"),
        ("quma.managed-by", "quartermaster-clients"),
        ("quma.client.index", &client.to_string()),
    ] {
        if labels.get(key).map(String::as_str) != Some(expected) {
            bail!("headless container identity label mismatch");
        }
    }
    let state = info.state.as_ref().context("unknown container state")?;
    // Podman's Docker-compatible API maps an initialized container (after
    // `podman init`, or an interrupted start) back to `created`, but records
    // the non-zero Pid of the process it ran to initialize the container.
    // Running=false is Podman's positive statement that nothing is running;
    // requiring Pid 0 there would strand such a container forever, because
    // neither adoption nor automatic recovery could accept it again.
    let stopped = state.running == Some(false)
        && match state.status.as_ref().map(|s| s.as_ref()) {
            Some("created") => true,
            Some("exited") => state.pid == Some(0),
            _ => false,
        };
    let running = allow_running
        && state
            .status
            .as_ref()
            .is_some_and(|s| s.as_ref() == "running")
        && state.running == Some(true)
        && state.pid.is_some_and(|pid| pid > 0);
    if (!stopped && !running) || state.paused != Some(false) || state.restarting != Some(false) {
        bail!("headless client requires a fully stopped created/exited container");
    }
    let id = info
        .id
        .as_ref()
        .filter(|s| !s.is_empty())
        .context("missing original container identity")?
        .clone();
    let backing = vec![
        directory_identity(&dirs.headless_base)?,
        directory_identity(&dirs.headless_upper(client))?,
        directory_identity(&dirs.headless_work(client))?,
    ];
    for (i, a) in backing.iter().enumerate() {
        for b in backing.iter().skip(i + 1) {
            if a.0.starts_with(&b.0) || b.0.starts_with(&a.0) || (a.1, a.2) == (b.1, b.2) {
                bail!("overlapping headless backing paths");
            }
        }
    }
    let host = info
        .host_config
        .as_ref()
        .context("missing native container bindings")?;
    if host.mounts.as_ref().is_some_and(|mounts| {
        mounts
            .iter()
            .any(|m| m.target.as_deref().is_none_or(game_overlap))
    }) {
        bail!("conflicting additional game mount");
    }
    let mut game = None;
    for bind in host.binds.as_ref().context("missing native game binding")? {
        let fields: Vec<_> = bind.split(':').collect();
        if fields.len() < 2 {
            bail!("unsupported container bind syntax");
        }
        if fields[1] != "/opt/tarkov" {
            if game_overlap(fields[1]) {
                bail!("overlapping game bind");
            }
            continue;
        }
        if fields.len() != 3 || game.is_some() {
            bail!("ambiguous game overlay binding");
        }
        game = Some((fields[0], fields[2]));
    }
    let (source, options) = game.context("missing original game overlay binding")?;
    let mut parsed = BTreeMap::new();
    for option in options.split(',') {
        let (key, value) = option.split_once('=').unwrap_or((option, ""));
        if parsed.insert(key, value).is_some() {
            bail!("duplicate overlay option");
        }
    }
    let raw = parsed.contains_key("O");
    let required = if raw {
        vec!["O", "upperdir", "workdir"]
    } else {
        vec!["lowerdir", "upperdir", "workdir", "private", "userxattr"]
    };
    if parsed.len() != required.len() || required.iter().any(|k| !parsed.contains_key(k)) {
        bail!("unsupported native game overlay options");
    }
    for flag in if raw {
        vec!["O"]
    } else {
        vec!["private", "userxattr"]
    } {
        if !parsed[flag].is_empty() {
            bail!("invalid native overlay flag");
        }
    }
    for (actual, expected) in [
        (if raw { source } else { parsed["lowerdir"] }, &backing[0]),
        (parsed["upperdir"], &backing[1]),
        (parsed["workdir"], &backing[2]),
    ] {
        if directory_identity(Path::new(actual))? != *expected {
            bail!("native headless overlay backing mismatch");
        }
    }
    let resolved_merge = if raw {
        None
    } else {
        Some(resolved_merge_descriptor(source, &id, &backing)?)
    };
    let mut seen = false;
    for mount in info.mounts.iter().flatten() {
        let destination = mount
            .destination
            .as_deref()
            .context("unknown native mount destination")?;
        if destination == "/opt/tarkov" {
            if seen
                || mount.source.as_deref() != Some(source)
                || mount.typ.as_deref() != Some("bind")
                || mount.rw != Some(true)
            {
                bail!("conflicting resolved native game mount");
            }
            seen = true;
        } else if game_overlap(destination) {
            bail!("overlapping native game mount");
        }
    }
    Ok(StoppedClient {
        id,
        backing,
        resolved_merge,
        running,
    })
}

async fn inspect_check_client(
    manager: &ContainerManager,
    dirs: &QumaDirs,
    client: u32,
) -> Result<StoppedClient> {
    let info = manager
        .inspect(&format!("fika-headless-{client}"))
        .await
        .map_err(|_| anyhow::anyhow!("cannot inspect original managed headless client"))?;
    validate_inspection_state(&info, dirs, client, true)
}

/// Read-only inspect of the ORIGINAL managed container. Inspection errors refuse;
/// no discovery, creation or lifecycle control is performed.
pub async fn inspect_stopped_client(
    manager: &ContainerManager,
    dirs: &QumaDirs,
    client: u32,
) -> Result<StoppedClient> {
    let info = manager
        .inspect(&format!("fika-headless-{client}"))
        .await
        .map_err(|_| anyhow::anyhow!("cannot inspect original managed headless client"))?;
    validate_inspection(&info, dirs, client)
}

/// Check only: no policy directory/lock/mount/database writes or control calls.
pub async fn check_stopped_client(
    manager: &ContainerManager,
    dirs: &QumaDirs,
    policy: PolicySnapshot,
    client: u32,
) -> Result<ReconcileReport> {
    let before = inspect_stopped_client(manager, dirs, client).await?;
    let owned = dirs.clone();
    let report =
        tokio::task::spawn_blocking(move || super::check_private_overlay(&owned, &policy, client))
            .await??;
    let after = inspect_stopped_client(manager, dirs, client).await?;
    if before.container_id() != after.container_id()
        || before.backing != after.backing
        || before.resolved_merge != after.resolved_merge
    {
        bail!("headless context changed during check");
    }
    Ok(report)
}

/// Offline exclusion reconciliation only. This is not a preparation or launch
/// path: callers that may start the client must use `prepare_stopped_client`.
pub async fn reconcile_stopped_exclusions(
    manager: &ContainerManager,
    dirs: &QumaDirs,
    policy: PolicySnapshot,
    client: u32,
    guard: PreparationGuard,
) -> Result<ReconcileReport> {
    guard.validate(dirs, client)?;
    let before = inspect_stopped_client(manager, dirs, client).await?;
    guard.validate(dirs, client)?;
    let owned = dirs.clone();
    let held = guard.clone();
    let report = tokio::task::spawn_blocking(move || {
        super::reconcile_private_overlay(&owned, &policy, client, &held)
    })
    .await??;
    guard.validate(dirs, client)?;
    let after = inspect_stopped_client(manager, dirs, client).await?;
    if before.container_id() != after.container_id()
        || before.backing != after.backing
        || before.resolved_merge != after.resolved_merge
    {
        bail!("headless context changed during reconciliation");
    }
    guard.validate(dirs, client)?;
    Ok(report)
}

/// Caller retains the complete guard through any subsequent start. This never acquires
/// recursively. Snapshot loading must finish before calling this async boundary.
/// Any error MUST prevent start, even if an earlier journal action was applied.
pub async fn prepare_stopped_client(
    manager: &ContainerManager,
    dirs: &QumaDirs,
    spt: &crate::spt::server::SptClient,
    policy: PolicySnapshot,
    client: u32,
    guard: PreparationGuard,
) -> Result<ReconcileReport> {
    prepare_stopped_client_with_mode(
        manager,
        dirs,
        spt,
        policy,
        client,
        guard,
        crate::headless::provisioning::VerificationMode::Cached,
    )
    .await
}

pub async fn prepare_stopped_client_with_mode(
    manager: &ContainerManager,
    dirs: &QumaDirs,
    spt: &crate::spt::server::SptClient,
    policy: PolicySnapshot,
    client: u32,
    guard: PreparationGuard,
    mode: crate::headless::provisioning::VerificationMode,
) -> Result<ReconcileReport> {
    guard.validate(dirs, client)?;
    let before = inspect_stopped_client(manager, dirs, client).await?;
    guard.validate(dirs, client)?;
    let inventory = crate::headless::provisioning::load_inventory_for_preparation(
        dirs,
        spt,
        &policy,
        guard.clone(),
    )
    .await?;
    guard.validate(dirs, client)?;
    let owned = dirs.clone();
    let held = guard.clone();
    let report = tokio::task::spawn_blocking(move || {
        #[cfg(test)]
        let _completed = crate::headless::provisioning::worker_probe::track(
            crate::headless::provisioning::worker_probe::Phase::Commit,
        );
        #[cfg(test)]
        crate::headless::provisioning::preparation_probe::before_apply(&inventory)?;
        crate::headless::provisioning::prepare_for_reconciliation(
            &owned, &policy, client, &held, &inventory, mode,
        )?;
        super::reconcile::reconcile_private_overlay(&owned, &policy, client, &held)
    })
    .await??;
    guard.validate(dirs, client)?;
    let after = inspect_stopped_client(manager, dirs, client).await?;
    if before.container_id() != after.container_id()
        || before.backing != after.backing
        || before.resolved_merge != after.resolved_merge
    {
        bail!("headless context changed during reconciliation");
    }
    guard.validate(dirs, client)?;
    Ok(report)
}

pub async fn check_preparation_stopped(
    manager: &ContainerManager,
    dirs: &QumaDirs,
    spt: &crate::spt::server::SptClient,
    policy: PolicySnapshot,
    client: u32,
    mode: crate::headless::provisioning::VerificationMode,
) -> Result<crate::headless::provisioning::PreparationReport> {
    let before = inspect_stopped_client(manager, dirs, client).await?;
    let generation = super::reconcile::diagnostic_generation(dirs, client)?;
    let inventory = crate::headless::provisioning::load_inventory(dirs, spt, &policy).await?;
    let owned = dirs.clone();
    let report = tokio::task::spawn_blocking(move || {
        crate::headless::provisioning::check_private_client(
            &owned, &policy, client, &inventory, mode,
        )
    })
    .await??;
    if before != inspect_stopped_client(manager, dirs, client).await?
        || generation != super::reconcile::diagnostic_generation(dirs, client)?
    {
        bail!("headless context changed during preparation check");
    }
    Ok(report)
}

/// Unforgeable outside this module: issued only after our actual create request
/// succeeded. It is single-use and bound to the very same held operation guard.
pub(crate) struct CreatedClient {
    stopped: StoppedClient,
    binds: Vec<String>,
    guard: PreparationGuard,
}

#[cfg(test)]
impl CreatedClient {
    pub(super) fn created_container_id(&self) -> &str {
        self.stopped.container_id()
    }
}

fn inspect_created(
    mut info: ContainerInspectResponse,
    dirs: &QumaDirs,
    client: u32,
    id: &str,
    binds: &[String],
) -> Result<StoppedClient> {
    if info.id.as_deref() != Some(id)
        || info
            .state
            .as_ref()
            .and_then(|s| s.status.as_ref())
            .map(|s| s.as_ref())
            != Some("created")
        // The creation proof is one-shot, before any init could have run, so
        // the strict Pid 0 evidence still applies here even though adoption
        // accepts Podman's post-init non-zero Pid on created containers.
        || info.state.as_ref().and_then(|s| s.pid) != Some(0)
    {
        bail!("owned creation identity/state changed");
    }
    let host = info
        .host_config
        .as_ref()
        .context("missing owned create host configuration")?;
    // Creation authority is one-shot. Check non-game bindings against the
    // successful request even when the game descriptor is already present.
    let observed = host.binds.as_deref().unwrap_or_default();
    let has_game = observed
        .iter()
        .any(|bind| bind.split(':').nth(1) == Some("/opt/tarkov"));
    validate_created_bindings(&info, binds, has_game)?;
    if !has_game {
        info.host_config
            .as_mut()
            .context("missing owned create host configuration")?
            .binds = Some(binds.to_vec());
    }
    validate_inspection(&info, dirs, client)
}

fn validate_created_bindings(
    info: &ContainerInspectResponse,
    requested: &[String],
    has_game: bool,
) -> Result<()> {
    let host = info
        .host_config
        .as_ref()
        .context("missing owned create host configuration")?;
    if host
        .mounts
        .as_ref()
        .is_some_and(|mounts| !mounts.is_empty())
    {
        bail!("unrequested owned create mounts");
    }
    let mut expected = BTreeMap::new();
    let mut game_count = 0;
    let mut destinations = Vec::new();
    for bind in requested {
        let fields = bind.split(':').collect::<Vec<_>>();
        let [source, destination, options] = fields.as_slice() else {
            bail!("malformed owned create binding");
        };
        if source.is_empty() || options.is_empty() || !destination.starts_with('/') {
            bail!("malformed owned create binding");
        }
        let target = Path::new(destination);
        if target.components().collect::<PathBuf>() != target
            || destinations
                .iter()
                .any(|other: &PathBuf| target.starts_with(other) || other.starts_with(target))
        {
            bail!("overlapping or noncanonical owned create destination");
        }
        destinations.push(target.to_owned());
        if game_overlap(destination) {
            if *destination != "/opt/tarkov" || game_count != 0 {
                bail!("ambiguous owned game binding");
            }
            game_count += 1;
        } else {
            owned_bind_options(options)?;
            expected.insert(*destination, (*source, *options));
        }
    }
    if game_count != 1 {
        bail!("missing owned game request");
    }
    let mut seen = std::collections::BTreeSet::new();
    let mut seen_mounts = std::collections::BTreeSet::new();
    let mut observed_game = false;
    for bind in host.binds.as_deref().unwrap_or_default() {
        let fields = bind.split(':').collect::<Vec<_>>();
        let [source, destination, options] = fields.as_slice() else {
            bail!("malformed observed owned binding");
        };
        if game_overlap(destination) {
            if *destination != "/opt/tarkov" || !has_game || observed_game {
                bail!("unexpected observed owned game binding");
            }
            observed_game = true;
            continue;
        }
        let rendered = expected
            .get(destination)
            .is_some_and(|(want_source, want_options)| {
                *want_source == *source && observed_owned_bind_options(want_options, options)
            });
        if !rendered || !seen.insert(*destination) {
            bail!("unexpected observed owned binding");
        }
    }
    for mount in info.mounts.iter().flatten() {
        let destination = mount
            .destination
            .as_deref()
            .context("unknown owned mount destination")?;
        if destination == "/opt/tarkov" && has_game {
            continue; // The ordinary validator checks present game mounts.
        }
        let (source, options) = expected
            .get(destination)
            .context("unrequested resolved mount")?;
        let (rw, relabel) = owned_bind_options(options)?;
        let mode = mount.mode.as_deref().unwrap_or("");
        let rendered_default = relabel.unwrap_or("");
        if !seen.contains(destination)
            || !seen_mounts.insert(destination)
            || mount.source.as_deref() != Some(*source)
            || mount.typ.as_deref() != Some("bind")
            || mount.rw != Some(rw)
            || mount.name.is_some()
            || mount.driver.is_some()
            || !["", *options, rendered_default].contains(&mode)
            || !matches!(
                mount.propagation.as_deref(),
                None | Some("private" | "rprivate")
            )
        {
            bail!("conflicting resolved owned mount");
        }
    }
    Ok(())
}

// Only the owned-create response may add these provider hardening flags.
// Keep the requested prefix exact and reject repeated, conflicting or unknown flags.
fn observed_owned_bind_options(requested: &str, observed: &str) -> bool {
    let mut parts = observed.split(',');
    if requested
        .split(',')
        .any(|required| parts.next() != Some(required))
    {
        return false;
    }
    let (mut private, mut recursive, mut nosuid, mut nodev) = (false, false, false, false);
    for option in parts {
        match option {
            "rprivate" if !private && !recursive => private = true,
            "rbind" if private && !recursive => recursive = true,
            "nosuid" if !nosuid => nosuid = true,
            "nodev" if !nodev => nodev = true,
            _ => return false,
        }
    }
    private == recursive
}

fn owned_bind_options(options: &str) -> Result<(bool, Option<&str>)> {
    match options.split(',').collect::<Vec<_>>().as_slice() {
        ["rw"] => Ok((true, None)),
        ["ro"] => Ok((false, None)),
        ["rw", "Z"] => Ok((true, Some("Z"))),
        ["ro", "Z"] => Ok((false, Some("Z"))),
        ["rw", "z"] => Ok((true, Some("z"))),
        ["ro", "z"] => Ok((false, Some("z"))),
        _ => bail!("unsupported owned mount options"),
    }
}

pub(crate) async fn create_owned_client(
    manager: &ContainerManager,
    dirs: &QumaDirs,
    client: u32,
    opts: crate::container::CreateContainerOpts,
    guard: PreparationGuard,
) -> Result<CreatedClient> {
    guard.validate(dirs, client)?;
    let backing = vec![
        directory_identity(&dirs.headless_base)?,
        directory_identity(&dirs.headless_upper(client))?,
        directory_identity(&dirs.headless_work(client))?,
    ];
    if opts.name != format!("fika-headless-{client}") || opts.overlay_mounts.len() != 1 {
        bail!("invalid owned headless create request");
    }
    let overlay = &opts.overlay_mounts[0];
    for (path, expected) in [
        (&overlay.lower_dir, &backing[0]),
        (&overlay.upper_dir, &backing[1]),
        (&overlay.work_dir, &backing[2]),
    ] {
        if directory_identity(path)? != *expected {
            bail!("owned create backing mismatch");
        }
    }
    if opts.volumes.iter().any(|v| game_overlap(&v.container_path)) {
        bail!("owned create has overlapping game volume");
    }
    let mut binds: Vec<_> = opts.volumes.iter().map(|v| v.to_bind_string()).collect();
    binds.extend(opts.overlay_mounts.iter().map(|o| o.to_bind_string()));
    let id = manager.create_container(opts).await?;
    #[cfg(test)]
    manager.record_test_create_response(&id);
    guard.validate(dirs, client)?;
    let initial = manager.inspect(&id).await?;
    #[cfg(test)]
    manager.record_test_initial_inspect(&initial)?;
    let stopped = inspect_created(initial, dirs, client, &id, &binds)?;
    if stopped.backing != backing {
        bail!("owned creation backing changed");
    }
    Ok(CreatedClient {
        stopped,
        binds,
        guard,
    })
}

/// Recognize a typed container API 404 without treating other failures as absence.
fn is_typed_container_not_found(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        matches!(
            cause.downcast_ref::<bollard::errors::Error>(),
            Some(bollard::errors::Error::DockerResponseServerError { status_code, .. })
                if *status_code == 404
        )
    })
}

async fn rollback_created_container(
    manager: &ContainerManager,
    dirs: &QumaDirs,
    client: u32,
    created: &CreatedClient,
) -> Result<()> {
    created.guard.validate(dirs, client)?;
    let expected_name = format!("/fika-headless-{client}");
    let info = manager.inspect(created.stopped.container_id()).await?;
    if info.name.as_deref() != Some(expected_name.as_str()) {
        bail!("owned creation original name changed");
    }
    let observed = inspect_created(
        info,
        dirs,
        client,
        created.stopped.container_id(),
        &created.binds,
    )?;
    if observed != created.stopped {
        bail!("owned creation context changed");
    }
    created.guard.validate(dirs, client)?;
    match manager
        .remove_container_exact_nonforced(created.stopped.container_id())
        .await
    {
        Ok(()) => Ok(()),
        Err(error) if is_typed_container_not_found(&error) => {
            let original_name = format!("fika-headless-{client}");
            match manager.inspect(&original_name).await {
                Ok(_) => bail!("owned creation original name still resolves"),
                Err(name_error) if is_typed_container_not_found(&name_error) => Ok(()),
                Err(name_error) => Err(name_error)
                    .context("rollback absence confirmation failed after exact-id delete 404"),
            }
        }
        Err(error) => Err(error),
    }
}

#[derive(Debug)]
struct CreatedPreparationRollbackError {
    preparation: anyhow::Error,
    rollback: anyhow::Error,
}

impl std::fmt::Display for CreatedPreparationRollbackError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{:#}\nrollback failure: {:#}",
            self.preparation, self.rollback
        )
    }
}

impl std::error::Error for CreatedPreparationRollbackError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.preparation.as_ref())
    }
}

/// Consume creation authority BEFORE the first configuration boot. Ordinary
/// stopped-container CLI/start inspections never receive this authority.
pub(crate) async fn prepare_created_client(
    manager: &ContainerManager,
    dirs: &QumaDirs,
    spt: &crate::spt::server::SptClient,
    policy: PolicySnapshot,
    client: u32,
    created: CreatedClient,
) -> Result<()> {
    match prepare_created_client_body(manager, dirs, spt, policy, client, &created).await {
        Ok(()) => Ok(()),
        Err(preparation) => {
            match rollback_created_container(manager, dirs, client, &created).await {
                Ok(()) => Err(preparation),
                Err(rollback) => Err(CreatedPreparationRollbackError {
                    preparation,
                    rollback,
                }
                .into()),
            }
        }
    }
}

async fn prepare_created_client_body(
    manager: &ContainerManager,
    dirs: &QumaDirs,
    spt: &crate::spt::server::SptClient,
    policy: PolicySnapshot,
    client: u32,
    created: &CreatedClient,
) -> Result<()> {
    created.guard.validate(dirs, client)?;
    let before = inspect_created(
        manager.inspect(created.stopped.container_id()).await?,
        dirs,
        client,
        created.stopped.container_id(),
        &created.binds,
    )?;
    if before != created.stopped {
        bail!("owned creation context changed");
    }

    let inventory = crate::headless::provisioning::load_inventory_from_client_for_preparation(
        dirs,
        spt,
        &policy,
        created.guard.clone(),
    )
    .await?;
    created.guard.validate(dirs, client)?;
    let owned = dirs.clone();
    let held = created.guard.clone();
    tokio::task::spawn_blocking(move || {
        crate::headless::provisioning::prepare_for_reconciliation(
            &owned,
            &policy,
            client,
            &held,
            &inventory,
            crate::headless::provisioning::VerificationMode::Cached,
        )?;
        super::reconcile::reconcile_private_overlay(&owned, &policy, client, &held)
    })
    .await??;
    created.guard.validate(dirs, client)?;
    let after = inspect_created(
        manager.inspect(created.stopped.container_id()).await?,
        dirs,
        client,
        created.stopped.container_id(),
        &created.binds,
    )?;
    if after != created.stopped {
        bail!("owned creation context changed during preparation");
    }
    Ok(())
}

/// Read-only diagnostics accept a strictly identified running client without
/// creating a guard or issuing any preparation/creation authority.
pub async fn check_preparation_client(
    manager: &ContainerManager,
    dirs: &QumaDirs,
    spt: &crate::spt::server::SptClient,
    policy: PolicySnapshot,
    client: u32,
    mode: crate::headless::provisioning::VerificationMode,
) -> Result<crate::headless::provisioning::PreparationReport> {
    let before = inspect_check_client(manager, dirs, client).await?;
    if !before.running {
        return check_preparation_stopped(manager, dirs, spt, policy, client, mode).await;
    }
    let generation = super::reconcile::diagnostic_generation(dirs, client)?;
    let inventory = crate::headless::provisioning::load_inventory(dirs, spt, &policy).await?;
    let owned = dirs.clone();
    let report = tokio::task::spawn_blocking(move || {
        crate::headless::provisioning::check_private_client(
            &owned, &policy, client, &inventory, mode,
        )
    })
    .await??;
    if before != inspect_check_client(manager, dirs, client).await?
        || generation != super::reconcile::diagnostic_generation(dirs, client)?
    {
        bail!("headless context changed during preparation check");
    }
    Ok(report)
}

/// Full read-only diagnostic uses publication-wide evidence, not the legacy
/// per-client manifest inventory. Actual start/preparation adapters are unchanged.
pub(crate) async fn check_publication_client(
    src: &crate::headless::provisioning::inventory::Source<'_>,
    client: u32,
) -> Result<crate::headless::provisioning::PreparationReport> {
    check_publication_client_with_prior(src, client, None).await
}

pub(crate) async fn check_publication_client_with_prior(
    src: &crate::headless::provisioning::inventory::Source<'_>,
    client: u32,
    prior: Option<&crate::headless::publication::PriorCertification>,
) -> Result<crate::headless::provisioning::PreparationReport> {
    use crate::headless::provisioning::{check_private_client, inventory, VerificationMode};
    let before = inspect_check_client(src.manager, src.dirs, client).await?;
    if !before.running && before != inspect_stopped_client(src.manager, src.dirs, client).await? {
        bail!("headless context changed before full publication check");
    }
    let generation = super::reconcile::diagnostic_generation(src.dirs, client)?;
    let (before_state, facts, dirty) =
        crate::headless::publication::diagnostic_snapshot(src.db, prior)?;
    if let Some(reason) = dirty {
        return Ok(crate::headless::provisioning::PreparationReport {
            publication: Some(crate::headless::provisioning::PublicationDiagnosis {
                unavailable: vec![reason],
                ..Default::default()
            }),
            ..Default::default()
        });
    }
    let policy = facts.policy()?;
    let observation = inventory::observe(src, facts).await?;
    let diagnosis = crate::headless::publication::diagnostic_verdict_with_prior(
        src,
        &before_state,
        &observation,
        prior,
    )?;
    let inventory = observation.diagnostic_inventory();
    let dirs = src.dirs.clone();
    let mut report = tokio::task::spawn_blocking(move || {
        check_private_client(&dirs, &policy, client, &inventory, VerificationMode::Full)
    })
    .await??;
    if before != inspect_check_client(src.manager, src.dirs, client).await?
        || generation != super::reconcile::diagnostic_generation(src.dirs, client)?
    {
        bail!("headless context changed during full publication check");
    }
    report.publication = Some(diagnosis);
    Ok(report)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use serde_json::json;

    fn preparation_guard(dirs: &crate::dirs::QumaDirs) -> super::PreparationGuard {
        let transition = crate::server_transition::TransitionGuard::try_acquire(dirs).unwrap();
        let policy = super::super::lifecycle::acquire(dirs, 1).unwrap();
        super::PreparationGuard::from_held(dirs, 1, transition, policy).unwrap()
    }

    #[test]
    fn publication_namespace_and_layout_matrix_guards_ordinary_starts() {
        super::super::test_support::run_namespace_matrix(
            "headless::exclusions::runtime::tests::publication_namespace_and_layout_matrix_guards_ordinary_starts",
        );
    }

    #[test]
    fn publication_manifest_matrix_validates_complete_noop_inventory() {
        super::super::test_support::run_manifest_matrix(
            "headless::exclusions::runtime::tests::publication_manifest_matrix_validates_complete_noop_inventory",
        );
    }

    #[test]
    fn publication_filtered_manifest_matrix_validates_complete_inventory() {
        super::super::test_support::run_filtered_matrix(
            "headless::exclusions::runtime::tests::publication_filtered_manifest_matrix_validates_complete_inventory",
        );
    }

    #[test]
    fn publication_ordinary_start_observes_complete_layered_payload() {
        super::super::test_support::run(
            "headless::exclusions::runtime::tests::publication_ordinary_start_observes_complete_layered_payload",
            "diagnostic-publication-positive",
            |f| async move { super::super::test_support::run_publication_case(f, false).await },
        );
    }

    #[test]
    fn publication_nested_bundle_is_ready_before_ordinary_start() {
        super::super::test_support::run(
            "headless::exclusions::runtime::tests::publication_nested_bundle_is_ready_before_ordinary_start",
            "diagnostic-publication-nested",
            |f| async move { super::super::test_support::run_nested_publication_case(f, false).await },
        );
    }

    #[test]
    fn publication_nested_bundle_preserves_owned_plugin_updates_before_start() {
        super::super::test_support::run(
            "headless::exclusions::runtime::tests::publication_nested_bundle_preserves_owned_plugin_updates_before_start",
            "diagnostic-publication-nested-owned",
            |f| async move { super::super::test_support::run_nested_publication_case(f, true).await },
        );
    }

    #[test]
    fn publication_missing_size_refuses_ordinary_start_and_preserves_complete_state() {
        super::super::test_support::run(
            "headless::exclusions::runtime::tests::publication_missing_size_refuses_ordinary_start_and_preserves_complete_state",
            "diagnostic-publication-missing-size",
            |f| async move { super::super::test_support::run_publication_case(f, true).await },
        );
    }

    #[test]
    fn diagnostic_filter_refuses_unknown_case() {
        let unknown = "diagnostic-clearly-unmatched-h1-filter";
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "headless::exclusions::runtime::tests::diagnostic_final_inspect_matrix",
                "--nocapture",
            ])
            .env("QUMA_DIAGNOSTIC_ONLY", unknown)
            .env_remove("QUMA_TASK2_ROOT")
            .env_remove("QUMA_TASK2_CASE")
            .output()
            .expect("spawn actual diagnostic matrix with an unknown filter");
        let diagnostic = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        assert!(
            !output.status.success(),
            "unknown diagnostic filter must fail, got {}: {diagnostic}",
            output.status,
        );
        assert!(
            diagnostic.contains("unknown diagnostic filter") && diagnostic.contains(unknown),
            "missing useful unknown-filter diagnostic: {diagnostic}",
        );
    }

    #[test]
    fn diagnostic_final_inspect_matrix() {
        let filter = std::env::var("QUMA_DIAGNOSTIC_ONLY").ok();
        let mut selected = 0;
        for state in ["running", "stopped"] {
            for mode in ["cached", "full"] {
                for injection in ["stable", "upper", "journal"] {
                    let case = format!("diagnostic-{state}-{mode}-{injection}");
                    if filter.as_ref().is_some_and(|only| only != &case) {
                        continue;
                    }
                    selected += 1;
                    super::super::test_support::run(
                        "headless::exclusions::runtime::tests::diagnostic_final_inspect_matrix",
                        &case,
                        |f| async move {
                            let case = std::env::var("QUMA_TASK2_CASE").unwrap();
                            let expected_refusal = !case.ends_with("-stable");
                            let outcome = crate::cli::headless::run(
                                &crate::cli::headless::HeadlessAction::Prepare {
                                    client: 1,
                                    check: true,
                                    full: case.contains("-full-"),
                                },
                                &f.dirs,
                                None,
                            )
                            .await;
                            if expected_refusal {
                                let err = outcome
                                    .expect_err("invalidated context produced stale success");
                                assert!(
                                    err.to_string().contains("context changed"),
                                    "wrong refusal: {err:#}"
                                );
                                println!("diagnostic-refusal: {err:#}");
                            } else {
                                outcome.unwrap_or_else(|e| {
                                    panic!("stable same-path final inspect must complete: {e:#}")
                                });
                            }
                        },
                    );
                }
            }
        }
        assert!(
            selected > 0,
            "unknown diagnostic filter: {:?}",
            filter.as_deref(),
        );
    }

    #[test]
    fn diagnostic_missing_authority_does_not_initialize_policy() {
        super::super::test_support::run(
            "headless::exclusions::runtime::tests::diagnostic_missing_authority_does_not_initialize_policy",
            "diagnostic-running-cached-missing",
            |f| async move {
                assert!(!f.dirs.root.join("headless-policy/client-1").exists());
                crate::cli::headless::run(
                    &crate::cli::headless::HeadlessAction::Prepare {
                        client: 1, check: true, full: false,
                    }, &f.dirs, None,
                ).await.unwrap();
                assert!(!f.dirs.root.join("headless-policy/client-1").exists());
            },
        );
    }

    #[test]
    fn diagnostic_actor_failure_releases_and_reaps() {
        super::super::test_support::run(
            "headless::exclusions::runtime::tests::diagnostic_actor_failure_releases_and_reaps",
            "diagnostic-running-cached-actor-failure",
            |f| async move {
                crate::cli::headless::run(
                    &crate::cli::headless::HeadlessAction::Prepare {
                        client: 1,
                        check: true,
                        full: false,
                    },
                    &f.dirs,
                    None,
                )
                .await
                .unwrap();
            },
        );
    }

    #[test]
    fn diagnostic_late_notification_does_not_signal_after_reap() {
        super::super::test_support::run(
            "headless::exclusions::runtime::tests::diagnostic_late_notification_does_not_signal_after_reap",
            "diagnostic-running-cached-late-result",
            |f| async move {
                crate::cli::headless::run(
                    &crate::cli::headless::HeadlessAction::Prepare { client: 1, check: true, full: false },
                    &f.dirs,
                    None,
                ).await.unwrap();
            },
        );
    }

    #[test]
    fn diagnostic_output_error_still_cleans_owned_fixture() {
        super::super::test_support::run(
            "headless::exclusions::runtime::tests::diagnostic_output_error_still_cleans_owned_fixture",
            "diagnostic-running-cached-output-failure",
            |f| async move {
                crate::cli::headless::run(
                    &crate::cli::headless::HeadlessAction::Prepare { client: 1, check: true, full: false },
                    &f.dirs,
                    None,
                ).await.unwrap();
            },
        );
    }

    #[test]
    fn diagnostic_wait_error_still_cleans_owned_fixture() {
        super::super::test_support::run(
            "headless::exclusions::runtime::tests::diagnostic_wait_error_still_cleans_owned_fixture",
            "diagnostic-running-cached-wait-failure",
            |f| async move {
                let _ = crate::cli::headless::run(
                    &crate::cli::headless::HeadlessAction::Prepare { client: 1, check: true, full: false },
                    &f.dirs,
                    None,
                ).await;
            },
        );
    }

    #[test]
    fn diagnostic_persistent_wait_error_has_independent_cleanup() {
        const NAME: &str = "headless::exclusions::runtime::tests::diagnostic_persistent_wait_error_has_independent_cleanup";
        if std::env::var_os("QUMA_PERSISTENT_FIXTURE_INNER").is_none() {
            super::super::test_support::expect_persistent_fixture_failure(NAME);
            return;
        }
        super::super::test_support::run(
            NAME,
            "diagnostic-running-cached-persistent-error",
            |f| async move {
                crate::cli::headless::run(
                    &crate::cli::headless::HeadlessAction::Prepare {
                        client: 1,
                        check: true,
                        full: false,
                    },
                    &f.dirs,
                    None,
                )
                .await
                .unwrap();
            },
        );
    }

    #[test]
    fn publication_ownership_and_receipt_matrix_guards_ordinary_starts() {
        super::super::test_support::run_ownership_matrix(
            "headless::exclusions::runtime::tests::publication_ownership_and_receipt_matrix_guards_ordinary_starts",
        );
    }

    #[test]
    fn owned_created_partial_wine_binding_uses_exact_request() {
        let (_tmp, dirs, mut info) = fixture();
        info.state.as_mut().unwrap().status =
            Some(serde_json::from_value(json!("created")).unwrap());
        let game = info.host_config.as_ref().unwrap().binds.as_ref().unwrap()[0].clone();
        let wine = format!("{}:/.wine:rw,Z", dirs.root.join("wine-prefix").display());
        info.host_config.as_mut().unwrap().binds = Some(vec![wine.clone()]);
        info.mounts = Some(
            serde_json::from_value(json!([{
                "Type":"bind", "Source": dirs.root.join("wine-prefix"),
                "Destination":"/.wine", "RW":true, "Propagation":"rprivate"
            }]))
            .unwrap(),
        );
        assert!(
            super::validate_inspection(&info, &dirs, 1).is_err(),
            "ordinary inspection must refuse missing game binding"
        );
        let stopped = super::inspect_created(info, &dirs, 1, "original-id", &[wine, game])
            .expect("exact owned creation must supply omitted game binding");
        assert_eq!(stopped.container_id(), "original-id");
    }

    #[test]
    fn owned_created_accepts_only_stricter_podman_wine_bind_options() {
        let (_tmp, dirs, mut info) = fixture();
        info.state.as_mut().unwrap().status =
            Some(serde_json::from_value(json!("created")).unwrap());
        let game = info.host_config.as_ref().unwrap().binds.as_ref().unwrap()[0].clone();
        let wine_source = dirs.root.join("wine-prefix");
        let wine = format!("{}:/.wine:rw,Z", wine_source.display());
        let request = [wine.clone(), game];
        info.host_config.as_mut().unwrap().binds = Some(vec![wine.clone()]);
        info.mounts = Some(
            serde_json::from_value(json!([{
                "Type":"bind", "Source":wine_source, "Destination":"/.wine",
                "Mode":"Z", "RW":true, "Propagation":"rprivate"
            }]))
            .unwrap(),
        );
        assert!(
            super::validate_inspection(&info, &dirs, 1).is_err(),
            "ordinary stopped inspection must still reject omitted game binding"
        );
        for suffix in [
            "nosuid",
            "nodev",
            "nosuid,nodev",
            "rprivate,nosuid,nodev,rbind",
            "rprivate,rbind,nosuid",
            "nodev,rprivate,rbind",
        ] {
            let mut observed = info.clone();
            observed.host_config.as_mut().unwrap().binds = Some(vec![format!("{wine},{suffix}")]);
            let stopped = super::inspect_created(observed, &dirs, 1, "original-id", &request)
                .unwrap_or_else(|e| panic!("stricter owned wine binding {suffix} rejected: {e:#}"));
            assert_eq!(stopped.container_id(), "original-id");
        }
        for suffix in [
            "nosuid,nosuid",
            "rprivate,rprivate,rbind",
            "rprivate,nosuid,rbind,rbind",
            "ro",
            "z",
            "rshared",
            "nosuid,exec",
            "rprivate,nodev",
            "rbind,nosuid",
        ] {
            let mut observed = info.clone();
            observed.host_config.as_mut().unwrap().binds = Some(vec![format!("{wine},{suffix}")]);
            assert!(
                super::inspect_created(observed, &dirs, 1, "original-id", &request).is_err(),
                "conflicting or duplicate owned wine binding {suffix} accepted"
            );
        }
        let mut wrong_mount = info;
        wrong_mount.host_config.as_mut().unwrap().binds =
            Some(vec![format!("{wine},rprivate,nosuid,nodev,rbind")]);
        let mut value = serde_json::to_value(&wrong_mount).unwrap();
        for (pointer, changed) in [
            ("/Mounts/0/Source", json!(dirs.root)),
            ("/Mounts/0/Type", json!("volume")),
            ("/Mounts/0/Destination", json!("/.wine/other")),
            ("/Mounts/0/RW", json!(false)),
        ] {
            let mut bad = value.clone();
            *bad.pointer_mut(pointer).unwrap() = changed;
            assert!(
                super::inspect_created(
                    serde_json::from_value(bad).unwrap(),
                    &dirs,
                    1,
                    "original-id",
                    &request
                )
                .is_err(),
                "altered {pointer} accepted"
            );
        }
        *value.pointer_mut("/Id").unwrap() = json!("replacement");
        assert!(super::inspect_created(
            serde_json::from_value(value).unwrap(),
            &dirs,
            1,
            "original-id",
            &request
        )
        .is_err());
    }

    #[test]
    fn owned_created_present_game_checks_exact_wine_binding_and_mount() {
        let (_tmp, dirs, mut info) = fixture();
        info.state.as_mut().unwrap().status =
            Some(serde_json::from_value(json!("created")).unwrap());
        let game = info.host_config.as_ref().unwrap().binds.as_ref().unwrap()[0].clone();
        let wine_source = dirs.root.join("wine-prefix");
        let wine = format!("{}:/.wine:rw,Z", wine_source.display());
        let rendered = format!("{wine},rprivate,rbind");
        info.host_config.as_mut().unwrap().binds = Some(vec![rendered.clone(), game.clone()]);
        info.mounts = Some(
            serde_json::from_value(json!([{
                "Type":"bind", "Source": wine_source, "Destination":"/.wine",
                "Mode":"rw,Z", "RW":true, "Propagation":"rprivate"
            }, {
                "Type":"bind", "Source": dirs.headless_base, "Destination":"/opt/tarkov",
                "RW":true, "Propagation":"private"
            }]))
            .unwrap(),
        );
        let request = [wine, game];
        let inspect =
            |observation| super::inspect_created(observation, &dirs, 1, "original-id", &request);
        assert_eq!(inspect(info.clone()).unwrap().container_id(), "original-id");

        for changed in [
            format!("{}:/.wine:rw,Z,rprivate,rbind", dirs.root.display()),
            format!("{}:/.wine:ro,Z,rprivate,rbind", wine_source.display()),
            format!("{}:/.wine:rw,Z,nocopy", wine_source.display()),
            "malformed".to_owned(),
        ] {
            let mut bad = info.clone();
            bad.host_config.as_mut().unwrap().binds.as_mut().unwrap()[0] = changed;
            assert!(
                inspect(bad).is_err(),
                "present valid game must not bypass Wine validation"
            );
        }

        for extra in [
            rendered.clone(),
            format!("{}:/.wine/child:rw,Z", wine_source.display()),
        ] {
            let mut bad = info.clone();
            bad.host_config
                .as_mut()
                .unwrap()
                .binds
                .as_mut()
                .unwrap()
                .push(extra);
            assert!(inspect(bad).is_err(), "duplicate or overlapping Wine bind");
        }
        for (pointer, replacement) in [
            ("/Mounts/0/Source", json!(dirs.root)),
            ("/Mounts/0/RW", json!(false)),
            ("/Mounts/0/Mode", json!("rw,Z,nocopy")),
        ] {
            let mut bad = serde_json::to_value(&info).unwrap();
            *bad.pointer_mut(pointer).unwrap() = replacement;
            assert!(
                inspect(serde_json::from_value(bad).unwrap()).is_err(),
                "present valid game must reject conflicting Wine mount {pointer}"
            );
        }
    }

    #[test]
    fn owned_created_partial_refuses_changed_identity_binding_and_mounts() {
        let (_tmp, dirs, mut info) = fixture();
        info.state.as_mut().unwrap().status =
            Some(serde_json::from_value(json!("created")).unwrap());
        let game = info.host_config.as_ref().unwrap().binds.as_ref().unwrap()[0].clone();
        let wine_source = dirs.root.join("wine-prefix");
        let wine = format!("{}:/.wine:rw,Z", wine_source.display());
        let observed_wine = format!("{wine},rprivate,rbind");
        info.host_config.as_mut().unwrap().binds = Some(vec![observed_wine.clone()]);
        info.mounts = Some(
            serde_json::from_value(json!([{
                "Type":"bind", "Source": wine_source, "Destination":"/.wine",
                "Mode":"rw,Z", "RW":true, "Propagation":"rprivate"
            }]))
            .unwrap(),
        );
        let request = vec![wine.clone(), game.clone()];
        let check = |bad| super::inspect_created(bad, &dirs, 1, "original-id", &request).is_err();
        let original =
            super::inspect_created(info.clone(), &dirs, 1, "original-id", &request).unwrap();

        for (pointer, replacement) in [
            ("/Id", json!("replacement")),
            ("/State/Status", json!("exited")),
            ("/State/Pid", json!(42)),
            ("/State/Running", json!(true)),
            (
                "/HostConfig/Binds",
                json!([format!("{}:/.wine:ro,Z", wine_source.display())]),
            ),
            (
                "/HostConfig/Binds",
                json!([format!("{}:/.wine:rw,Z", dirs.root.display())]),
            ),
            (
                "/HostConfig/Binds",
                json!([observed_wine.clone(), observed_wine.clone()]),
            ),
            (
                "/HostConfig/Binds",
                json!([format!("{}:/.wine:rw,Z,nocopy", wine_source.display())]),
            ),
            ("/HostConfig/Binds", json!(["malformed"])),
            (
                "/HostConfig/Binds",
                json!([format!("{}:/opt/tarkov/sub:rw,Z", wine_source.display())]),
            ),
            ("/Mounts/0/Source", json!(dirs.root)),
            ("/Mounts/0/RW", json!(false)),
            ("/Mounts/0/Mode", json!("rw,Z,nocopy")),
            ("/Mounts/0/Destination", json!("/opt/tarkov")),
            ("/Mounts/0/Type", json!("volume")),
            (
                "/Mounts",
                json!([
                    info.mounts.as_ref().unwrap()[0],
                    info.mounts.as_ref().unwrap()[0]
                ]),
            ),
        ] {
            let mut value = serde_json::to_value(&info).unwrap();
            *value.pointer_mut(pointer).unwrap() = replacement;
            assert!(
                check(serde_json::from_value(value).unwrap()),
                "accepted {pointer}"
            );
        }
        let mut extra_host_mount = info.clone();
        extra_host_mount.host_config.as_mut().unwrap().mounts =
            Some(serde_json::from_value(json!([{"Target":"/opt/tarkov"}])).unwrap());
        assert!(check(extra_host_mount));
        for binds in [
            vec![wine.clone(), wine.clone(), game.clone()],
            vec![
                wine.clone(),
                format!("{}:/.wine/child:rw,Z", wine_source.display()),
                game.clone(),
            ],
            vec![
                wine.clone(),
                format!("{}:/.wine:rw,Z", dirs.root.display()),
                game.clone(),
            ],
            vec![
                wine.clone(),
                format!("{}:/opt/tarkov/config:rw,Z", wine_source.display()),
                game.clone(),
            ],
        ] {
            assert!(super::inspect_created(info.clone(), &dirs, 1, "original-id", &binds).is_err());
        }
        let mut present_bad_game = info.clone();
        present_bad_game
            .host_config
            .as_mut()
            .unwrap()
            .binds
            .as_mut()
            .unwrap()
            .push(format!(
                "{}:/opt/tarkov:O,upperdir={},workdir={}",
                dirs.root.display(),
                dirs.headless_upper(1).display(),
                dirs.headless_work(1).display()
            ));
        assert!(
            check(present_bad_game),
            "present invalid game binding cannot be repaired"
        );
        std::fs::rename(&dirs.headless_base, dirs.root.join("old-base")).unwrap();
        std::fs::create_dir(&dirs.headless_base).unwrap();
        let replaced = super::inspect_created(info, &dirs, 1, "original-id", &request).unwrap();
        assert_ne!(
            replaced, original,
            "replaced backing must fail context comparison"
        );
    }

    #[derive(Clone, Default)]
    struct MockDockerScript {
        replies: std::sync::Arc<
            parking_lot::Mutex<std::collections::BTreeMap<(String, String), Vec<(u16, String)>>>,
        >,
    }

    impl MockDockerScript {
        fn push(&self, method: &str, suffix: &str, status: u16, body: impl Into<String>) {
            self.replies
                .lock()
                .entry((method.to_owned(), suffix.to_owned()))
                .or_default()
                .push((status, body.into()));
        }
    }

    impl wiremock::Respond for MockDockerScript {
        fn respond(&self, request: &wiremock::Request) -> wiremock::ResponseTemplate {
            let suffix = request
                .url
                .path()
                .split_once("/containers/")
                .map(|(_, tail)| format!("/containers/{tail}"))
                .unwrap_or_else(|| request.url.path().to_owned());
            let key = (request.method.as_str().to_owned(), suffix.clone());
            let (status, body) = self
                .replies
                .lock()
                .get_mut(&key)
                .and_then(|replies| (!replies.is_empty()).then(|| replies.remove(0)))
                .unwrap_or_else(|| {
                    (
                        500,
                        format!(
                            "{{\"message\":\"unexpected mock docker request {} {}\"}}",
                            request.method, request.url
                        ),
                    )
                });
            wiremock::ResponseTemplate::new(status).set_body_string(body)
        }
    }

    async fn scripted_manager(
        script: MockDockerScript,
    ) -> (wiremock::MockServer, crate::container::ContainerManager) {
        use wiremock::{
            matchers::{method, path_regex},
            Mock, MockServer,
        };

        let server = MockServer::start().await;
        for verb in ["GET", "POST", "DELETE"] {
            Mock::given(method(verb))
                .and(path_regex(r".*/containers/.*"))
                .respond_with(script.clone())
                .mount(&server)
                .await;
        }
        let manager = crate::container::ContainerManager::with_test_connection(
            bollard::Docker::connect_with_http(&server.uri(), 1, bollard::API_DEFAULT_VERSION)
                .unwrap(),
            Default::default(),
            Default::default(),
        );
        (server, manager)
    }

    fn created_fixture() -> (
        tempfile::TempDir,
        crate::dirs::QumaDirs,
        super::CreatedClient,
        String,
    ) {
        let (tmp, dirs, mut info) = fixture();
        info.state.as_mut().unwrap().status =
            Some(serde_json::from_value(json!("created")).unwrap());
        info.state.as_mut().unwrap().running = Some(false);
        info.state.as_mut().unwrap().paused = Some(false);
        info.state.as_mut().unwrap().restarting = Some(false);
        info.state.as_mut().unwrap().pid = Some(0);
        let game = info.host_config.as_ref().unwrap().binds.as_ref().unwrap()[0].clone();
        let wine_source = dirs.root.join("wine-prefix");
        std::fs::create_dir_all(&wine_source).unwrap();
        let wine = format!("{}:/.wine:rw,Z", wine_source.display());
        info.host_config.as_mut().unwrap().binds = Some(vec![wine.clone()]);
        info.mounts = Some(
            serde_json::from_value(json!([{
                "Type":"bind",
                "Source": wine_source,
                "Destination":"/.wine",
                "Mode":"rw,Z",
                "RW":true,
                "Propagation":"rprivate"
            }]))
            .unwrap(),
        );
        let binds = vec![wine, game];
        let stopped =
            super::inspect_created(info.clone(), &dirs, 1, "original-id", &binds).unwrap();
        let created = super::CreatedClient {
            stopped,
            binds,
            guard: preparation_guard(&dirs),
        };
        (tmp, dirs, created, serde_json::to_string(&info).unwrap())
    }

    fn empty_policy() -> super::PolicySnapshot {
        let db = crate::db::Database::open_in_memory().unwrap();
        super::PolicySnapshot::load(&db).unwrap()
    }

    fn replacement_observation(body: &str, replacement: serde_json::Value) -> String {
        let mut value: serde_json::Value = serde_json::from_str(body).unwrap();
        *value.pointer_mut("/Id").unwrap() = replacement;
        serde_json::to_string(&value).unwrap()
    }

    fn owned_create_options(dirs: &crate::dirs::QumaDirs) -> crate::container::CreateContainerOpts {
        use crate::container::{CreateContainerOpts, OverlayMount, SelinuxLabel, VolumeMount};
        CreateContainerOpts {
            name: "fika-headless-1".into(),
            image: "test-headless".into(),
            env: vec![],
            volumes: vec![VolumeMount {
                host_path: dirs.root.join("wine-prefix"),
                container_path: "/.wine".into(),
                read_only: false,
                selinux: SelinuxLabel::Private,
            }],
            overlay_mounts: vec![OverlayMount {
                lower_dir: dirs.headless_base.clone(),
                upper_dir: dirs.headless_upper(1),
                work_dir: dirs.headless_work(1),
            }],
            ports: vec![],
            labels: vec![
                ("quma.managed-by".into(), "quartermaster-clients".into()),
                ("quma.client.index".into(), "1".into()),
            ],
            user: None,
            healthcheck: None,
            devices: vec![],
            security_opt: vec![],
            cpuset_cpus: None,
            cpuset_mems: None,
            network_mode: Some("host".into()),
        }
    }

    #[tokio::test]
    async fn owned_created_rollback_recreates_after_publication_repair() {
        use wiremock::{
            matchers::{method, path},
            Mock, MockServer, ResponseTemplate,
        };

        let (_tmp, dirs, unused, inspect_body) = created_fixture();
        drop(unused);
        std::fs::create_dir_all(dirs.spt_server.join("SPT_Runtime")).unwrap();
        let published = dirs.mod_overlay().join("BepInEx/plugins/Example.dll");
        std::fs::create_dir_all(published.parent().unwrap()).unwrap();
        std::fs::write(&published, b"eligible-plugin").unwrap();
        let cfg = dirs.headless_upper(1).join("BepInEx/config/private.cfg");
        std::fs::create_dir_all(cfg.parent().unwrap()).unwrap();
        std::fs::write(&cfg, b"private-config").unwrap();
        let profile = dirs.profiles_dir().unwrap().join("profile.json");
        std::fs::create_dir_all(profile.parent().unwrap()).unwrap();
        std::fs::write(&profile, b"profile").unwrap();
        let wine = dirs.headless_wine_prefix(1).join("user.reg");
        std::fs::create_dir_all(wine.parent().unwrap()).unwrap();
        std::fs::write(&wine, b"wine").unwrap();
        let unrelated = dirs.headless_upper(1).join("unrelated-client.txt");
        std::fs::write(&unrelated, b"unrelated").unwrap();
        let additive = dirs.headless_upper(1).join("BepInEx/plugins/operator.dll");
        std::fs::create_dir_all(additive.parent().unwrap()).unwrap();
        std::fs::write(&additive, b"operator").unwrap();

        let script = MockDockerScript::default();
        script.push(
            "POST",
            "/containers/create",
            201,
            r#"{"Id":"original-id","Warnings":[]}"#,
        );
        for _ in 0..3 {
            script.push(
                "GET",
                "/containers/original-id/json",
                200,
                inspect_body.clone(),
            );
        }
        script.push("DELETE", "/containers/original-id", 204, "");
        script.push(
            "POST",
            "/containers/create",
            201,
            r#"{"Id":"recreated-id","Warnings":[]}"#,
        );
        let recreated = replacement_observation(&inspect_body, json!("recreated-id"));
        for _ in 0..3 {
            script.push(
                "GET",
                "/containers/recreated-id/json",
                200,
                recreated.clone(),
            );
        }
        let (docker, manager) = scripted_manager(script).await;
        let spt = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/singleplayer/bundles"))
            .respond_with(ResponseTemplate::new(500).set_body_string("unavailable"))
            .mount(&spt)
            .await;
        let spt_client = crate::spt::server::SptClient::for_test_url(&spt.uri()).unwrap();
        let guard = preparation_guard(&dirs);
        let first = super::create_owned_client(
            &manager,
            &dirs,
            1,
            owned_create_options(&dirs),
            guard.clone(),
        )
        .await
        .unwrap();
        assert_eq!(first.created_container_id(), "original-id");
        assert!(super::prepare_created_client(
            &manager,
            &dirs,
            &spt_client,
            empty_policy(),
            1,
            first
        )
        .await
        .is_err());
        for (path, value) in [
            (&cfg, b"private-config".as_slice()),
            (&profile, b"profile"),
            (&wine, b"wine"),
            (&unrelated, b"unrelated"),
            (&additive, b"operator"),
        ] {
            assert_eq!(std::fs::read(path).unwrap(), value);
        }
        spt.reset().await;
        Mock::given(method("GET"))
            .and(path("/singleplayer/bundles"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
            .mount(&spt)
            .await;
        let second =
            super::create_owned_client(&manager, &dirs, 1, owned_create_options(&dirs), guard)
                .await
                .unwrap();
        assert_eq!(second.created_container_id(), "recreated-id");
        super::prepare_created_client(&manager, &dirs, &spt_client, empty_policy(), 1, second)
            .await
            .unwrap();
        assert_eq!(
            std::fs::read(dirs.headless_upper(1).join("BepInEx/plugins/Example.dll")).unwrap(),
            b"eligible-plugin"
        );
        let receipt: serde_json::Value = serde_json::from_slice(
            &std::fs::read(dirs.root.join("headless-policy/client-1/preparation.json")).unwrap(),
        )
        .unwrap();
        assert!(
            receipt["files"]["BepInEx/plugins/Example.dll"]["digest"].is_string(),
            "missing complete preparation evidence: {receipt}"
        );
        for (path, value) in [
            (&cfg, b"private-config".as_slice()),
            (&profile, b"profile"),
            (&wine, b"wine"),
            (&unrelated, b"unrelated"),
            (&additive, b"operator"),
        ] {
            assert_eq!(std::fs::read(path).unwrap(), value);
        }
        let requests = docker.received_requests().await.unwrap();
        let paths: Vec<_> = requests
            .iter()
            .map(|r| (r.method.as_str(), r.url.path()))
            .collect();
        assert_eq!(
            paths.len(),
            9,
            "unexpected create/prepare trace: {paths:#?}"
        );
        assert_eq!(
            paths
                .iter()
                .filter(|(verb, path)| *verb == "POST" && path.ends_with("/containers/create"))
                .count(),
            2
        );
        assert_eq!(
            paths
                .iter()
                .filter(|(verb, path)| *verb == "DELETE" && *path == "/containers/original-id")
                .count(),
            1
        );
        assert!(requests
            .iter()
            .filter(|r| r.method.as_str() == "DELETE")
            .all(|r| r.url.query() == Some("v=false&force=false&link=false")));
        assert!(!paths.iter().any(|(_, path)| path.contains("/start")
            || path.contains("/stop")
            || path.contains("/recreated-id") && !path.ends_with("/json")));
    }

    #[tokio::test]
    async fn owned_created_rollback_refuses_transport_uncertainty() {
        use wiremock::{
            matchers::{method, path},
            Mock, MockServer, ResponseTemplate,
        };
        let (_tmp, dirs, created, inspect_body) = created_fixture();
        let script = MockDockerScript::default();
        script.push("GET", "/containers/original-id/json", 200, inspect_body);
        script.push(
            "GET",
            "/containers/original-id/json",
            200,
            "malformed inspection frame",
        );
        let (docker, manager) = scripted_manager(script).await;
        let spt = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/singleplayer/bundles"))
            .respond_with(ResponseTemplate::new(500).set_body_string("unavailable"))
            .mount(&spt)
            .await;
        let err = super::prepare_created_client(
            &manager,
            &dirs,
            &crate::spt::server::SptClient::for_test_url(&spt.uri()).unwrap(),
            empty_policy(),
            1,
            created,
        )
        .await
        .unwrap_err();
        assert!(format!("{err:#}").contains("rollback failure"));
        assert!(err.chain().skip(1).any(|cause| cause
            .to_string()
            .contains("SPT bundle manifest returned error")));
        let requests = docker.received_requests().await.unwrap();
        assert_eq!(requests.len(), 2);
        assert!(requests
            .iter()
            .all(|r| r.method.as_str() == "GET" && r.url.path() == "/containers/original-id/json"));
    }

    #[tokio::test]
    async fn owned_created_rollback_cancellation_refuses_destructive_cleanup() {
        use wiremock::{
            matchers::{method, path},
            Mock, MockServer, ResponseTemplate,
        };
        let (_tmp, dirs, created, inspect_body) = created_fixture();
        let private = dirs.headless_upper(1).join("BepInEx/config/private.cfg");
        std::fs::create_dir_all(private.parent().unwrap()).unwrap();
        std::fs::write(&private, b"private").unwrap();
        let script = MockDockerScript::default();
        script.push("GET", "/containers/original-id/json", 200, inspect_body);
        let (docker, manager) = scripted_manager(script).await;
        let spt = MockServer::start().await;
        let seen = std::sync::Arc::new(tokio::sync::Notify::new());
        let signal = seen.clone();
        Mock::given(method("GET"))
            .and(path("/singleplayer/bundles"))
            .respond_with(move |_: &wiremock::Request| {
                signal.notify_one();
                ResponseTemplate::new(200)
                    .set_body_json(json!([]))
                    .set_delay(std::time::Duration::from_secs(30))
            })
            .mount(&spt)
            .await;
        let spt_client = crate::spt::server::SptClient::for_test_url(&spt.uri()).unwrap();
        let task = tokio::spawn(async move {
            super::prepare_created_client(&manager, &dirs, &spt_client, empty_policy(), 1, created)
                .await
        });
        tokio::time::timeout(std::time::Duration::from_secs(5), seen.notified())
            .await
            .unwrap();
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        let requests = docker.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].url.path(), "/containers/original-id/json");
        assert_eq!(std::fs::read(private).unwrap(), b"private");
    }

    #[tokio::test]
    async fn owned_created_rollback_uses_exact_id_nonforced_delete_after_inventory_refusal() {
        use wiremock::{
            matchers::{method, path},
            Mock, MockServer, ResponseTemplate,
        };

        let (_tmp, dirs, created, inspect_body) = created_fixture();
        let private_cfg = dirs.headless_upper(1).join("BepInEx/config/private.cfg");
        std::fs::create_dir_all(private_cfg.parent().unwrap()).unwrap();
        std::fs::write(&private_cfg, b"private-config").unwrap();
        let profile = dirs.profiles_dir().unwrap().join("profile.json");
        std::fs::create_dir_all(profile.parent().unwrap()).unwrap();
        std::fs::write(&profile, br#"{"_id":"profile"}"#).unwrap();
        let wine = dirs.headless_wine_prefix(1).join("user.reg");
        std::fs::create_dir_all(wine.parent().unwrap()).unwrap();
        std::fs::write(&wine, b"WINE REGISTRY Version 2\n").unwrap();
        let plugin_dir = dirs.headless_upper(1).join("BepInEx/plugins");
        std::fs::create_dir_all(&plugin_dir).unwrap();
        let unrelated = dirs.headless_upper(1).join("unrelated-client.txt");
        std::fs::write(&unrelated, b"personal").unwrap();
        let script = MockDockerScript::default();
        script.push(
            "GET",
            "/containers/original-id/json",
            200,
            inspect_body.clone(),
        );
        script.push("GET", "/containers/original-id/json", 200, inspect_body);
        script.push("DELETE", "/containers/original-id", 204, "");
        let (docker, manager) = scripted_manager(script).await;

        let spt = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/singleplayer/bundles"))
            .respond_with(ResponseTemplate::new(500).set_body_string("boom"))
            .mount(&spt)
            .await;

        let err = super::prepare_created_client(
            &manager,
            &dirs,
            &crate::spt::server::SptClient::for_test_url(&spt.uri()).unwrap(),
            empty_policy(),
            1,
            created,
        )
        .await
        .unwrap_err();
        let rendered = format!("{err:#}");
        assert!(
            rendered.starts_with("SPT bundle manifest returned error"),
            "initiating error not preserved: {rendered}"
        );

        let requests = docker.received_requests().await.unwrap();
        assert_eq!(
            requests.len(),
            3,
            "unexpected docker requests: {requests:#?}"
        );
        assert_eq!(requests[0].method.as_str(), "GET");
        assert_eq!(requests[0].url.path(), "/containers/original-id/json");
        assert_eq!(requests[1].method.as_str(), "GET");
        assert_eq!(requests[1].url.path(), "/containers/original-id/json");
        assert_eq!(requests[2].method.as_str(), "DELETE");
        assert_eq!(requests[2].url.path(), "/containers/original-id");
        assert_eq!(
            requests[2].url.query(),
            Some("v=false&force=false&link=false")
        );
        assert!(
            requests
                .iter()
                .all(|request| !request.url.path().contains("fika-headless-1")),
            "rollback used container name as destructive identity: {requests:#?}"
        );
        assert_eq!(std::fs::read(&private_cfg).unwrap(), b"private-config");
        assert_eq!(std::fs::read(&profile).unwrap(), br#"{"_id":"profile"}"#);
        assert_eq!(std::fs::read(&wine).unwrap(), b"WINE REGISTRY Version 2\n");
        assert_eq!(std::fs::read(&unrelated).unwrap(), b"personal");
        assert!(
            !std::fs::read_dir(&plugin_dir)
                .unwrap()
                .filter_map(Result::ok)
                .any(|entry| entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".quma-preparation-")),
            "failed preparation left partial placement behind"
        );
    }

    #[tokio::test]
    async fn owned_created_rollback_refuses_guard_replacement_without_touching_docker() {
        let (_tmp, dirs, created, _inspect_body) = created_fixture();
        let script = MockDockerScript::default();
        let (docker, manager) = scripted_manager(script).await;
        let lock = dirs.root.join("headless-policy/client-1.lock");
        std::fs::rename(&lock, lock.with_extension("old")).unwrap();
        std::fs::write(&lock, b"replacement").unwrap();

        let err = super::rollback_created_container(&manager, &dirs, 1, &created)
            .await
            .unwrap_err();
        let rendered = format!("{err:#}");
        assert!(
            rendered.contains("policy operation namespace was replaced"),
            "guard replacement error drifted: {rendered}"
        );
        assert!(
            docker.received_requests().await.unwrap().is_empty(),
            "guard failure must refuse before container inspection"
        );
    }

    #[tokio::test]
    async fn owned_created_rollback_refuses_replacement_state_or_backing_change_without_delete() {
        for (case, inspect_body) in [
            (
                "replacement",
                replacement_observation(&created_fixture().3, json!("replacement-id")),
            ),
            (
                "running",
                replacement_observation(&created_fixture().3, json!("original-id"))
                    .replace("\"Status\":\"created\"", "\"Status\":\"running\"")
                    .replace("\"Running\":false", "\"Running\":true")
                    .replace("\"Pid\":0", "\"Pid\":42"),
            ),
            (
                "exited",
                replacement_observation(&created_fixture().3, json!("original-id"))
                    .replace("\"Status\":\"created\"", "\"Status\":\"exited\""),
            ),
        ] {
            let (_tmp, dirs, created, _base_body) = created_fixture();
            let script = MockDockerScript::default();
            script.push("GET", "/containers/original-id/json", 200, inspect_body);
            let (docker, manager) = scripted_manager(script).await;
            let err = super::rollback_created_container(&manager, &dirs, 1, &created)
                .await
                .unwrap_err();
            assert!(
                format!("{err:#}").contains("owned creation"),
                "{case} refusal lost rollback context: {err:#}"
            );
            let requests = docker.received_requests().await.unwrap();
            assert_eq!(
                requests
                    .iter()
                    .filter(|request| request.method.as_str() == "DELETE")
                    .count(),
                0,
                "{case} must refuse before delete: {requests:#?}"
            );
        }

        let (_tmp, dirs, created, inspect_body) = created_fixture();
        std::fs::rename(&dirs.headless_base, dirs.root.join("old-base")).unwrap();
        std::fs::create_dir(&dirs.headless_base).unwrap();
        let script = MockDockerScript::default();
        script.push("GET", "/containers/original-id/json", 200, inspect_body);
        let (docker, manager) = scripted_manager(script).await;
        let err = super::rollback_created_container(&manager, &dirs, 1, &created)
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("owned creation context changed"));
        assert_eq!(
            docker
                .received_requests()
                .await
                .unwrap()
                .iter()
                .filter(|request| request.method.as_str() == "DELETE")
                .count(),
            0
        );
    }

    #[tokio::test]
    async fn owned_created_rollback_accepts_typed_404_only_with_positive_name_absence() {
        let (_tmp, dirs, created, inspect_body) = created_fixture();
        let script = MockDockerScript::default();
        script.push(
            "GET",
            "/containers/original-id/json",
            200,
            inspect_body.clone(),
        );
        script.push(
            "DELETE",
            "/containers/original-id",
            404,
            "{\"message\":\"missing original id\"}",
        );
        script.push(
            "GET",
            "/containers/fika-headless-1/json",
            404,
            "{\"message\":\"missing original name\"}",
        );
        let (docker, manager) = scripted_manager(script).await;
        super::rollback_created_container(&manager, &dirs, 1, &created)
            .await
            .unwrap();
        let requests = docker.received_requests().await.unwrap();
        assert_eq!(
            requests
                .iter()
                .filter(|request| request
                    .url
                    .path()
                    .contains("/containers/fika-headless-1/json"))
                .count(),
            1,
            "typed 404 must confirm absence by original name: {requests:#?}"
        );

        let (_tmp, dirs, created, inspect_body) = created_fixture();
        let script = MockDockerScript::default();
        script.push(
            "GET",
            "/containers/original-id/json",
            200,
            inspect_body.clone(),
        );
        script.push(
            "DELETE",
            "/containers/original-id",
            404,
            "{\"message\":\"missing original id\"}",
        );
        script.push(
            "GET",
            "/containers/fika-headless-1/json",
            200,
            replacement_observation(&inspect_body, json!("replacement-id")),
        );
        let (docker, manager) = scripted_manager(script).await;
        let err = super::rollback_created_container(&manager, &dirs, 1, &created)
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("original name still resolves"));
        assert_eq!(
            docker
                .received_requests()
                .await
                .unwrap()
                .iter()
                .filter(|request| request.method.as_str() == "DELETE")
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn owned_created_rollback_reports_nonforced_delete_refusal_after_inventory_error() {
        use wiremock::{
            matchers::{method, path},
            Mock, MockServer, ResponseTemplate,
        };

        let (_tmp, dirs, created, inspect_body) = created_fixture();
        let script = MockDockerScript::default();
        script.push(
            "GET",
            "/containers/original-id/json",
            200,
            inspect_body.clone(),
        );
        script.push("GET", "/containers/original-id/json", 200, inspect_body);
        script.push(
            "DELETE",
            "/containers/original-id",
            409,
            "{\"message\":\"container is running\"}",
        );
        let (docker, manager) = scripted_manager(script).await;

        let spt = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/singleplayer/bundles"))
            .respond_with(ResponseTemplate::new(500).set_body_string("boom"))
            .mount(&spt)
            .await;

        let err = super::prepare_created_client(
            &manager,
            &dirs,
            &crate::spt::server::SptClient::for_test_url(&spt.uri()).unwrap(),
            empty_policy(),
            1,
            created,
        )
        .await
        .unwrap_err();
        let rendered = format!("{err:#}");
        assert!(rendered.starts_with("SPT bundle manifest returned error"));
        assert!(
            rendered.contains("rollback failure"),
            "missing rollback failure: {rendered}"
        );
        assert!(
            err.chain().skip(1).any(|cause| cause
                .to_string()
                .contains("SPT bundle manifest returned error")),
            "initiating SPT error missing from source chain: {err:#}"
        );
        let requests = docker.received_requests().await.unwrap();
        assert_eq!(requests[2].url.path(), "/containers/original-id");
        assert_eq!(
            requests[2].url.query(),
            Some("v=false&force=false&link=false")
        );
    }

    #[tokio::test]
    async fn owned_created_rollback_handles_private_preparation_refusal_after_valid_inventory() {
        use wiremock::{
            matchers::{method, path},
            Mock, MockServer, ResponseTemplate,
        };

        let (_tmp, dirs, created, inspect_body) = created_fixture();
        std::fs::create_dir_all(dirs.spt_server.join("SPT_Runtime")).unwrap();
        let published = dirs.mod_overlay().join("BepInEx/plugins/Example.dll");
        std::fs::create_dir_all(published.parent().unwrap()).unwrap();
        std::fs::write(&published, b"published").unwrap();
        let conflict = dirs.headless_upper(1).join("BepInEx/plugins/Example.dll");
        std::fs::create_dir_all(conflict.parent().unwrap()).unwrap();
        std::fs::write(&conflict, b"operator-owned").unwrap();
        let private_cfg = dirs.headless_upper(1).join("BepInEx/config/private.cfg");
        std::fs::create_dir_all(private_cfg.parent().unwrap()).unwrap();
        std::fs::write(&private_cfg, b"private-config").unwrap();
        let profile = dirs.profiles_dir().unwrap().join("profile.json");
        std::fs::create_dir_all(profile.parent().unwrap()).unwrap();
        std::fs::write(&profile, br#"{"_id":"profile"}"#).unwrap();
        let wine = dirs.headless_wine_prefix(1).join("user.reg");
        std::fs::create_dir_all(wine.parent().unwrap()).unwrap();
        std::fs::write(&wine, b"WINE REGISTRY Version 2\n").unwrap();

        let script = MockDockerScript::default();
        script.push(
            "GET",
            "/containers/original-id/json",
            200,
            inspect_body.clone(),
        );
        script.push("GET", "/containers/original-id/json", 200, inspect_body);
        script.push("DELETE", "/containers/original-id", 204, "");
        let (docker, manager) = scripted_manager(script).await;

        let spt = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/singleplayer/bundles"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
            .mount(&spt)
            .await;

        let err = super::prepare_created_client(
            &manager,
            &dirs,
            &crate::spt::server::SptClient::for_test_url(&spt.uri()).unwrap(),
            empty_policy(),
            1,
            created,
        )
        .await
        .unwrap_err();
        let rendered = format!("{err:#}");
        assert!(
            rendered.contains("conflicting published files"),
            "expected private conflict initiating error: {rendered}"
        );

        let requests = docker.received_requests().await.unwrap();
        assert_eq!(
            requests.len(),
            3,
            "unexpected docker requests: {requests:#?}"
        );
        assert_eq!(requests[0].method.as_str(), "GET");
        assert_eq!(requests[0].url.path(), "/containers/original-id/json");
        assert_eq!(requests[1].method.as_str(), "GET");
        assert_eq!(requests[1].url.path(), "/containers/original-id/json");
        assert_eq!(requests[2].method.as_str(), "DELETE");
        assert_eq!(requests[2].url.path(), "/containers/original-id");
        assert_eq!(
            requests[2].url.query(),
            Some("v=false&force=false&link=false")
        );
        assert_eq!(std::fs::read(&conflict).unwrap(), b"operator-owned");
        assert_eq!(std::fs::read(&private_cfg).unwrap(), b"private-config");
        assert_eq!(std::fs::read(&profile).unwrap(), br#"{"_id":"profile"}"#);
        assert_eq!(std::fs::read(&wine).unwrap(), b"WINE REGISTRY Version 2\n");
        assert!(
            !requests
                .iter()
                .any(|request| request.url.path().contains("/start")
                    || request.url.path().contains("/stop")),
            "post-inventory refusal must not start or stop: {requests:#?}"
        );
    }

    #[test]
    fn owned_creation_guard_refuses_replaced_lock_before_preparation() {
        let (_tmp, dirs, _info) = fixture();
        let guard = super::super::PolicyOperationGuard::acquire(&dirs, 1).unwrap();
        guard.validate(&dirs, 1).unwrap();
        let lock = dirs.root.join("headless-policy/client-1.lock");
        std::fs::rename(&lock, lock.with_extension("old")).unwrap();
        std::fs::write(&lock, b"replacement").unwrap();
        assert!(guard.validate(&dirs, 1).is_err());
    }

    fn fixture() -> (
        tempfile::TempDir,
        crate::dirs::QumaDirs,
        bollard::models::ContainerInspectResponse,
    ) {
        let tmp = tempfile::tempdir().unwrap();
        let dirs = crate::dirs::QumaDirs::from_root(tmp.path().to_owned());
        for p in [
            &dirs.headless_base,
            &dirs.headless_upper(1),
            &dirs.headless_work(1),
        ] {
            std::fs::create_dir_all(p).unwrap();
        }
        let bind = format!(
            "{}:/opt/tarkov:O,upperdir={},workdir={}",
            dirs.headless_base.display(),
            dirs.headless_upper(1).display(),
            dirs.headless_work(1).display()
        );
        let info = serde_json::from_value(json!({"Id":"original-id","Name":"/fika-headless-1", "Config":{"Labels":{"managed-by":"quma","quma.managed-by":"quartermaster-clients","quma.client.index":"1"}}, "State":{"Status":"exited","Running":false,"Paused":false,"Restarting":false,"Pid":0}, "HostConfig":{"Binds":[bind]}})).unwrap();
        (tmp, dirs, info)
    }

    #[test]
    fn running_check_inspection_reuses_identity_binding_and_backing_guards() {
        let (_tmp, dirs, mut info) = fixture();
        info.state.as_mut().unwrap().status =
            Some(serde_json::from_value(json!("running")).unwrap());
        info.state.as_mut().unwrap().running = Some(true);
        info.state.as_mut().unwrap().pid = Some(123);
        let before = super::validate_inspection_state(&info, &dirs, 1, true).unwrap();
        let generation_before = super::super::reconcile::diagnostic_generation(&dirs, 1).unwrap();
        let journal = dirs.root.join("headless-policy/client-1/journal.json");
        std::fs::create_dir_all(journal.parent().unwrap()).unwrap();
        std::fs::write(&journal, b"{\"version\":3,\"entries\":{}}").unwrap();
        assert_ne!(
            super::super::reconcile::diagnostic_generation(&dirs, 1).unwrap(),
            generation_before,
            "diagnostic generation snapshot missed journal drift"
        );
        assert!(
            super::validate_inspection(&info, &dirs, 1).is_err(),
            "read-only permission leaked to stopped admission"
        );
        for (pointer, value) in [
            ("/Name", json!("/fika-headless-2")),
            ("/Config/Labels/managed-by", json!("foreign")),
            ("/Config/Labels/quma.client.index", json!("2")),
            ("/State/Running", json!(false)),
            ("/State/Paused", json!(true)),
            ("/State/Pid", json!(0)),
            ("/HostConfig/Binds", json!([])),
        ] {
            let mut changed = serde_json::to_value(&info).unwrap();
            *changed.pointer_mut(pointer).unwrap() = value;
            let changed = serde_json::from_value(changed).unwrap();
            assert!(
                super::validate_inspection_state(&changed, &dirs, 1, true).is_err(),
                "read-only check accepted {pointer}"
            );
        }
        let mut replaced = info.clone();
        replaced.id = Some("other-id".into());
        assert_ne!(
            super::validate_inspection_state(&replaced, &dirs, 1, true).unwrap(),
            before
        );
        let upper = dirs.headless_upper(1);
        std::fs::rename(&upper, dirs.root.join("original-upper")).unwrap();
        std::fs::create_dir(&upper).unwrap();
        assert_ne!(
            super::validate_inspection_state(&info, &dirs, 1, true).unwrap(),
            before,
            "read-only check missed changed backing identity across observations"
        );
    }

    #[test]
    fn stopped_resolved_merge_can_be_absent_without_creating_it() {
        let (_tmp, dirs, mut info) = fixture();
        let merge = dirs
            .root
            .join("storage/overlay-containers/original-id/userdata/overlay/123/merge");
        // Simulate Podman's clean stop: even the ephemeral numeric parent may
        // have gone, while the original durable backing directories remain.
        std::fs::create_dir_all(
            dirs.root
                .join("storage/overlay-containers/original-id/userdata/overlay"),
        )
        .unwrap();
        info.host_config.as_mut().unwrap().binds = Some(vec![format!(
            "{}:/opt/tarkov:lowerdir={},upperdir={},workdir={},private,userxattr",
            merge.display(),
            dirs.headless_base.display(),
            dirs.headless_upper(1).display(),
            dirs.headless_work(1).display()
        )]);
        for status in ["created", "exited"] {
            info.state.as_mut().unwrap().status =
                Some(serde_json::from_value(json!(status)).unwrap());
            super::validate_inspection(&info, &dirs, 1).unwrap();
            assert!(!merge.exists());
        }
    }

    #[test]
    fn podman_initialized_container_is_stopped_only_with_positive_evidence() {
        // Podman's Docker-compatible API reports a container it initialized as
        // `created` with the non-zero Pid of the init process it ran. Refusing
        // that shape strands the client forever, so Running=false admits it —
        // but only while Podman positively says nothing is running.
        let (_tmp, dirs, mut info) = fixture();
        info.state.as_mut().unwrap().status =
            Some(serde_json::from_value(json!("created")).unwrap());
        info.state.as_mut().unwrap().pid = Some(1357);
        super::validate_inspection(&info, &dirs, 1).unwrap();
        info.state.as_mut().unwrap().running = Some(true);
        assert!(
            super::validate_inspection(&info, &dirs, 1).is_err(),
            "a created payload claiming to run must be rejected"
        );
    }

    #[test]
    fn absent_merge_descriptor_rejects_unsafe_aliases_and_conflicts() {
        let (_tmp, dirs, original) = fixture();
        let suffix = "overlay-containers/original-id/userdata/overlay/123/merge";
        let inspect_source = |source: &std::path::Path| {
            let mut info = original.clone();
            info.host_config.as_mut().unwrap().binds = Some(vec![format!(
                "{}:/opt/tarkov:lowerdir={},upperdir={},workdir={},private,userxattr",
                source.display(),
                dirs.headless_base.display(),
                dirs.headless_upper(1).display(),
                dirs.headless_work(1).display()
            )]);
            super::validate_inspection(&info, &dirs, 1)
        };
        for source in [
            dirs.root.join("unrecognized-merge"),
            dirs.root
                .join("storage/overlay-containers/wrong-id/userdata/overlay/123/merge"),
            dirs.root
                .join("storage/overlay-containers/original-id/userdata/overlay/not-numeric/merge"),
            dirs.headless_base.join(suffix),
            dirs.root.join("storage/../storage").join(suffix),
            std::path::PathBuf::from("relative").join(suffix),
        ] {
            assert!(
                inspect_source(&source).is_err(),
                "accepted {}",
                source.display()
            );
        }
        let merge = dirs.root.join("storage").join(suffix);
        std::fs::create_dir_all(merge.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(dirs.root.join("absent-target"), &merge).unwrap();
        assert!(inspect_source(&merge).is_err());
        std::fs::remove_file(&merge).unwrap();
        std::fs::write(&merge, b"not a directory").unwrap();
        assert!(inspect_source(&merge).is_err());
        std::fs::remove_file(&merge).unwrap();
        std::fs::rename(dirs.root.join("storage"), dirs.root.join("old-storage")).unwrap();
        std::os::unix::fs::symlink(dirs.root.join("old-storage"), dirs.root.join("storage"))
            .unwrap();
        assert!(inspect_source(&merge).is_err());
    }

    #[test]
    fn supported_raw_and_resolved_native_binds() {
        let (_tmp, dirs, mut info) = fixture();
        super::validate_inspection(&info, &dirs, 1).unwrap();
        info.state.as_mut().unwrap().status =
            Some(serde_json::from_value(json!("created")).unwrap());
        super::validate_inspection(&info, &dirs, 1).unwrap();
        let merged = dirs
            .root
            .join("storage/overlay-containers/original-id/userdata/overlay/123/merge");
        std::fs::create_dir_all(&merged).unwrap();
        info.host_config.as_mut().unwrap().binds = Some(vec![format!(
            "{}:/opt/tarkov:lowerdir={},upperdir={},workdir={},private,userxattr",
            merged.display(),
            dirs.headless_base.display(),
            dirs.headless_upper(1).display(),
            dirs.headless_work(1).display()
        )]);
        super::validate_inspection(&info, &dirs, 1).unwrap();
        info.mounts = Some(serde_json::from_value(json!([{"Type":"bind","Source":merged,"Destination":"/opt/tarkov","RW":true,"Propagation":"private"}])).unwrap());
        super::validate_inspection(&info, &dirs, 1).unwrap();
        info.mounts.as_mut().unwrap()[0].source = Some(dirs.root.to_string_lossy().into_owned());
        assert!(super::validate_inspection(&info, &dirs, 1).is_err());
    }

    #[test]
    fn invalid_identity_state_layout_and_aliases_refuse() {
        let (_tmp, dirs, info) = fixture();
        let value = serde_json::to_value(&info).unwrap();
        for (pointer, replacement) in [
            ("/Name", json!("/fika-headless-2")),
            ("/Config/Labels/managed-by", json!("other")),
            ("/Config/Labels/quma.client.index", json!("2")),
            ("/Config/Labels/quma.managed-by", json!("other")),
            ("/Id", json!("")),
            ("/State/Running", serde_json::Value::Null),
            ("/State/Status", json!("running")),
            ("/State/Status", json!("dead")),
            ("/State/Running", json!(true)),
            ("/State/Paused", json!(true)),
            ("/State/Restarting", json!(true)),
            ("/State/Pid", json!(123)),
            ("/State", serde_json::Value::Null),
            ("/HostConfig/Binds", json!([])),
        ] {
            let mut bad = value.clone();
            *bad.pointer_mut(pointer).unwrap() = replacement;
            let bad = serde_json::from_value(bad).unwrap();
            assert!(
                super::validate_inspection(&bad, &dirs, 1).is_err(),
                "accepted {pointer}"
            );
        }
        for target in ["lower", "upper", "work"] {
            let mut bad = info.clone();
            let mut lower = dirs.headless_base.clone();
            let mut upper = dirs.headless_upper(1);
            let mut work = dirs.headless_work(1);
            match target {
                "lower" => lower = dirs.root.clone(),
                "upper" => upper = dirs.root.clone(),
                _ => work = dirs.root.clone(),
            }
            bad.host_config.as_mut().unwrap().binds = Some(vec![format!(
                "{}:/opt/tarkov:O,upperdir={},workdir={}",
                lower.display(),
                upper.display(),
                work.display()
            )]);
            assert!(super::validate_inspection(&bad, &dirs, 1).is_err());
        }
        std::fs::rename(&dirs.headless_base, dirs.root.join("old-base")).unwrap();
        std::os::unix::fs::symlink(dirs.root.join("old-base"), &dirs.headless_base).unwrap();
        assert!(super::validate_inspection(&info, &dirs, 1).is_err());
    }
}
