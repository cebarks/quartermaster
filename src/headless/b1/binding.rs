use super::*;
use crate::client::ntsync;
use crate::container::{CreateContainerOpts, SelinuxLabel, VolumeMount};
use anyhow::{bail, Context as _, Result};
use bollard::models::ContainerInspectResponse;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::{Component, Path, PathBuf};

const INSTANCE_LABEL: &str = "quma.b1.instance";
const REQUEST_LABEL: &str = "quma.b1.request";
const GAME_DEST: &str = "/opt/tarkov";
const WINE_DEST: &str = "/.wine";
const PROOF_KEY: &str = "b1_binding_request";
const CREATED_ID_KEY: &str = "b1_create_returned_id";
const CREATE_RETRY_KEY: &str = "b1_create_retry";

#[cfg(test)]
thread_local! {
    pub(crate) static BEFORE_WINE_REGISTRY_CREATE: std::cell::RefCell<
        Option<Box<dyn FnOnce(&cap_std::fs::Dir) -> Result<()>>>,
    > = const { std::cell::RefCell::new(None) };
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
struct RootIdentity {
    device: u64,
    inode: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Binding {
    pub id: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
struct RequestProof {
    index: u32,
    instance: String,
    request_hash: String,
    name: String,
    image: String,
    game_source: PathBuf,
    upper_source: PathBuf,
    work_source: PathBuf,
    wine_source: PathBuf,
    runtime_root: RootIdentity,
    upper_root: RootIdentity,
    work_root: RootIdentity,
    wine_root: RootIdentity,
    labels: BTreeMap<String, String>,
    user: Option<String>,
    network_mode: Option<String>,
    security_opt: Vec<String>,
    requested_binds: Vec<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateRetryProof {
    index: u32,
    instance: String,
    attempt_id: String,
    options_fingerprint: String,
}

fn prepare_options(dirs: &QumaDirs, index: u32, opts: &mut CreateContainerOpts) -> Result<()> {
    let binds = opts
        .volumes
        .iter()
        .map(volume_bind)
        .collect::<Result<Vec<_>>>()?;
    unique_bind_destinations(&binds)?;
    let game_source = dirs.headless_runtime(index);
    let wine_source = dirs.headless_wine_prefix(index);
    ensure!(
        opts.overlay_mounts.len() == 1,
        "B1 creation requires exactly the expected native game overlay to replace"
    );
    let native = &opts.overlay_mounts[0];
    ensure!(
        native.lower_dir == dirs.headless_base
            && native.upper_dir == dirs.headless_upper(index)
            && native.work_dir == dirs.headless_work(index),
        "B1 creation options contain an unexpected native game overlay"
    );
    for volume in &opts.volumes {
        if volume.container_path == GAME_DEST
            || volume.container_path.starts_with("/opt/tarkov/")
            || volume.container_path.starts_with("/.wine/")
        {
            bail!("B1 creation options already contain a conflicting game or Wine bind");
        }
        if volume.container_path == WINE_DEST && !is_canonical_wine(volume, &wine_source) {
            bail!("B1 creation options contain an unexpected Wine bind");
        }
    }
    opts.volumes
        .retain(|volume| volume.container_path != WINE_DEST);
    opts.overlay_mounts.clear();
    opts.volumes.push(VolumeMount {
        host_path: game_source,
        container_path: GAME_DEST.to_owned(),
        read_only: false,
        selinux: SelinuxLabel::Private,
    });
    opts.volumes.push(VolumeMount {
        host_path: wine_source,
        container_path: WINE_DEST.to_owned(),
        read_only: false,
        selinux: SelinuxLabel::Private,
    });
    Ok(())
}

fn options_fingerprint(v: &View, opts: &CreateContainerOpts) -> Result<String> {
    let attempt = v
        .bootstrap
        .as_ref()
        .context("bootstrap attempt is missing")?;
    let CreateContainerOpts {
        name,
        image,
        env,
        volumes,
        overlay_mounts,
        ports,
        labels: _,
        user,
        healthcheck,
        devices,
        security_opt,
        cpuset_cpus,
        cpuset_mems,
        network_mode,
    } = opts;
    // Exhaustive destructuring makes new Create fields require a fingerprint review.
    // Only this attempt-bound digest is persisted, never environment values.
    let options = json!({
        "index": v.index,
        "instance": v.instance,
        "attempt_id": attempt.id,
        "name": name,
        "image": image,
        "env": env,
        "volumes": volumes.iter().map(volume_bind).collect::<Result<Vec<_>>>()?,
        "overlay_mounts": overlay_mounts.iter().map(|mount| mount.to_bind_string()).collect::<Vec<_>>(),
        "ports": ports.iter().map(|port| (port.host_port, port.container_key())).collect::<Vec<_>>(),
        "labels": opts.all_labels(),
        "user": user,
        "healthcheck": healthcheck,
        "devices": devices,
        "security_opt": security_opt,
        "cpuset_cpus": cpuset_cpus,
        "cpuset_mems": cpuset_mems,
        "network_mode": network_mode,
    });
    Ok(digest(&serde_json::to_vec(&options)?))
}

pub(crate) fn prepare_retry_options(
    dirs: &QumaDirs,
    v: &View,
    opts: &mut CreateContainerOpts,
) -> Result<()> {
    let attempt = v
        .bootstrap
        .as_ref()
        .context("bootstrap attempt is missing")?;
    ensure!(
        attempt.phase == "create_pre_dispatch"
            && v.binding.is_none()
            && v.mount.is_none()
            && v.pending.is_none()
            && v.selected.is_none()
            && v.start_id.is_none()
            && v.private.is_null()
            && v.roots.get(CREATED_ID_KEY).is_none()
            && v.roots.get("b1_binding_sealed").is_none(),
        "Create retry requires an untouched pre-dispatch reservation"
    );
    ensure!(
        read_view(dirs, v.index)?.as_ref() == Some(v),
        "pre-dispatch reservation changed"
    );
    let retry: CreateRetryProof = serde_json::from_value(
        v.roots
            .get(CREATE_RETRY_KEY)
            .context("Create retry proof is missing")?
            .clone(),
    )
    .context("invalid Create retry proof")?;
    ensure!(
        retry.index == v.index && retry.instance == v.instance && retry.attempt_id == attempt.id,
        "Create retry proof belongs to another attempt"
    );
    let proof = request_proof(v)?;
    ensure!(
        proof.index == v.index && proof.instance == v.instance,
        "B1 request proof belongs to another client instance"
    );
    verify_unmounted_roots(v)?;
    prepare_options(dirs, v.index, opts)?;
    let mut labels: BTreeMap<String, String> = opts.all_labels().into_iter().collect();
    labels.insert(INSTANCE_LABEL.to_owned(), v.instance.clone());
    let request_hash = hash_request(
        opts,
        &labels,
        [
            &proof.runtime_root,
            &proof.upper_root,
            &proof.work_root,
            &proof.wine_root,
        ],
    )?;
    labels.insert(REQUEST_LABEL.to_owned(), request_hash.clone());
    opts.labels = labels.into_iter().collect();
    ensure!(
        request_hash == proof.request_hash
            && options_fingerprint(v, opts)? == retry.options_fingerprint,
        "current Create options differ from the pre-dispatch reservation; preserve the receipt and prefix"
    );
    Ok(())
}

/// Replace the native `:O` game bind with B1's already-mounted stable view.
/// The expected request is persisted into the view before ContainerManager sees it.
pub(crate) fn reserve(
    dirs: &QumaDirs,
    _base: &Path,
    v: &mut View,
    opts: &mut CreateContainerOpts,
) -> Result<()> {
    if v.index == 0 || v.index > 16 || v.binding.is_some() || v.roots.get(PROOF_KEY).is_some() {
        bail!("B1 binding reservation is not a fresh instance");
    }
    prepare_options(dirs, v.index, opts)?;
    let game_source = dirs.headless_runtime(v.index);
    let wine_source = dirs.headless_wine_prefix(v.index);
    let upper = super::upper(dirs, v.index);
    let work = super::work(dirs, v.index);
    create_fresh_roots(dirs, &game_source, &upper, &work, &wine_source)?;
    validate_roots(&dirs.headless_base, &game_source, &wine_source)?;

    let instance = v.instance.clone();
    if instance.is_empty() {
        bail!("B1 instance identity is missing");
    }
    let runtime_root = root_identity(&game_source)?;
    let upper_root = root_identity(&upper)?;
    let work_root = root_identity(&work)?;
    let wine_root = root_identity(&wine_source)?;
    let mut labels: BTreeMap<String, String> = opts.all_labels().into_iter().collect();
    labels.insert(INSTANCE_LABEL.to_owned(), instance.clone());
    let request_hash = hash_request(
        opts,
        &labels,
        [&runtime_root, &upper_root, &work_root, &wine_root],
    )?;
    labels.insert(REQUEST_LABEL.to_owned(), request_hash.clone());
    opts.labels = labels
        .iter()
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    let requested_binds = opts
        .volumes
        .iter()
        .map(volume_bind)
        .collect::<Result<Vec<_>>>()?;
    v.roots[PROOF_KEY] = serde_json::to_value(RequestProof {
        index: v.index,
        instance,
        request_hash,
        name: opts.name.clone(),
        image: opts.image.clone(),
        runtime_root,
        upper_root,
        work_root,
        wine_root,
        game_source,
        upper_source: upper,
        work_source: work,
        wine_source,
        labels,
        user: opts.user.clone(),
        network_mode: opts.network_mode.clone(),
        security_opt: opts.security_opt.clone(),
        requested_binds,
    })?;
    if let Some(attempt) = v
        .bootstrap
        .as_ref()
        .filter(|a| a.phase == "create_pre_dispatch")
    {
        let retry = CreateRetryProof {
            index: v.index,
            instance: v.instance.clone(),
            attempt_id: attempt.id.clone(),
            options_fingerprint: options_fingerprint(v, opts)?,
        };
        v.roots[CREATE_RETRY_KEY] = serde_json::to_value(retry)?;
    }
    save_view(dirs, v)?;
    Ok(())
}

/// Journal the exact Create-returned ID before verification, then seal it.
/// Neither sealing nor recovery resolves a container by its human-readable name.
pub(crate) async fn seal(ctx: Context<'_>, v: &mut View, id: &str) -> Result<()> {
    let proof = request_proof(v)?;
    if id.len() != 64 || !id.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        bail!("Container Create did not return an exact 64-character hexadecimal ID");
    }
    if proof.instance != v.instance || proof.index != v.index {
        bail!("B1 request proof belongs to a different client instance");
    }
    verify_request_proof(&proof)?;
    if let Some(recorded) = v.roots.get(CREATED_ID_KEY) {
        ensure!(
            recorded.as_str() == Some(id),
            "Create-returned ID conflicts with its saved outcome"
        );
    } else {
        v.roots[CREATED_ID_KEY] = json!(id);
        save_view(ctx.dirs, v)?;
    }
    let info = ctx.manager.inspect(id).await?;
    verify_inspect(&info, id, &proof, false)?;
    require_creation_state(&info)?;
    v.binding = Some(Binding { id: id.to_owned() });
    v.roots["b1_binding_sealed"] = json!({
        "id": id,
        "instance": proof.instance,
        "request_hash": proof.request_hash,
        "image": proof.image,
        "name": proof.name,
        "runtime_root": proof.runtime_root,
        "upper_root": proof.upper_root,
        "work_root": proof.work_root,
        "wine_root": proof.wine_root,
    });
    save_view(ctx.dirs, v)?;
    Ok(())
}

/// Recover only an exact never-started Create outcome; the caller holds T/P
/// and proves the reserved bootstrap attempt and its host mount first.
pub(crate) async fn recover_created(
    ctx: Context<'_>,
    v: &mut View,
    supplied_id: Option<&str>,
) -> Result<()> {
    ensure!(v.binding.is_none(), "client binding is already sealed");
    let proof = request_proof(v)?;
    ensure!(
        proof.instance == v.instance && proof.index == v.index,
        "B1 request proof belongs to a different client instance"
    );
    verify_request_proof(&proof)?;
    verify_private_roots(&proof)?;
    let recorded = v
        .roots
        .get(CREATED_ID_KEY)
        .map(|value| value.as_str().context("invalid recorded Create ID"))
        .transpose()?;
    if let (Some(recorded), Some(supplied)) = (recorded, supplied_id) {
        ensure!(
            recorded == supplied,
            "supplied Create ID conflicts with its saved outcome"
        );
    }
    let id = recorded
        .or(supplied_id)
        .context(
            "unrecorded Create outcome; review and supply --created-id, never clear the receipt",
        )?
        .to_owned();
    ensure!(
        id.len() == 64 && id.bytes().all(|byte| byte.is_ascii_hexdigit()),
        "Create recovery requires an exact full hexadecimal container ID"
    );
    let info = ctx.manager.inspect(&id).await?;
    verify_inspect(&info, &id, &proof, false)?;
    require_creation_state(&info)?;
    // A supplied ID is not a journaled Create return. Prove it completely before
    // seal can record it, so a bad operator argument cannot poison the receipt.
    seal(ctx, v, &id).await
}

/// Return true only for the same fully bound container while running. A
/// stopped result is false only after identity and binding have both verified.
pub(crate) async fn inspect(ctx: Context<'_>, v: &View) -> Result<bool> {
    Ok(inspect_process(ctx, v).await?.0)
}

#[cfg(test)]
tokio::task_local! {
    pub(crate) static TEST_LIVE_NTSYNC: ntsync::DeviceId;
}

pub(crate) async fn inspect_for_start(
    ctx: Context<'_>,
    v: &View,
    live: Option<ntsync::DeviceId>,
) -> Result<bool> {
    let (info, running) = inspect_with_running(ctx, v).await?;
    verify_start_mapping(ctx, &info, live)?;
    Ok(running)
}

pub(crate) async fn inspect_running_for_start(ctx: Context<'_>, v: &View) -> Result<bool> {
    let (info, running) = inspect_with_running(ctx, v).await?;
    if running {
        verify_start_mapping(ctx, &info, ntsync::DeviceId::live_ntsync())?;
    }
    Ok(running)
}

pub(crate) async fn inspect_with_running(
    ctx: Context<'_>,
    v: &View,
) -> Result<(ContainerInspectResponse, bool)> {
    let info = inspect_sealed(ctx, v).await?;
    let (running, _) = process_state(&info)?;
    Ok((info, running))
}

pub(crate) fn verify_start_mapping(
    ctx: Context<'_>,
    info: &ContainerInspectResponse,
    live: Option<ntsync::DeviceId>,
) -> Result<()> {
    #[cfg(test)]
    let live = TEST_LIVE_NTSYNC.try_with(|id| *id).ok().or(live);
    if matches!(
        ntsync::drift(info, ctx.headless()?.ntsync, live),
        Some(ntsync::Drift::Stale { .. })
    ) {
        bail!(
            "stale NTSync mapping; check the host device and, if the problem persists, \
             use the managed workflow to retire and recreate the container"
        );
    }
    Ok(())
}

pub(crate) async fn inspect_process(ctx: Context<'_>, v: &View) -> Result<(bool, Option<i64>)> {
    process_state(&inspect_sealed(ctx, v).await?)
}

async fn inspect_sealed(ctx: Context<'_>, v: &View) -> Result<ContainerInspectResponse> {
    let (binding, proof) = verify_saved_binding(v)?;
    verify_private_roots(&proof)?;
    let info = ctx.manager.inspect(&binding.id).await?;
    verify_inspect(&info, &binding.id, &proof, true)?;
    Ok(info)
}

fn process_state(info: &ContainerInspectResponse) -> Result<(bool, Option<i64>)> {
    let state = info
        .state
        .as_ref()
        .context("container inspect has no state")?;
    let running = state
        .running
        .context("container inspect did not establish running or stopped state")?;
    match state.status.as_ref().map(ToString::to_string).as_deref() {
        Some("running") if running => Ok((true, state.pid)),
        Some("created" | "exited") if !running => Ok((false, None)),
        _ => bail!("container inspect returned an ineligible or contradictory state"),
    }
}

pub(super) fn has_verified_saved_binding(v: &View) -> bool {
    verify_saved_binding(v).is_ok_and(|(binding, _)| {
        binding.id.len() == 64 && binding.id.bytes().all(|byte| byte.is_ascii_hexdigit())
    })
}

fn verify_saved_binding(v: &View) -> Result<(&Binding, RequestProof)> {
    let binding = v
        .binding
        .as_ref()
        .context("B1 container binding is not sealed")?;
    let proof = request_proof(v)?;
    let sealed = v
        .roots
        .get("b1_binding_sealed")
        .and_then(Value::as_object)
        .context("B1 sealed binding receipt is missing")?;
    if sealed.get("id").and_then(Value::as_str) != Some(binding.id.as_str())
        || sealed.get("request_hash").and_then(Value::as_str) != Some(proof.request_hash.as_str())
        || sealed.get("instance").and_then(Value::as_str) != Some(proof.instance.as_str())
        || sealed.get("runtime_root") != Some(&json!(proof.runtime_root))
        || sealed.get("upper_root") != Some(&json!(proof.upper_root))
        || sealed.get("work_root") != Some(&json!(proof.work_root))
        || sealed.get("wine_root") != Some(&json!(proof.wine_root))
    {
        bail!("B1 binding receipt does not match its request");
    }
    if proof.instance != v.instance || proof.index != v.index {
        bail!("B1 request proof belongs to a different client instance");
    }
    verify_request_proof(&proof)?;
    Ok((binding, proof))
}

fn verify_request_proof(proof: &RequestProof) -> Result<()> {
    unique_bind_destinations(&proof.requested_binds)?;
    let mut labels = proof.labels.clone();
    let stored_hash = labels
        .remove(REQUEST_LABEL)
        .context("B1 request label is missing")?;
    if stored_hash != proof.request_hash || proof_hash(proof, &labels)? != stored_hash {
        bail!("B1 request proof digest does not match its saved Create options");
    }
    Ok(())
}

fn proof_hash(proof: &RequestProof, labels: &BTreeMap<String, String>) -> Result<String> {
    let request = json!({
        "name": proof.name,
        "image": proof.image,
        "labels": labels,
        "binds": proof.requested_binds,
        "user": proof.user,
        "security_opt": proof.security_opt,
        "network_mode": proof.network_mode,
        "roots": [proof.runtime_root, proof.upper_root, proof.work_root, proof.wine_root],
    });
    Ok(digest(&serde_json::to_vec(&request)?))
}

fn request_proof(v: &View) -> Result<RequestProof> {
    v.roots
        .get(PROOF_KEY)
        .context("B1 binding request proof is missing")
        .and_then(|value| serde_json::from_value(value.clone()).context("invalid B1 binding proof"))
}

fn require_creation_state(info: &ContainerInspectResponse) -> Result<()> {
    let state = info.state.as_ref().context("Create inspect has no state")?;
    let started = state.started_at.as_deref().is_some_and(|value| {
        !matches!(
            value,
            "" | "0001-01-01T00:00:00Z" | "0001-01-01T00:00:00.000000000Z"
        )
    });
    if state.running != Some(false)
        || state.status.as_ref().map(ToString::to_string).as_deref() != Some("created")
        || state.paused == Some(true)
        || state.restarting == Some(true)
        || state.dead == Some(true)
        || state.oom_killed == Some(true)
        || state
            .error
            .as_deref()
            .is_some_and(|error| !error.is_empty())
        || state.pid.is_some_and(|pid| pid != 0)
        || started
    {
        bail!("new B1 container is not in the expected never-started created state");
    }
    Ok(())
}

fn verify_inspect(
    info: &ContainerInspectResponse,
    id: &str,
    proof: &RequestProof,
    allow_normalized: bool,
) -> Result<()> {
    let game_bind_prefix = format!("{}:{GAME_DEST}:", proof.game_source.display());
    let wine_bind_prefix = format!("{}:{WINE_DEST}:", proof.wine_source.display());
    if !proof
        .requested_binds
        .iter()
        .any(|bind| bind.starts_with(&game_bind_prefix))
        || !proof
            .requested_binds
            .iter()
            .any(|bind| bind.starts_with(&wine_bind_prefix))
    {
        bail!("B1 saved binding request does not contain the expected game and Wine roots");
    }
    if info.id.as_deref() != Some(id) {
        bail!("container inspect identity differs from the exact Create ID");
    }
    let config = info
        .config
        .as_ref()
        .context("container inspect has no config")?;
    let image_matches = match image_id(&proof.image) {
        Some(expected) => info
            .image
            .as_deref()
            .and_then(image_id)
            .is_some_and(|actual| actual.eq_ignore_ascii_case(expected)),
        None => config.image.as_deref() == Some(proof.image.as_str()),
    };
    if !image_matches {
        bail!("container image differs from the reserved B1 request");
    }
    if config.user.as_deref().unwrap_or_default() != proof.user.as_deref().unwrap_or_default() {
        bail!("container user differs from the reserved B1 request");
    }
    let labels = config
        .labels
        .as_ref()
        .context("container labels are missing")?;
    for (key, expected) in &proof.labels {
        if labels.get(key) != Some(expected) {
            bail!("container label '{key}' differs from the reserved B1 request");
        }
    }
    let host = info
        .host_config
        .as_ref()
        .context("container inspect has no host config")?;
    if host.network_mode != proof.network_mode
        || host.security_opt.as_deref().unwrap_or_default() != proof.security_opt.as_slice()
    {
        bail!("container network or security options differ from the reserved B1 request");
    }
    let binds = host
        .binds
        .as_ref()
        .context("container inspect has no host bind list")?;
    verify_binds(binds, proof, allow_normalized)?;
    Ok(())
}

fn image_id(value: &str) -> Option<&str> {
    let value = value.strip_prefix("sha256:").unwrap_or(value);
    (value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())).then_some(value)
}

fn unique_bind_destinations(binds: &[String]) -> Result<()> {
    let mut destinations = BTreeSet::new();
    for bind in binds {
        let (_, destination, _) = split_bind(bind).context("invalid B1 bind syntax")?;
        ensure!(
            destinations.insert(destination),
            "B1 bind proof contains duplicate destinations"
        );
    }
    Ok(())
}

fn verify_binds(binds: &[String], proof: &RequestProof, allow_normalized: bool) -> Result<()> {
    let expected = &proof.requested_binds;
    unique_bind_destinations(expected)?;
    unique_bind_destinations(binds)?;
    if binds.len() != expected.len() {
        bail!("container bind count differs from the reserved B1 request");
    }
    for requested in expected {
        if binds.iter().any(|observed| observed == requested) {
            continue;
        }
        if !has_qualified_normalization(binds, requested, allow_normalized) {
            bail!("container bind differs from the reserved B1 request");
        }
    }
    Ok(())
}

fn has_qualified_normalization(binds: &[String], requested: &str, allow_normalized: bool) -> bool {
    let Some((source, destination, requested_mode)) = split_bind(requested) else {
        return false;
    };
    let required: BTreeSet<_> = requested_mode
        .split(',')
        .filter(|mode| !mode.is_empty())
        .collect();
    binds.iter().any(|observed| {
        let Some((seen_source, seen_destination, mode)) = split_bind(observed) else {
            return false;
        };
        if seen_source != source || seen_destination != destination {
            return false;
        }
        let seen: BTreeSet<_> = mode.split(',').filter(|mode| !mode.is_empty()).collect();
        if (seen.contains("ro") && required.contains("rw"))
            || (seen.contains("rw") && required.contains("ro"))
            || (seen.contains("ro") && seen.contains("rw"))
            || (seen.contains("z") && seen.contains("Z"))
        {
            return false;
        }
        let retained = required.iter().all(|option| {
            seen.contains(option)
                || (allow_normalized && *option == "rw" && !seen.contains("ro"))
                || (allow_normalized
                    && matches!(*option, "z" | "Z")
                    && !seen.contains("z")
                    && !seen.contains("Z"))
        });
        retained
            && seen.iter().all(|option| {
                required.contains(option)
                    || matches!(*option, "rprivate" | "rbind" | "nosuid" | "nodev")
            })
    })
}

fn split_bind(bind: &str) -> Option<(&str, &str, &str)> {
    let mut parts = bind.splitn(3, ':');
    Some((
        parts.next()?,
        parts.next()?,
        parts.next().unwrap_or_default(),
    ))
}

/// Seed the shared minimal Wine registry only for a durably reserved B1 root.
///
/// The directory descriptor, rather than a path reopened for each operation,
/// anchors the create-new write to the exact root reserved in the request proof.
pub(crate) fn seed_wine_registry(dirs: &QumaDirs, v: &View, t: &T, p: &P) -> Result<()> {
    t.validate(dirs)?;
    p.validate(dirs, v.index)?;
    v.validate(v.index)?;
    ensure!(
        v.binding.is_none()
            && v.start_id.is_none()
            && v.mount.is_none()
            && v.pending.is_none()
            && v.roots.get(CREATED_ID_KEY).is_none()
            && v.bootstrap.as_ref().is_some_and(|attempt| matches!(
                attempt.phase.as_str(),
                "reserved" | "create_pre_dispatch"
            )),
        "B1 Wine registry seeding requires a fresh reserved unbound attempt"
    );
    ensure!(
        read_view(dirs, v.index)?.as_ref() == Some(v),
        "B1 Wine registry seeding requires the reserved view to be persisted"
    );

    let proof = request_proof(v)?;
    verify_request_proof(&proof)?;
    verify_unmounted_roots(v)?;
    let wine =
        cap_std::fs::Dir::open_ambient_dir(&proof.wine_source, cap_std::ambient_authority())?;
    let metadata = wine.dir_metadata()?;
    use cap_std::fs::MetadataExt as _;
    ensure!(
        metadata.is_dir()
            && !metadata.file_type().is_symlink()
            && metadata.dev() == proof.wine_root.device
            && metadata.ino() == proof.wine_root.inode,
        "B1 Wine root changed while opening its descriptor"
    );

    let mut options = cap_std::fs::OpenOptions::new();
    use cap_std::fs::OpenOptionsExt as _;
    options
        .write(true)
        .create_new(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    #[cfg(test)]
    BEFORE_WINE_REGISTRY_CREATE.with(|hook| {
        if let Some(hook) = hook.borrow_mut().take() {
            hook(&wine)?;
        }
        Ok::<(), anyhow::Error>(())
    })?;
    let mut registry = wine.open_with("user.reg", &options).with_context(|| {
        format!(
            "refusing to replace existing B1 Wine registry in {}",
            proof.wine_source.display()
        )
    })?;
    registry.write_all(crate::client::converge::initial_wine_registry().as_bytes())?;
    registry.sync_all()?;
    let mut directory_options = cap_std::fs::OpenOptions::new();
    directory_options
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_NONBLOCK);
    wine.open_with(".", &directory_options)?.sync_all()?;
    verify_unmounted_roots(v)?;
    let final_metadata = wine.dir_metadata()?;
    ensure!(
        final_metadata.dev() == proof.wine_root.device
            && final_metadata.ino() == proof.wine_root.inode,
        "B1 Wine root changed during registry seeding"
    );
    Ok(())
}

pub(crate) fn verify_unmounted_roots(v: &View) -> Result<()> {
    let proof = request_proof(v)?;
    verify_request_proof(&proof)?;
    ensure!(
        root_identity(&proof.game_source)? == proof.runtime_root,
        "B1 runtime root was replaced"
    );
    verify_private_roots(&proof)
}

fn verify_private_roots(proof: &RequestProof) -> Result<()> {
    for (path, expected) in [
        (proof.wine_source.as_path(), &proof.wine_root),
        (proof.upper_source.as_path(), &proof.upper_root),
        (proof.work_source.as_path(), &proof.work_root),
    ] {
        if &root_identity(path)? != expected {
            bail!("B1 private root identity changed: {}", path.display());
        }
    }
    Ok(())
}

fn root_identity(path: &Path) -> Result<RootIdentity> {
    use std::os::unix::fs::MetadataExt;
    let metadata = std::fs::symlink_metadata(path)?;
    if !metadata.file_type().is_dir() || metadata.file_type().is_symlink() {
        bail!(
            "B1 root identity is not a plain directory: {}",
            path.display()
        );
    }
    Ok(RootIdentity {
        device: metadata.dev(),
        inode: metadata.ino(),
    })
}

fn is_canonical_wine(volume: &VolumeMount, expected_source: &Path) -> bool {
    volume.container_path == WINE_DEST
        && volume.host_path == expected_source
        && !volume.read_only
        && volume.selinux.as_suffix() == ":Z"
}

fn volume_bind(volume: &VolumeMount) -> Result<String> {
    if !volume.host_path.is_absolute() || volume.host_path.to_string_lossy().contains(':') {
        bail!("B1 bind source is not representable as a Podman bind path");
    }
    Ok(volume.to_bind_string())
}

fn create_fresh_roots(
    dirs: &QumaDirs,
    game: &Path,
    upper: &Path,
    work: &Path,
    wine: &Path,
) -> Result<()> {
    let overlay_parent = dirs.overlays.join("headless");
    let runtime_parent = dirs.root.join("runtimes/headless");
    std::fs::create_dir_all(&overlay_parent)?;
    std::fs::create_dir_all(&runtime_parent)?;
    for path in [game, upper, work, wine] {
        let parent = path.parent().context("B1 root has no parent")?;
        std::fs::create_dir_all(parent)?;
        std::fs::create_dir(path).with_context(|| {
            format!(
                "B1 dedicated root already exists or cannot be created: {}",
                path.display()
            )
        })?;
        let metadata = std::fs::symlink_metadata(path)?;
        if !metadata.file_type().is_dir() || metadata.file_type().is_symlink() {
            bail!(
                "B1 dedicated root is not a plain directory: {}",
                path.display()
            );
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if std::fs::metadata(upper)?.dev() != std::fs::metadata(work)?.dev() {
            bail!("B1 upper and work roots must share a filesystem");
        }
    }
    Ok(())
}

fn validate_roots(base: &Path, game: &Path, wine: &Path) -> Result<()> {
    if !base.is_absolute() || !game.is_absolute() || !wine.is_absolute() {
        bail!("B1 game and private roots must be absolute");
    }
    let base = lexical(base)?;
    let game = lexical(game)?;
    let wine = lexical(wine)?;
    if overlaps(&base, &game) || overlaps(&game, &wine) || overlaps(&base, &wine) {
        bail!("B1 game, private view and Wine roots must not overlap");
    }
    Ok(())
}

fn lexical(path: &Path) -> Result<PathBuf> {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::RootDir => out.push("/"),
            Component::Normal(part) => out.push(part),
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    bail!("B1 root contains an escaping parent component");
                }
            }
            Component::Prefix(_) => bail!("B1 root has an unsupported path prefix"),
        }
    }
    Ok(out)
}

fn overlaps(left: &Path, right: &Path) -> bool {
    left.starts_with(right) || right.starts_with(left)
}

fn hash_request(
    opts: &CreateContainerOpts,
    labels: &BTreeMap<String, String>,
    roots: [&RootIdentity; 4],
) -> Result<String> {
    let binds = opts
        .volumes
        .iter()
        .map(volume_bind)
        .collect::<Result<Vec<_>>>()?;
    let request = json!({
        "name": opts.name,
        "image": opts.image,
        "labels": labels,
        "binds": binds,
        "user": opts.user,
        "security_opt": opts.security_opt,
        "network_mode": opts.network_mode,
        "roots": roots,
    });
    Ok(digest(&serde_json::to_vec(&request)?))
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    pub(in crate::headless::b1) fn set_sealed_binding(view: &mut View, id: &str) {
        let mut proof = RequestProof {
            index: view.index,
            instance: view.instance.clone(),
            ..proof()
        };
        proof
            .labels
            .insert(INSTANCE_LABEL.into(), proof.instance.clone());
        proof.request_hash = proof_hash(&proof, &proof.labels).unwrap();
        proof
            .labels
            .insert(REQUEST_LABEL.into(), proof.request_hash.clone());
        view.binding = Some(Binding { id: id.to_owned() });
        view.roots[PROOF_KEY] = json!(proof);
        view.roots[CREATED_ID_KEY] = json!(id);
        view.roots["b1_binding_sealed"] = json!({
            "id": id,
            "instance": proof.instance,
            "request_hash": proof.request_hash,
            "image": proof.image,
            "name": proof.name,
            "runtime_root": proof.runtime_root,
            "upper_root": proof.upper_root,
            "work_root": proof.work_root,
            "wine_root": proof.wine_root,
        });
    }

    fn proof() -> RequestProof {
        RequestProof {
            index: 1,
            instance: "instance-token".into(),
            request_hash: "request-digest".into(),
            name: "fika-headless-1".into(),
            image: "headless:test".into(),
            game_source: PathBuf::from("/quma/runtimes/headless/client-1"),
            wine_source: PathBuf::from("/quma/overlays/headless/client-1/wine-prefix"),
            upper_source: PathBuf::from("/quma/overlays/headless/client-1/b1/upper"),
            work_source: PathBuf::from("/quma/overlays/headless/client-1/b1/work"),
            runtime_root: RootIdentity {
                device: 1,
                inode: 2,
            },
            upper_root: RootIdentity {
                device: 1,
                inode: 3,
            },
            work_root: RootIdentity {
                device: 1,
                inode: 4,
            },
            wine_root: RootIdentity {
                device: 1,
                inode: 5,
            },
            labels: BTreeMap::new(),
            user: None,
            network_mode: Some("host".into()),
            security_opt: vec![],
            requested_binds: vec![
                "/quma/runtimes/headless/client-1:/opt/tarkov:rw,Z".into(),
                "/quma/overlays/headless/client-1/wine-prefix:/.wine:rw,Z".into(),
            ],
        }
    }

    fn inspect_for(p: &RequestProof) -> ContainerInspectResponse {
        serde_json::from_value(json!({
            "Id": "a".repeat(64),
            "Image": "f".repeat(64),
            "Config": {"Image": p.image, "User": "", "Labels": p.labels},
            "HostConfig": {"Binds": p.requested_binds, "NetworkMode": p.network_mode, "SecurityOpt": p.security_opt},
            "State": {"Status": "created", "Running": false}
        })).unwrap()
    }

    #[test]
    fn b1_binding_accepts_pinned_image_id_with_podman_display_alias() {
        for prefix in ["", "sha256:"] {
            let p = RequestProof {
                image: format!("{prefix}{}", "f".repeat(64)),
                ..proof()
            };
            let mut info = inspect_for(&p);
            info.config.as_mut().unwrap().image = Some("ghcr.io/example/headless:latest".into());
            verify_inspect(&info, &"a".repeat(64), &p, false).unwrap();
        }
    }

    #[test]
    fn b1_binding_rejects_wrong_content_id_even_if_display_name_matches() {
        let p = RequestProof {
            image: "e".repeat(64),
            ..proof()
        };
        let info = inspect_for(&p);
        assert!(verify_inspect(&info, &"a".repeat(64), &p, false).is_err());
    }

    #[test]
    fn b1_binding_accepts_podman_restrictive_bind_flags_at_creation() {
        let p = proof();
        let observed = [
            format!("{},rprivate,nosuid,nodev,rbind", p.requested_binds[0]),
            format!("{},rprivate,rbind", p.requested_binds[1]),
        ];
        verify_binds(&observed, &p, false).unwrap();
    }

    #[test]
    fn b1_review_bootstrap_duplicate_requested_binds_cannot_hide_an_extra_observation() {
        let mut p = proof();
        let extra = "/quma/operator-data:/operator-data:rw,Z".to_owned();
        p.requested_binds.extend([extra.clone(), extra]);
        for allow_normalized in [false, true] {
            let mut info = inspect_for(&p);
            let binds = info.host_config.as_mut().unwrap().binds.as_mut().unwrap();
            *binds.last_mut().unwrap() = "/quma/unrequested:/unrequested:rw,Z".into();
            if allow_normalized {
                for bind in binds {
                    *bind = format!("{bind},rprivate,rbind");
                }
            }
            assert!(
                verify_inspect(&info, &"a".repeat(64), &p, allow_normalized).is_err(),
                "one observed bind satisfied two requested binds (normalized={allow_normalized})"
            );
        }
    }

    #[test]
    fn b1_review_bootstrap_reservation_rejects_duplicate_other_bind_requests() {
        let root = tempfile::tempdir().unwrap();
        let dirs = QumaDirs::from_root(root.path().into());
        let mut view = View::new(1);
        let volume = || VolumeMount {
            host_path: root.path().join("operator-data"),
            container_path: "/operator-data".into(),
            read_only: false,
            selinux: SelinuxLabel::Private,
        };
        let mut opts = CreateContainerOpts {
            name: "fika-headless-1".into(),
            image: "headless:test".into(),
            env: vec![],
            volumes: vec![volume(), volume()],
            overlay_mounts: vec![crate::container::OverlayMount {
                lower_dir: dirs.headless_base.clone(),
                upper_dir: dirs.headless_upper(1),
                work_dir: dirs.headless_work(1),
            }],
            ports: vec![],
            labels: vec![],
            user: None,
            healthcheck: None,
            devices: vec![],
            security_opt: vec![],
            cpuset_cpus: None,
            cpuset_mems: None,
            network_mode: None,
        };
        assert!(
            reserve(&dirs, &dirs.headless_base, &mut view, &mut opts).is_err(),
            "duplicate non-game/Wine binds reached the durable request proof"
        );
    }

    #[test]
    fn b1_review_bootstrap_retry_requires_full_options_original_roots_and_attempt() {
        use std::fs;

        let root = tempfile::tempdir().unwrap();
        let dirs = QumaDirs::from_root(root.path().into());
        let config = crate::config::Config::default();
        let headless = crate::config::HeadlessConfig {
            ntsync: false,
            ..Default::default()
        };
        let mut original = crate::client::converge::client_create_options(
            &dirs,
            &config,
            &headless,
            1,
            "profile-1",
            false,
            &crate::numa::NumaTopology::empty(),
        )
        .unwrap();
        original
            .env
            .push(("TEST_CREDENTIAL".into(), "do-not-persist-this-value".into()));
        let mut view = View::new(1);
        view.bootstrap = Some(super::super::bootstrap::Attempt {
            id: token(),
            phase: "create_pre_dispatch".into(),
        });
        let mut reserved = original.clone();
        reserve(&dirs, &dirs.headless_base, &mut view, &mut reserved).unwrap();
        let receipt = client_dir(&dirs, 1).join("view.json");
        let before = fs::read(&receipt).unwrap();
        assert!(!String::from_utf8(before.clone())
            .unwrap()
            .contains("do-not-persist-this-value"));
        prepare_retry_options(&dirs, &view, &mut original.clone()).unwrap();
        let changes: &[(&str, fn(&mut CreateContainerOpts))] = &[
            ("name", |o| o.name.push_str("-changed")),
            ("image", |o| o.image.push_str("-changed")),
            ("environment", |o| o.env[0].1.push_str("-changed")),
            ("volume", |o| o.volumes[0].read_only = true),
            ("overlay", |o| o.overlay_mounts[0].upper_dir.push("changed")),
            ("ports", |o| {
                o.ports.push(crate::container::PortMapping {
                    host_port: 9000,
                    container_port: 9000,
                    protocol: crate::container::Protocol::Udp,
                })
            }),
            ("labels", |o| {
                o.labels.push(("changed".into(), "true".into()))
            }),
            ("user", |o| o.user = Some("1234".into())),
            ("healthcheck", |o| o.healthcheck = Some(Default::default())),
            ("devices", |o| {
                o.devices.push(bollard::models::DeviceMapping {
                    path_on_host: Some("/dev/changed".into()),
                    path_in_container: Some("/dev/changed".into()),
                    cgroup_permissions: Some("rwm".into()),
                })
            }),
            ("security", |o| {
                o.security_opt.push("no-new-privileges".into())
            }),
            ("cpus", |o| o.cpuset_cpus = Some("0".into())),
            ("memory nodes", |o| o.cpuset_mems = Some("0".into())),
            ("network", |o| o.network_mode = None),
        ];
        for (field, change) in changes {
            let mut changed = original.clone();
            change(&mut changed);
            assert!(
                prepare_retry_options(&dirs, &view, &mut changed).is_err(),
                "changed {field} was accepted for retry"
            );
            assert_eq!(fs::read(&receipt).unwrap(), before);
        }
        for path in [
            dirs.headless_runtime(1),
            upper(&dirs, 1),
            work(&dirs, 1),
            dirs.headless_wine_prefix(1),
        ] {
            fs::write(path.join("sentinel"), b"reserved private bytes").unwrap();
            let retained = path.with_extension("retained");
            fs::rename(&path, &retained).unwrap();
            fs::create_dir(&path).unwrap();
            assert!(prepare_retry_options(&dirs, &view, &mut original.clone()).is_err());
            assert_eq!(fs::read(&receipt).unwrap(), before);
            assert_eq!(
                fs::read(retained.join("sentinel")).unwrap(),
                b"reserved private bytes"
            );
            assert!(!path.join("sentinel").exists());
            fs::remove_dir(&path).unwrap();
            fs::rename(retained, path).unwrap();
        }
        view.bootstrap.as_mut().unwrap().id = token();
        save_view(&dirs, &view).unwrap();
        let changed_attempt = fs::read(&receipt).unwrap();
        assert!(prepare_retry_options(&dirs, &view, &mut original.clone()).is_err());
        assert_eq!(fs::read(receipt).unwrap(), changed_attempt);
    }

    #[test]
    fn b1_binding_rejects_unsafe_bind_normalization() {
        let p = proof();
        for mode in [
            "rw,Z,rshared",
            "rw,Z,rslave",
            "ro,Z",
            "rw,z",
            "rw,Z,unknown",
        ] {
            let observed = [
                format!("{}:/opt/tarkov:{mode}", p.game_source.display()),
                p.requested_binds[1].clone(),
            ];
            assert!(
                verify_binds(&observed, &p, false).is_err(),
                "accepted {mode}"
            );
        }
        let mut readonly = p.clone();
        readonly.requested_binds[0] = format!("{}:/opt/tarkov:ro,Z", p.game_source.display());
        let writable = [
            format!("{}:/opt/tarkov:rw", p.game_source.display()),
            p.requested_binds[1].clone(),
        ];
        assert!(
            verify_binds(&writable, &readonly, true).is_err(),
            "read-only bind became writable"
        );
    }

    fn reserved_binding_view(dirs: &QumaDirs) -> View {
        let mut view = View::new(1);
        let mut opts = CreateContainerOpts {
            name: "fika-headless-1".into(),
            image: "e".repeat(64),
            env: vec![],
            volumes: vec![],
            overlay_mounts: vec![crate::container::OverlayMount {
                lower_dir: dirs.headless_base.clone(),
                upper_dir: dirs.headless_upper(1),
                work_dir: dirs.headless_work(1),
            }],
            ports: vec![],
            labels: vec![],
            user: None,
            healthcheck: None,
            devices: vec![],
            security_opt: vec![],
            cpuset_cpus: None,
            cpuset_mems: None,
            network_mode: None,
        };
        reserve(dirs, &dirs.headless_base, &mut view, &mut opts).unwrap();
        view
    }

    #[tokio::test]
    async fn b1_binding_inspect_for_start_refuses_only_enabled_stale_ntsync() {
        use crate::client::ntsync::DeviceId;
        use wiremock::{
            matchers::{method, path_regex},
            Mock, MockServer, ResponseTemplate,
        };

        let server = MockServer::start().await;
        let root = tempfile::tempdir().unwrap();
        let dirs = QumaDirs::from_root(root.path().into());
        let manager = crate::container::tests::manager(&server.uri());
        let db = parking_lot::Mutex::new(crate::db::Database::open_in_memory().unwrap());
        let spt = crate::spt::server::SptClient::new("127.0.0.1", 6969).unwrap();
        let mut config = crate::config::Config::default();
        config.headless = Some(crate::config::HeadlessConfig {
            immutable_generations: true,
            ntsync: true,
            ..Default::default()
        });
        let ctx = Context {
            dirs: &dirs,
            manager: &manager,
            db: &db,
            spt: &spt,
            config: &config,
        };
        let mut view = reserved_binding_view(&dirs);
        let proof = request_proof(&view).unwrap();
        let id = "a".repeat(64);
        let mut info = inspect_for(&proof);
        info.image = Some(proof.image);
        let response =
            std::sync::Arc::new(parking_lot::Mutex::new(serde_json::to_value(info).unwrap()));
        let inspect_response = response.clone();
        Mock::given(method("GET"))
            .and(path_regex(format!(r"/containers/{id}/json$")))
            .respond_with(move |_: &wiremock::Request| {
                ResponseTemplate::new(200).set_body_json(inspect_response.lock().clone())
            })
            .mount(&server)
            .await;
        seal(ctx, &mut view, &id).await.unwrap();

        let live = Some(DeviceId::of(Path::new("/dev/null")).unwrap());
        assert!(!inspect_for_start(ctx, &view, live).await.unwrap()); // Unknown list.
        response.lock()["HostConfig"]["Devices"] = json!([{
            "PathOnHost": "/dev/null",
            "PathInContainer": "/dev/null",
            "CgroupPermissions": "rwm"
        }]);
        assert!(!inspect_for_start(ctx, &view, live).await.unwrap()); // Missing mapping.
        response.lock()["HostConfig"]["Devices"][0]["PathInContainer"] = json!("/dev/ntsync");
        assert!(!inspect_for_start(ctx, &view, live).await.unwrap()); // Correct mapping.
        response.lock()["HostConfig"]["Devices"][0]["PathOnHost"] = json!("/dev/zero");
        assert!(!inspect(ctx, &view).await.unwrap());
        assert!(!inspect_for_start(ctx, &view, None).await.unwrap());

        let mut disabled = config.clone();
        disabled.headless.as_mut().unwrap().ntsync = false;
        let disabled_ctx = Context {
            config: &disabled,
            ..ctx
        };
        assert!(!inspect_for_start(disabled_ctx, &view, live).await.unwrap());

        let error = inspect_for_start(ctx, &view, live)
            .await
            .expect_err("Start must refuse an enabled, stale NTSync mapping")
            .to_string();
        assert!(error.contains("NTSync"), "{error}");
        assert!(error.to_ascii_lowercase().contains("retire"), "{error}");
    }

    #[tokio::test]
    async fn b1_binding_journals_and_recovers_exact_create_outcomes() {
        use wiremock::{
            matchers::{method, path_regex},
            Mock, MockServer, ResponseTemplate,
        };
        let server = MockServer::start().await;
        let root = tempfile::tempdir().unwrap();
        let dirs = QumaDirs::from_root(root.path().into());
        let manager = crate::container::tests::manager(&server.uri());
        let db = parking_lot::Mutex::new(crate::db::Database::open_in_memory().unwrap());
        let spt = crate::spt::server::SptClient::new("127.0.0.1", 6969).unwrap();
        let config = crate::config::Config::default();
        let ctx = super::super::Context {
            dirs: &dirs,
            manager: &manager,
            db: &db,
            spt: &spt,
            config: &config,
        };
        let mut view = reserved_binding_view(&dirs);
        let proof = request_proof(&view).unwrap();
        let id = "a".repeat(64);
        let mut info = inspect_for(&proof);
        info.image = Some("f".repeat(64));
        let response =
            std::sync::Arc::new(parking_lot::Mutex::new(serde_json::to_value(info).unwrap()));
        let inspect_response = response.clone();
        Mock::given(method("GET"))
            .and(path_regex(format!(r"/containers/{id}/json$")))
            .respond_with(move |_: &wiremock::Request| {
                ResponseTemplate::new(200).set_body_json(inspect_response.lock().clone())
            })
            .mount(&server)
            .await;
        let error = seal(ctx, &mut view, &id).await.unwrap_err().to_string();
        assert!(error.contains("container image differs"), "{error}");
        let saved = read_view(&dirs, 1).unwrap().unwrap();
        assert!(saved.binding.is_none());
        assert_eq!(
            saved
                .roots
                .get("b1_create_returned_id")
                .and_then(Value::as_str),
            Some(id.as_str()),
            "Create-returned ID must survive a failed seal"
        );
        response.lock()["Image"] = json!(proof.image);
        response.lock()["Config"]["Image"] = json!("ghcr.io/example/headless:latest");
        for legacy in [false, true] {
            let mut pending = saved.clone();
            if legacy {
                // Model the durable bytes written before Create-ID journaling existed.
                pending
                    .roots
                    .as_object_mut()
                    .unwrap()
                    .remove(CREATED_ID_KEY);
            }
            save_view(&dirs, &pending).unwrap();
            let before = std::fs::read(client_dir(&dirs, 1).join("view.json")).unwrap();
            let wrong_id = "b".repeat(64);
            assert!(recover_created(ctx, &mut pending, Some(&wrong_id))
                .await
                .is_err());
            assert_eq!(
                std::fs::read(client_dir(&dirs, 1).join("view.json")).unwrap(),
                before,
                "invalid supplied ID poisoned the durable receipt"
            );
            for state in [
                json!({"Status":"running","Running":true}),
                json!({"Status":"created","Running":false,"StartedAt":"2026-12-15T12:00:00Z"}),
                json!({"Status":"created","Running":false,"Pid":42}),
                json!({"Status":"created","Running":false,"Paused":true}),
                json!({"Status":"created","Running":false,"Dead":true}),
                json!({"Status":"created","Running":false,"OOMKilled":true}),
                json!({"Status":"created","Running":false,"Error":"OCI runtime failure"}),
            ] {
                response.lock()["State"] = state;
                assert!(recover_created(ctx, &mut pending, Some(&id)).await.is_err());
                assert_eq!(
                    std::fs::read(client_dir(&dirs, 1).join("view.json")).unwrap(),
                    before
                );
            }
            response.lock()["State"] =
                json!({"Status":"created","Running":false,"StartedAt":"0001-01-01T00:00:00Z"});
            let original_labels = response.lock()["Config"]["Labels"].clone();
            response.lock()["Config"]["Labels"][INSTANCE_LABEL] = json!("foreign-instance");
            assert!(recover_created(ctx, &mut pending, Some(&id)).await.is_err());
            assert_eq!(
                std::fs::read(client_dir(&dirs, 1).join("view.json")).unwrap(),
                before
            );
            response.lock()["Config"]["Labels"] = original_labels;
            let original_upper = proof.upper_source.with_file_name("saved-upper");
            std::fs::rename(&proof.upper_source, &original_upper).unwrap();
            std::fs::create_dir(&proof.upper_source).unwrap();
            assert!(recover_created(ctx, &mut pending, Some(&id)).await.is_err());
            assert_eq!(
                std::fs::read(client_dir(&dirs, 1).join("view.json")).unwrap(),
                before
            );
            std::fs::remove_dir(&proof.upper_source).unwrap();
            std::fs::rename(&original_upper, &proof.upper_source).unwrap();
            if legacy {
                assert!(recover_created(ctx, &mut pending, None).await.is_err());
            }
            recover_created(ctx, &mut pending, legacy.then_some(id.as_str()))
                .await
                .unwrap();
            assert_eq!(pending.binding.as_ref().unwrap().id, id);
            assert_eq!(
                read_view(&dirs, 1).unwrap().unwrap().binding.unwrap().id,
                id
            );
        }
        assert!(
            server
                .received_requests()
                .await
                .unwrap()
                .iter()
                .all(|request| request.method == "GET"),
            "binding recovery must not Create, Start, Stop or resolve by name"
        );
    }

    #[test]
    fn b1_binding_accepts_and_replaces_the_existing_canonical_wine_request() {
        let wine = VolumeMount {
            host_path: PathBuf::from("/quma/overlays/headless/client-1/wine-prefix"),
            container_path: WINE_DEST.into(),
            read_only: false,
            selinux: SelinuxLabel::Private,
        };
        assert!(is_canonical_wine(&wine, &proof().wine_source));
        let wrong_source = VolumeMount {
            host_path: PathBuf::from("/foreign/wine"),
            ..wine.clone()
        };
        assert!(!is_canonical_wine(&wrong_source, &proof().wine_source));
    }

    #[test]
    fn b1_binding_accepts_exact_requested_binds() {
        let p = proof();
        verify_binds(&p.requested_binds, &p, false).unwrap();
    }

    #[test]
    fn b1_binding_allows_same_id_normalization_only_with_saved_request_proof() {
        let p = proof();
        let normalized = [
            "/quma/runtimes/headless/client-1:/opt/tarkov:rw".into(),
            "/quma/overlays/headless/client-1/wine-prefix:/.wine:".into(),
        ];
        verify_binds(&normalized, &p, true).unwrap();
        assert!(verify_binds(&normalized, &p, false).is_err());
    }

    #[test]
    fn b1_binding_rejects_wrong_source_extra_or_missing_bind() {
        let p = proof();
        let wrong = [
            "/foreign/view:/opt/tarkov:rw,Z".into(),
            p.requested_binds[1].clone(),
        ];
        assert!(verify_binds(&wrong, &p, true).is_err());
        assert!(verify_binds(&p.requested_binds[..1], &p, true).is_err());
    }

    #[test]
    fn b1_binding_rejects_overlapping_view_roots() {
        assert!(validate_roots(
            Path::new("/game"),
            Path::new("/game/runtime"),
            Path::new("/wine"),
        )
        .is_err());
    }

    async fn reserved_seed_fixture() -> (tempfile::TempDir, QumaDirs, View, T, P) {
        let root = tempfile::tempdir().unwrap();
        let dirs = QumaDirs::from_root(root.path().into());
        std::fs::create_dir_all(&dirs.headless_base).unwrap();
        let mut view = View::new(1);
        view.bootstrap = Some(super::super::bootstrap::Attempt {
            id: token(),
            phase: "reserved".into(),
        });
        let mut opts = CreateContainerOpts {
            name: "fika-headless-1".into(),
            image: "headless:test".into(),
            env: vec![],
            volumes: vec![],
            overlay_mounts: vec![crate::container::OverlayMount {
                lower_dir: dirs.headless_base.clone(),
                upper_dir: dirs.headless_upper(1),
                work_dir: dirs.headless_work(1),
            }],
            ports: vec![],
            labels: vec![],
            user: None,
            healthcheck: None,
            devices: vec![],
            security_opt: vec![],
            cpuset_cpus: None,
            cpuset_mems: None,
            network_mode: None,
        };
        reserve(&dirs, &dirs.headless_base, &mut view, &mut opts).unwrap();
        save_view(&dirs, &view).unwrap();
        let t = crate::server_transition::acquire(&dirs).await.unwrap();
        let p = std::sync::Arc::new(
            crate::headless::exclusions::PolicyOperationGuard::acquire(&dirs, 1).unwrap(),
        );
        (root, dirs, view, t, p)
    }

    #[tokio::test]
    async fn b1_seed_refuses_foreign_transition_authority_before_writing() {
        let (_root_a, dirs_a, _view_a, t_a, p_a) = reserved_seed_fixture().await;
        let (_root_b, dirs_b, view_b, _t_b, _p_b) = reserved_seed_fixture().await;

        let error = seed_wine_registry(&dirs_b, &view_b, &t_a, &p_a)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("transition guard belongs to another installation"),
            "unexpected refusal: {error}"
        );
        assert!(!dirs_a.headless_wine_prefix(1).join("user.reg").exists());
        assert!(!dirs_b.headless_wine_prefix(1).join("user.reg").exists());
    }

    #[tokio::test]
    async fn b1_seed_refuses_wrong_client_policy_authority_before_writing() {
        let (_root, dirs, mut view, t, p) = reserved_seed_fixture().await;
        view.index = 2;

        let error = seed_wine_registry(&dirs, &view, &t, &p)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("policy operation guard belongs to another client"),
            "unexpected refusal: {error}"
        );
        assert!(!dirs.headless_wine_prefix(1).join("user.reg").exists());
        assert!(!dirs.headless_wine_prefix(2).join("user.reg").exists());
    }

    #[tokio::test]
    async fn b1_seed_refuses_view_that_differs_from_persisted_reservation() {
        let (_root, dirs, mut view, t, p) = reserved_seed_fixture().await;
        let registry = dirs.headless_wine_prefix(1).join("user.reg");
        let sentinel = b"persisted reservation sentinel\n";
        std::fs::write(&registry, sentinel).unwrap();
        view.bootstrap.as_mut().unwrap().id = token();

        let error = seed_wine_registry(&dirs, &view, &t, &p)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("requires the reserved view to be persisted"),
            "unexpected refusal: {error}"
        );
        assert_eq!(std::fs::read(registry).unwrap(), sentinel);
    }

    #[tokio::test]
    async fn b1_seed_refuses_existing_registry_without_changing_its_bytes() {
        let (_root, dirs, view, t, p) = reserved_seed_fixture().await;
        let registry = dirs.headless_wine_prefix(1).join("user.reg");
        let before = b"operator registry bytes\n";
        std::fs::write(&registry, before).unwrap();

        assert!(seed_wine_registry(&dirs, &view, &t, &p).is_err());
        assert_eq!(std::fs::read(registry).unwrap(), before);
    }

    #[tokio::test]
    async fn b1_seed_refuses_symlink_destination_without_touching_sentinel() {
        use std::os::unix::fs::symlink;

        let (root, dirs, view, t, p) = reserved_seed_fixture().await;
        let sentinel = root.path().join("sentinel.reg");
        let sentinel_bytes = b"outside registry sentinel\n";
        std::fs::write(&sentinel, sentinel_bytes).unwrap();
        symlink(&sentinel, dirs.headless_wine_prefix(1).join("user.reg")).unwrap();

        assert!(seed_wine_registry(&dirs, &view, &t, &p).is_err());
        assert_eq!(std::fs::read(sentinel).unwrap(), sentinel_bytes);
    }

    #[tokio::test]
    async fn b1_seed_refuses_replaced_root_and_nonfresh_attempt_before_writing() {
        let (_root, dirs, mut view, t, p) = reserved_seed_fixture().await;
        let wine = dirs.headless_wine_prefix(1);
        let moved = wine.with_extension("original");
        std::fs::rename(&wine, &moved).unwrap();
        std::fs::create_dir(&wine).unwrap();

        assert!(seed_wine_registry(&dirs, &view, &t, &p).is_err());
        assert!(!wine.join("user.reg").exists());

        std::fs::remove_dir(&wine).unwrap();
        std::fs::rename(&moved, &wine).unwrap();
        view.start_id = Some("attempted-start".into());
        assert!(seed_wine_registry(&dirs, &view, &t, &p).is_err());
        assert!(!wine.join("user.reg").exists());
    }
}
