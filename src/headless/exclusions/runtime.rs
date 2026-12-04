//! Managed stopped-container boundary for the offline reconciler.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::{PolicyOperationGuard, PolicySnapshot, ReconcileReport};
use crate::{container::ContainerManager, dirs::QumaDirs};
use anyhow::{bail, Context, Result};
use bollard::models::ContainerInspectResponse;

/// Proof of inspected identity, not an authorization to start indefinitely later.
/// All lifecycle participants must hold the same guard and leave the filesystem
/// namespace stable. External `podman start` bypasses that cooperation contract.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoppedClient {
    id: String,
    backing: Vec<(PathBuf, u64, u64)>,
    resolved_merge: Option<PathBuf>,
}
impl StoppedClient {
    pub fn container_id(&self) -> &str {
        &self.id
    }

    pub(crate) fn validate_backing(&self, dirs: &QumaDirs, client: u32) -> Result<()> {
        validate_host_mount(dirs, client)?;
        if self.backing != backing_identities(dirs, client)?
            || self.resolved_merge.as_ref()
                != Some(&directory_identity(&dirs.headless_runtime(client))?.0)
        {
            bail!("headless publication backing identity changed");
        }
        Ok(())
    }
}

fn mounted_connection(mountinfo: &[u8], target: &Path) -> Result<Option<u64>> {
    let mut connection = None;
    for line in mountinfo.split(|byte| *byte == b'\n') {
        let fields: Vec<_> = line
            .split(|byte| byte.is_ascii_whitespace())
            .filter(|field| !field.is_empty())
            .collect();
        let Some(mountpoint) = fields.get(4) else {
            continue;
        };
        if crate::overlay::decode_mount_path(mountpoint).as_deref()
            != Some(target.as_os_str().as_encoded_bytes())
        {
            continue;
        }
        if connection.is_some() {
            bail!("stacked canonical headless mounts are unsupported");
        }
        let separator = fields
            .iter()
            .position(|field| *field == b"-")
            .context("unknown canonical headless mount record")?;
        if fields.get(separator + 1) != Some(&b"fuse.fuse-overlayfs".as_slice())
            || fields.get(3) != Some(&b"/".as_slice())
        {
            bail!("unknown mount occupies the canonical headless runtime");
        }
        let device = std::str::from_utf8(fields[2])?;
        let minor = device
            .strip_prefix("0:")
            .context("unknown canonical headless FUSE device")?
            .parse::<u64>()?;
        connection = Some(minor);
    }
    Ok(connection)
}

fn process_proves_mount(process: &Path, target: &Path, options: &[u8], connection: u64) -> bool {
    use std::os::unix::fs::MetadataExt;
    if !process
        .metadata()
        .is_ok_and(|metadata| metadata.uid() == unsafe { libc::geteuid() })
    {
        return false;
    }
    if std::fs::read(process.join("comm")).ok().as_deref() != Some(b"fuse-overlayfs\n") {
        return false;
    }
    let Ok(command) = std::fs::read(process.join("cmdline")) else {
        return false;
    };
    let args: Vec<_> = command
        .split(|byte| *byte == 0)
        .filter(|arg| !arg.is_empty())
        .collect();
    if args.len() != 4
        || args[0].rsplit(|byte| *byte == b'/').next() != Some(b"fuse-overlayfs".as_slice())
        || args[1] != b"-o"
        || args[2] != options
        || args[3] != target.as_os_str().as_encoded_bytes()
    {
        return false;
    }
    let Ok(descriptors) = std::fs::read_dir(process.join("fdinfo")) else {
        return false;
    };
    // Exited/inaccessible processes and descriptors are not evidence. The caller
    // refuses unless a visible owning daemon proves the actual mounted connection.
    descriptors.filter_map(Result::ok).any(|descriptor| {
        std::fs::read_to_string(descriptor.path()).is_ok_and(|info| {
            info.lines().any(|line| {
                line.strip_prefix("fuse_connection:")
                    .and_then(|value| value.trim().parse::<u64>().ok())
                    == Some(connection)
            })
        })
    })
}

fn validate_host_mount(dirs: &QumaDirs, client: u32) -> Result<Option<u64>> {
    let target = directory_identity(&dirs.headless_runtime(client))?.0;
    let Some(connection) = mounted_connection(&std::fs::read("/proc/self/mountinfo")?, &target)?
    else {
        return Ok(None);
    };
    let options = dirs.headless_overlay_mount(client).mount_opts();
    for process in std::fs::read_dir("/proc")? {
        let process = process?;
        if process
            .file_name()
            .as_encoded_bytes()
            .iter()
            .all(u8::is_ascii_digit)
            && process_proves_mount(&process.path(), &target, options.as_bytes(), connection)
        {
            return Ok(Some(connection));
        }
    }
    bail!("canonical headless FUSE backing identity cannot be proven; requires visible same-user daemon options and fuse_connection diagnostics in /proc/PID/fdinfo")
}

pub(crate) fn require_host_view(dirs: &QumaDirs, client: u32) -> Result<()> {
    if validate_host_mount(dirs, client)?.is_none() {
        bail!("canonical headless runtime is not mounted; Start refused");
    }
    Ok(())
}

fn backing_identities(dirs: &QumaDirs, client: u32) -> Result<Vec<(PathBuf, u64, u64)>> {
    let backing = vec![
        directory_identity(&dirs.headless_base)?,
        directory_identity(&dirs.mod_overlay())?,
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
    let merge = directory_identity(&dirs.headless_runtime(client))?;
    for layer in &backing {
        if layer.0.starts_with(&merge.0)
            || merge.0.starts_with(&layer.0)
            || (layer.1, layer.2) == (merge.1, merge.2)
        {
            bail!("conflicting headless mergepoint");
        }
    }
    Ok(backing)
}

fn mount_host_view(dirs: &QumaDirs, client: u32) -> Result<()> {
    let view = dirs.headless_overlay_mount(client);
    backing_identities(dirs, client)?;
    if validate_host_mount(dirs, client)?.is_some() {
        bail!("headless runtime must be unmounted before preparation");
    }
    // The inspected work inode is part of the stopped proof. Do not use the
    // generic mount helper, which replaces that directory before mounting.
    let status = std::process::Command::new("fuse-overlayfs")
        .arg("-o")
        .arg(view.mount_opts())
        .arg(&view.merged_dir)
        .status()
        .context("failed to mount canonical headless runtime")?;
    if !status.success() {
        bail!("canonical headless mount failed with status {status}");
    }
    Ok(())
}

pub(crate) fn refuse_busy(dirs: &QumaDirs, client: u32) -> Result<()> {
    super::reconcile::refuse_busy(dirs, client)
}

/// Inspect both labels and every canonical name while holding the complete guard
/// set. Neither a failed API request nor orphaned filesystem state means absent.
pub(crate) async fn inspect_publication_consumers(
    dirs: &QumaDirs,
    manager: Option<&ContainerManager>,
) -> Result<Vec<(u32, StoppedClient)>> {
    let mut footprints = std::collections::BTreeSet::new();
    let root = crate::spt::scoped::ScopedDir::open(&dirs.root)?;
    for parent in [
        dirs.root.join("overlays/headless"),
        dirs.root.join("runtimes/headless"),
        dirs.root.join("headless-overlay"),
        dirs.root.join(".quma/clients"),
    ] {
        root.require_unaliased_directories(parent.strip_prefix(&dirs.root)?)?;
        let entries = match std::fs::read_dir(&parent) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        for entry in entries {
            let entry = entry?;
            let name = entry.file_name();
            let index = name
                .to_str()
                .and_then(|s| s.strip_prefix("client-"))
                .and_then(|s| s.parse::<u32>().ok())
                .filter(|i| (1..=crate::config::MAX_HEADLESS_CLIENTS).contains(i))
                .context("unknown managed headless footprint; publication refused")?;
            if name != format!("client-{index}").as_str() {
                bail!("noncanonical managed headless footprint");
            }
            footprints.insert(index);
        }
    }
    let Some(manager) = manager else {
        if !footprints.is_empty() {
            bail!("Podman inspection unavailable with managed headless footprints; publication refused");
        }
        return Ok(Vec::new());
    };
    let managed = manager
        .detect_containers_by_label("quma.managed-by", "quartermaster-clients")
        .await?;
    for name in &managed {
        let index = name
            .strip_prefix("fika-headless-")
            .and_then(|s| s.parse::<u32>().ok())
            .filter(|i| (1..=crate::config::MAX_HEADLESS_CLIENTS).contains(i))
            .context("managed headless container outside guarded namespace")?;
        if *name != format!("fika-headless-{index}") {
            bail!("noncanonical managed headless container name");
        }
    }
    let mut consumers = Vec::new();
    for index in 1..=crate::config::MAX_HEADLESS_CLIENTS {
        let name = format!("fika-headless-{index}");
        match manager.inspect(&name).await {
            Ok(info) => consumers.push((index, validate_inspection(&info, dirs, index)?)),
            Err(error)
                if error
                    .downcast_ref::<bollard::errors::Error>()
                    .is_some_and(|e| {
                        matches!(
                            e,
                            bollard::errors::Error::DockerResponseServerError {
                                status_code: 404,
                                ..
                            }
                        )
                    }) =>
            {
                if footprints.contains(&index) || managed.contains(&name) {
                    bail!(
                        "managed headless footprint has no inspected consumer; publication refused"
                    );
                }
            }
            Err(error) => {
                return Err(
                    error.context("cannot inspect bounded headless namespace before publication")
                )
            }
        }
    }
    Ok(consumers)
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

fn game_overlap(destination: &str) -> bool {
    let p = Path::new(destination);
    p.starts_with("/opt/tarkov") || Path::new("/opt/tarkov").starts_with(p)
}

fn validate_inspection(
    info: &ContainerInspectResponse,
    dirs: &QumaDirs,
    client: u32,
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
    if !matches!(
        state.status.as_ref().map(|s| s.as_ref()),
        Some("created" | "exited")
    ) || state.running != Some(false)
        || state.paused != Some(false)
        || state.restarting != Some(false)
        || state.pid != Some(0)
    {
        bail!("headless client requires a fully stopped created/exited container");
    }
    let id = info
        .id
        .as_ref()
        .filter(|s| !s.is_empty())
        .context("missing original container identity")?
        .clone();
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
    let mut parsed = std::collections::BTreeSet::new();
    for option in options.split(',') {
        if option == "O" || option.starts_with("lowerdir=") {
            bail!("old headless topology requires stopped recreation; automatic adoption is not supported");
        }
        if !matches!(
            option,
            "rw" | "Z" | "rprivate" | "nosuid" | "nodev" | "rbind"
        ) || !parsed.insert(option)
        {
            bail!("unsupported or duplicate native headless bind option");
        }
    }
    let backing = backing_identities(dirs, client)?;
    let expected_merge = directory_identity(&dirs.headless_runtime(client))?.0;
    if !parsed.contains("Z") || Path::new(source) != expected_merge {
        bail!("headless game bind must use the canonical private host FUSE mergepoint");
    }
    if directory_identity(Path::new(source))?.0 != expected_merge {
        bail!("headless game bind must use the canonical private host FUSE mergepoint");
    }
    if host
        .security_opt
        .iter()
        .flatten()
        .any(|option| option.contains("label=disable") || option.contains("label:disable"))
    {
        bail!("headless SELinux separation is disabled");
    }
    let resolved_merge = Some(dirs.headless_runtime(client));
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
                || mount.mode.as_deref().is_some_and(|mode| mode != "Z")
                || !matches!(mount.propagation.as_deref(), Some("private" | "rprivate"))
            {
                bail!("conflicting resolved native game mount");
            }
            seen = true;
        } else if game_overlap(destination) {
            bail!("overlapping native game mount");
        }
    }
    validate_host_mount(dirs, client)?;
    Ok(StoppedClient {
        id,
        backing,
        resolved_merge,
    })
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

/// Caller retains the Arc guard through any subsequent start. This never acquires
/// recursively. Snapshot loading must finish before calling this async boundary.
/// Any error MUST prevent start, even if an earlier journal action was applied.
/// `Some` also prepares private client config before mounting; `None` keeps the
/// offline exclusions-only operation free of config-dependent setup.
pub async fn prepare_stopped_client(
    manager: &ContainerManager,
    dirs: &QumaDirs,
    policy: PolicySnapshot,
    client: u32,
    physical_cores_only: Option<bool>,
    guard: Arc<PolicyOperationGuard>,
    transition: Arc<crate::server_transition::TransitionGuard>,
) -> Result<ReconcileReport> {
    transition.validate(dirs)?;
    guard.validate(dirs, client)?;
    let before = inspect_stopped_client(manager, dirs, client).await?;
    guard.validate(dirs, client)?;
    let owned = dirs.clone();
    let held = guard.clone();
    let installation = transition.clone();
    let report = tokio::task::spawn_blocking(move || {
        installation.validate(&owned)?;
        held.validate(&owned, client)?;
        owned.headless_overlay_mount(client).unmount()?;
        refuse_busy(&owned, client)?;
        let report = super::reconcile_private_overlay(&owned, &policy, client, &held)?;
        if let Some(physical_cores_only) = physical_cores_only {
            crate::client::converge::setup_client_overlay(&owned, client, physical_cores_only)?;
        }
        installation.validate(&owned)?;
        held.validate(&owned, client)?;
        mount_host_view(&owned, client)?;
        Ok::<_, anyhow::Error>(report)
    })
    .await??;
    transition.validate(dirs)?;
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

/// Unforgeable outside this module: issued only after our actual create request
/// succeeded. It is single-use and bound to the very same held operation guard.
pub(crate) struct CreatedClient {
    stopped: StoppedClient,
    binds: Vec<String>,
    guard: Arc<PolicyOperationGuard>,
    transition: Arc<crate::server_transition::TransitionGuard>,
}

impl CreatedClient {
    pub(crate) fn stopped_client(&self) -> StoppedClient {
        self.stopped.clone()
    }
}

/// Stop only the owned identity, prove it stopped, then unmount its canonical
/// view. No backing data is removed. Committed RPCs/workers retain both leases.
pub(crate) async fn stop_owned_client(
    manager: &ContainerManager,
    dirs: &QumaDirs,
    client: u32,
    stopped: StoppedClient,
    guard: Arc<PolicyOperationGuard>,
    transition: Arc<crate::server_transition::TransitionGuard>,
) -> Result<StoppedClient> {
    let manager = manager.clone();
    let dirs = dirs.clone();
    tokio::spawn(async move {
        transition.validate(&dirs)?;
        guard.validate(&dirs, client)?;
        stopped.validate_backing(&dirs, client)?;
        if let Err(error) = manager.stop(stopped.container_id()).await {
            let already_stopped = error
                .downcast_ref::<bollard::errors::Error>()
                .is_some_and(|e| {
                    matches!(
                        e,
                        bollard::errors::Error::DockerResponseServerError {
                            status_code: 304,
                            ..
                        }
                    )
                });
            if !already_stopped {
                return Err(error.context("failed to stop owned first-boot container"));
            }
        }
        let after = validate_inspection(
            &manager.inspect(stopped.container_id()).await?,
            &dirs,
            client,
        )?;
        if after != stopped {
            bail!("owned first-boot container identity changed before unmount");
        }
        tokio::task::spawn_blocking(move || {
            transition.validate(&dirs)?;
            guard.validate(&dirs, client)?;
            stopped.validate_backing(&dirs, client)?;
            dirs.headless_overlay_mount(client)
                .unmount()
                .context("failed to unmount owned first-boot runtime")?;
            refuse_busy(&dirs, client)?;
            stopped.validate_backing(&dirs, client)?;
            Ok::<_, anyhow::Error>(stopped)
        })
        .await?
    })
    .await?
}

pub(crate) async fn remove_owned_client(
    manager: &ContainerManager,
    dirs: &QumaDirs,
    client: u32,
    stopped: StoppedClient,
    guard: Arc<PolicyOperationGuard>,
    transition: Arc<crate::server_transition::TransitionGuard>,
) -> Result<()> {
    let stopped = stop_owned_client(
        manager,
        dirs,
        client,
        stopped,
        guard.clone(),
        transition.clone(),
    )
    .await?;
    let manager = manager.clone();
    let dirs = dirs.clone();
    tokio::spawn(async move {
        transition.validate(&dirs)?;
        guard.validate(&dirs, client)?;
        stopped.validate_backing(&dirs, client)?;
        refuse_busy(&dirs, client)?;
        let after = validate_inspection(
            &manager.inspect(stopped.container_id()).await?,
            &dirs,
            client,
        )?;
        if after != stopped {
            bail!("owned first-boot container identity changed before removal");
        }
        manager.remove_container(stopped.container_id()).await
    })
    .await?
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
    {
        bail!("owned creation identity/state changed");
    }
    let host = info
        .host_config
        .as_mut()
        .context("missing owned create host configuration")?;
    // Only a never-started response with NO resolved bindings may use the
    // exact successful request. Populated or conflicting inspections stay strict.
    if host.binds.as_ref().is_none_or(Vec::is_empty)
        && host.mounts.as_ref().is_none_or(Vec::is_empty)
        && info.mounts.as_ref().is_none_or(Vec::is_empty)
    {
        host.binds = Some(binds.to_vec());
    }
    validate_inspection(&info, dirs, client)
}

pub(crate) async fn create_owned_client(
    manager: &ContainerManager,
    dirs: &QumaDirs,
    client: u32,
    opts: crate::container::CreateContainerOpts,
    policy: PolicySnapshot,
    guard: Arc<PolicyOperationGuard>,
    transition: Arc<crate::server_transition::TransitionGuard>,
) -> Result<CreatedClient> {
    transition.validate(dirs)?;
    guard.validate(dirs, client)?;
    if opts.name != format!("fika-headless-{client}") || !opts.overlay_mounts.is_empty() {
        bail!("invalid owned headless create request");
    }
    let games: Vec<_> = opts
        .volumes
        .iter()
        .filter(|volume| game_overlap(&volume.container_path))
        .collect();
    let [game] = games.as_slice() else {
        bail!("owned create requires one canonical game bind")
    };
    if game.container_path != "/opt/tarkov"
        || game.host_path != dirs.headless_runtime(client)
        || game.read_only
        || !matches!(game.selinux, crate::container::SelinuxLabel::Private)
    {
        bail!("owned create requires the canonical private writable host bind");
    }
    let binds: Vec<_> = opts
        .volumes
        .iter()
        .map(|volume| volume.to_bind_string())
        .collect();
    let owned = dirs.clone();
    let held = guard.clone();
    let installation = transition.clone();
    let backing = tokio::task::spawn_blocking(move || {
        installation.validate(&owned)?;
        held.validate(&owned, client)?;
        let root = crate::spt::scoped::ScopedDir::open(&owned.root)?;
        let target = owned.headless_runtime(client);
        let relative = target.strip_prefix(&owned.root)?;
        root.require_unaliased_directories(relative)?;
        root.create_dir_all(relative)?;
        root.require_unaliased_directories(relative)?;
        let backing = backing_identities(&owned, client)?;
        refuse_busy(&owned, client)?;
        super::reconcile_private_overlay(&owned, &policy, client, &held)?;
        mount_host_view(&owned, client)?;
        installation.validate(&owned)?;
        held.validate(&owned, client)?;
        if backing != backing_identities(&owned, client)? {
            bail!("owned creation preparation backing changed");
        }
        Ok::<_, anyhow::Error>(backing)
    })
    .await??;
    let manager = manager.clone();
    let dirs = dirs.clone();
    // A committed native Create may outlive its caller, but never its leases.
    // It cannot issue Start; only the caller that receives creation authority can.
    tokio::spawn(async move {
        transition.validate(&dirs)?;
        guard.validate(&dirs, client)?;
        let id = manager.create_container(opts).await?;
        transition.validate(&dirs)?;
        guard.validate(&dirs, client)?;
        let stopped = inspect_created(manager.inspect(&id).await?, &dirs, client, &id, &binds)?;
        if stopped.backing != backing {
            bail!("owned creation backing changed");
        }
        Ok(CreatedClient {
            stopped,
            binds,
            guard,
            transition,
        })
    })
    .await?
}

/// Consume creation authority BEFORE the first configuration boot. Ordinary
/// stopped-container CLI/start inspections never receive this authority.
/// Private client config is prepared only after unmount and before remount.
/// The Fika patch runs in the same lease-owning worker on the physical upper;
/// cancellation cannot release either lease while that mutation is in flight.
pub(crate) async fn prepare_created_client(
    manager: &ContainerManager,
    dirs: &QumaDirs,
    policy: PolicySnapshot,
    client: u32,
    physical_cores_only: bool,
    created: CreatedClient,
    patch_private_fika: impl FnOnce(&Path) -> Result<()> + Send + 'static,
) -> Result<()> {
    let CreatedClient {
        stopped,
        binds,
        guard,
        transition,
    } = created;
    transition.validate(dirs)?;
    guard.validate(dirs, client)?;
    let before = inspect_created(
        manager.inspect(&stopped.id).await?,
        dirs,
        client,
        &stopped.id,
        &binds,
    )?;
    if before != stopped {
        bail!("owned creation context changed");
    }
    let owned = dirs.clone();
    let held = guard.clone();
    let installation = transition.clone();
    tokio::task::spawn_blocking(move || {
        installation.validate(&owned)?;
        held.validate(&owned, client)?;
        owned.headless_overlay_mount(client).unmount()?;
        refuse_busy(&owned, client)?;
        super::reconcile_private_overlay(&owned, &policy, client, &held)?;
        crate::client::converge::setup_client_overlay(&owned, client, physical_cores_only)?;
        patch_private_fika(&owned.headless_upper(client))?;
        installation.validate(&owned)?;
        held.validate(&owned, client)?;
        mount_host_view(&owned, client)
    })
    .await??;
    transition.validate(dirs)?;
    guard.validate(dirs, client)?;
    let after = inspect_created(
        manager.inspect(&stopped.id).await?,
        dirs,
        client,
        &stopped.id,
        &binds,
    )?;
    if after != stopped {
        bail!("owned creation context changed during preparation");
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
pub(crate) fn test_stopped_consumer(dirs: &QumaDirs, client: u32) -> StoppedClient {
    for path in [
        dirs.headless_base.clone(),
        dirs.mod_overlay(),
        dirs.headless_upper(client),
        dirs.headless_work(client),
        dirs.headless_runtime(client),
    ] {
        std::fs::create_dir_all(path).unwrap();
    }
    let info = serde_json::from_value(serde_json::json!({
        "Id": "publication-test-consumer", "Name": format!("/fika-headless-{client}"),
        "Config": {"Labels": {"managed-by": "quma", "quma.managed-by": "quartermaster-clients", "quma.client.index": client.to_string()}},
        "State": {"Status": "exited", "Running": false, "Paused": false, "Restarting": false, "Pid": 0},
        "HostConfig": {"Binds": [format!("{}:/opt/tarkov:Z", dirs.headless_runtime(client).display())]}
    })).unwrap();
    validate_inspection(&info, dirs, client).unwrap()
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use serde_json::json;

    fn fixture() -> (
        tempfile::TempDir,
        crate::dirs::QumaDirs,
        bollard::models::ContainerInspectResponse,
    ) {
        let tmp = tempfile::tempdir().unwrap();
        let dirs = crate::dirs::QumaDirs::from_root(tmp.path().to_owned());
        for p in [
            &dirs.headless_base,
            &dirs.mod_overlay(),
            &dirs.headless_upper(1),
            &dirs.headless_work(1),
            &dirs.headless_runtime(1),
        ] {
            std::fs::create_dir_all(p).unwrap();
        }
        let bind = format!("{}:/opt/tarkov:Z", dirs.headless_runtime(1).display());
        let info = serde_json::from_value(json!({"Id":"original-id","Name":"/fika-headless-1", "Config":{"Labels":{"managed-by":"quma","quma.managed-by":"quartermaster-clients","quma.client.index":"1"}}, "State":{"Status":"exited","Running":false,"Paused":false,"Restarting":false,"Pid":0}, "HostConfig":{"Binds":[bind]}})).unwrap();
        (tmp, dirs, info)
    }

    #[test]
    fn legacy_resolved_merge_is_refused_without_creating_it() {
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
            let error = super::validate_inspection(&info, &dirs, 1).unwrap_err();
            assert!(error.to_string().contains("stopped recreation"));
            assert!(!merge.exists());
        }
    }

    #[test]
    fn absent_merge_descriptor_rejects_unsafe_aliases_and_conflicts() {
        let (_tmp, dirs, original) = fixture();
        let suffix = "overlay-containers/original-id/userdata/overlay/123/merge";
        let inspect_source = |source: &std::path::Path| {
            let mut info = original.clone();
            info.host_config.as_mut().unwrap().binds =
                Some(vec![format!("{}:/opt/tarkov:Z", source.display())]);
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
    fn canonical_host_bind_accepts_created_exited_and_matching_resolved_mounts() {
        let (_tmp, dirs, mut info) = fixture();
        super::validate_inspection(&info, &dirs, 1).unwrap();
        info.state.as_mut().unwrap().status =
            Some(serde_json::from_value(json!("created")).unwrap());
        super::validate_inspection(&info, &dirs, 1).unwrap();
        let merged = dirs.headless_runtime(1);
        info.mounts = Some(serde_json::from_value(json!([{"Type":"bind","Source":merged,"Destination":"/opt/tarkov","RW":true,"Propagation":"private"}])).unwrap());
        super::validate_inspection(&info, &dirs, 1).unwrap();
        info.mounts.as_mut().unwrap()[0].source = Some(dirs.root.to_string_lossy().into_owned());
        assert!(super::validate_inspection(&info, &dirs, 1).is_err());
    }

    #[test]
    fn normalized_native_bind_keeps_private_mode_and_propagation_checks() {
        let (_tmp, dirs, mut info) = fixture();
        let source = dirs.headless_runtime(1);
        info.host_config.as_mut().unwrap().binds = Some(vec![format!(
            "{}:/opt/tarkov:rw,Z,rprivate,nosuid,nodev,rbind",
            source.display()
        )]);
        info.mounts = Some(serde_json::from_value(json!([{"Type":"bind","Source":source,"Destination":"/opt/tarkov","Mode":"Z","RW":true,"Propagation":"rprivate"}])).unwrap());
        super::validate_inspection(&info, &dirs, 1).unwrap();
        info.mounts.as_mut().unwrap()[0].mode = Some("z".into());
        assert!(super::validate_inspection(&info, &dirs, 1).is_err());
        info.mounts.as_mut().unwrap()[0].mode = Some("Z".into());
        for propagation in [Some("rshared"), Some("shared"), None] {
            info.mounts.as_mut().unwrap()[0].propagation = propagation.map(str::to_owned);
            assert!(super::validate_inspection(&info, &dirs, 1).is_err());
        }
    }

    #[test]
    fn foreign_host_bind_is_refused_before_source_lookup() {
        let (_tmp, dirs, mut info) = fixture();
        info.host_config.as_mut().unwrap().binds = Some(vec![format!(
            "{}:/opt/tarkov:Z",
            dirs.root.join("absent-foreign-source").display()
        )]);
        let error = super::validate_inspection(&info, &dirs, 1).unwrap_err();
        assert!(error
            .to_string()
            .contains("canonical private host FUSE mergepoint"));
    }

    #[test]
    fn mount_records_reject_unknown_stacked_and_partial_views() {
        let target = std::path::Path::new("/owned/merged");
        let valid = "80 50 0:192 / /owned/merged rw - fuse.fuse-overlayfs fuse-overlayfs rw\n";
        assert_eq!(
            super::mounted_connection(valid.as_bytes(), target).unwrap(),
            Some(192)
        );
        assert_eq!(super::mounted_connection(b"", target).unwrap(), None);
        for record in [
            valid.repeat(2),
            valid.replace("fuse.fuse-overlayfs", "tmpfs"),
            valid.replace("0:192", "8:192"),
            valid.replace(" / /owned", " /subdir /owned"),
        ] {
            assert!(super::mounted_connection(record.as_bytes(), target).is_err());
        }
    }

    #[test]
    fn stopped_unmounted_inspection_is_not_start_authority() {
        let (_tmp, dirs, info) = fixture();
        super::validate_inspection(&info, &dirs, 1).unwrap();
        assert!(super::require_host_view(&dirs, 1)
            .unwrap_err()
            .to_string()
            .contains("not mounted"));
    }

    #[test]
    #[ignore = "requires rootless fuse-overlayfs and fusermount3"]
    fn native_host_proof_requires_the_actual_connection_and_preserves_backings() {
        let (tmp, dirs, info) = fixture();
        let transition = crate::server_transition::TransitionGuard::try_acquire(&dirs).unwrap();
        let guard = super::PolicyOperationGuard::acquire(&dirs, 1).unwrap();
        let before = super::backing_identities(&dirs, 1).unwrap();
        super::mount_host_view(&dirs, 1).unwrap();
        let inspected = super::validate_inspection(&info, &dirs, 1);
        let ready = super::require_host_view(&dirs, 1);
        let after = super::backing_identities(&dirs, 1);
        let connection = super::validate_host_mount(&dirs, 1);
        let wrong_connection_proven = connection.as_ref().ok().and_then(|id| *id).and_then(|id| {
            let options = dirs.headless_overlay_mount(1).mount_opts();
            Some(
                std::fs::read_dir("/proc")
                    .ok()?
                    .filter_map(Result::ok)
                    .any(|process| {
                        super::process_proves_mount(
                            &process.path(),
                            &dirs.headless_runtime(1),
                            options.as_bytes(),
                            id + 1,
                        )
                    }),
            )
        });
        if let Err(error) = dirs.headless_overlay_mount(1).unmount() {
            let preserved = tmp.keep();
            panic!(
                "native unmount failed; preserving {}: {error:#}",
                preserved.display()
            );
        }
        transition.validate(&dirs).unwrap();
        guard.validate(&dirs, 1).unwrap();
        inspected.unwrap();
        ready.unwrap();
        assert_eq!(after.unwrap(), before);
        assert!(connection.unwrap().is_some());
        assert_eq!(wrong_connection_proven, Some(false));
    }

    #[test]
    #[ignore = "requires rootless fuse-overlayfs and fusermount3"]
    fn native_two_clients_keep_private_writes_isolated() {
        use std::os::unix::fs::MetadataExt;
        let (tmp, dirs, _) = fixture();
        let transition = crate::server_transition::TransitionGuard::try_acquire(&dirs).unwrap();
        let first = super::PolicyOperationGuard::acquire(&dirs, 1).unwrap();
        let second = super::PolicyOperationGuard::acquire(&dirs, 2).unwrap();
        for path in [
            dirs.headless_upper(2),
            dirs.headless_work(2),
            dirs.headless_runtime(2),
        ] {
            std::fs::create_dir_all(path).unwrap();
        }
        std::fs::write(dirs.headless_base.join("base-only"), b"clean base").unwrap();
        std::fs::write(
            dirs.mod_overlay().join("shared-only"),
            b"shared publication",
        )
        .unwrap();
        let observed = (|| -> anyhow::Result<()> {
            super::mount_host_view(&dirs, 1)?;
            super::mount_host_view(&dirs, 2)?;
            for client in [1, 2] {
                super::require_host_view(&dirs, client)?;
                let view = dirs.headless_runtime(client);
                anyhow::ensure!(std::fs::read(view.join("base-only"))? == b"clean base");
                anyhow::ensure!(std::fs::read(view.join("shared-only"))? == b"shared publication");
            }
            std::fs::write(
                dirs.headless_runtime(1).join("shared-only"),
                b"client one override",
            )?;
            std::fs::write(
                dirs.headless_runtime(1).join("client-one-only"),
                b"private one",
            )?;
            anyhow::ensure!(
                std::fs::read(dirs.headless_runtime(2).join("shared-only"))?
                    == b"shared publication",
                "client one write leaked into client two before its own copy-up"
            );
            std::fs::write(
                dirs.headless_runtime(2).join("shared-only"),
                b"client two override",
            )?;
            std::fs::write(
                dirs.headless_runtime(2).join("client-two-only"),
                b"private two",
            )?;
            // SAFETY: getuid/getgid have no arguments or memory preconditions.
            let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
            for (client, other, sentinel, bytes, override_bytes) in [
                (
                    1,
                    2,
                    "client-one-only",
                    b"private one".as_slice(),
                    b"client one override".as_slice(),
                ),
                (
                    2,
                    1,
                    "client-two-only",
                    b"private two".as_slice(),
                    b"client two override".as_slice(),
                ),
            ] {
                for root in [dirs.headless_runtime(client), dirs.headless_upper(client)] {
                    anyhow::ensure!(std::fs::read(root.join(sentinel))? == bytes);
                    anyhow::ensure!(std::fs::read(root.join("shared-only"))? == override_bytes);
                }
                for root in [
                    dirs.headless_runtime(other),
                    dirs.headless_upper(other),
                    dirs.headless_base.clone(),
                    dirs.mod_overlay(),
                ] {
                    anyhow::ensure!(
                        !root.join(sentinel).exists(),
                        "private sentinel escaped its client"
                    );
                }
                let owner = std::fs::metadata(dirs.headless_upper(client).join(sentinel))?;
                anyhow::ensure!(
                    (owner.uid(), owner.gid()) == (uid, gid),
                    "private upper file has unexpected host ownership"
                );
            }
            anyhow::ensure!(std::fs::read(dirs.headless_base.join("base-only"))? == b"clean base");
            anyhow::ensure!(
                std::fs::read(dirs.mod_overlay().join("shared-only"))? == b"shared publication"
            );
            anyhow::ensure!(!dirs.headless_base.join("shared-only").exists());
            anyhow::ensure!(!dirs.mod_overlay().join("base-only").exists());
            Ok(())
        })();
        for client in [2, 1] {
            if let Err(error) = dirs.headless_overlay_mount(client).unmount() {
                let preserved = tmp.keep();
                panic!(
                    "native isolation unmount failed; preserving {}: {error:#}",
                    preserved.display()
                );
            }
        }
        transition.validate(&dirs).unwrap();
        first.validate(&dirs, 1).unwrap();
        second.validate(&dirs, 2).unwrap();
        observed.unwrap();
    }

    #[test]
    #[ignore = "requires rootless fuse-overlayfs and fusermount3"]
    fn native_canonical_mount_with_foreign_backing_is_refused_without_unmount() {
        let (tmp, dirs, info) = fixture();
        let transition = crate::server_transition::TransitionGuard::try_acquire(&dirs).unwrap();
        let guard = super::PolicyOperationGuard::acquire(&dirs, 1).unwrap();
        let foreign = dirs.root.join("foreign");
        let mut view = dirs.headless_overlay_mount(1);
        view.lower_dirs = vec![foreign.join("base")];
        view.upper_dir = foreign.join("upper");
        view.work_dir = foreign.join("work");
        std::fs::create_dir_all(&view.lower_dirs[0]).unwrap();
        std::fs::write(view.lower_dirs[0].join("sentinel"), b"foreign").unwrap();
        view.mount().unwrap();
        let bytes = std::fs::read(dirs.headless_runtime(1).join("sentinel"));
        let inspected = super::validate_inspection(&info, &dirs, 1);
        let still_mounted = view.is_mounted();
        if let Err(error) = view.unmount() {
            let preserved = tmp.keep();
            panic!(
                "native unmount failed; preserving {}: {error:#}",
                preserved.display()
            );
        }
        transition.validate(&dirs).unwrap();
        guard.validate(&dirs, 1).unwrap();
        assert_eq!(bytes.unwrap(), b"foreign");
        assert!(
            inspected.is_err(),
            "canonical spelling must not authorize foreign FUSE backings"
        );
        assert!(
            still_mounted.unwrap(),
            "inspection must never release an unknown mount"
        );
        assert_eq!(
            std::fs::read(view.lower_dirs[0].join("sentinel")).unwrap(),
            b"foreign"
        );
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
        for target in [
            dirs.headless_base.clone(),
            dirs.mod_overlay(),
            dirs.headless_upper(1),
            dirs.headless_work(1),
            dirs.headless_runtime(1),
        ] {
            let old = target.with_extension("old");
            std::fs::rename(&target, &old).unwrap();
            std::os::unix::fs::symlink(&old, &target).unwrap();
            assert!(super::validate_inspection(&info, &dirs, 1).is_err());
            std::fs::remove_file(&target).unwrap();
            std::fs::rename(&old, &target).unwrap();
        }
    }
}
