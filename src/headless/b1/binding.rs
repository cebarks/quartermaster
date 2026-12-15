use super::*;
use crate::container::{CreateContainerOpts, SelinuxLabel, VolumeMount};
use anyhow::{bail, Context as _, Result};
use bollard::models::ContainerInspectResponse;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};

const INSTANCE_LABEL: &str = "quma.b1.instance";
const REQUEST_LABEL: &str = "quma.b1.request";
const GAME_DEST: &str = "/opt/tarkov";
const WINE_DEST: &str = "/.wine";
const PROOF_KEY: &str = "b1_binding_request";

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
    let game_source = dirs.headless_runtime(v.index);
    let wine_source = dirs.headless_wine_prefix(v.index);
    let upper = super::upper(dirs, v.index);
    let work = super::work(dirs, v.index);
    // Establish every dedicated root before validating the requested bind. The
    // nested installation's QumaDirs path is authoritative, never install_dir.
    create_fresh_roots(dirs, &game_source, &upper, &work, &wine_source)?;
    validate_roots(&dirs.headless_base, &game_source, &wine_source)?;

    if opts.overlay_mounts.len() != 1 {
        bail!("B1 creation requires exactly the expected native game overlay to replace");
    }
    let native = &opts.overlay_mounts[0];
    if native.lower_dir != dirs.headless_base
        || native.upper_dir != dirs.headless_upper(v.index)
        || native.work_dir != dirs.headless_work(v.index)
    {
        bail!("B1 creation options contain an unexpected native game overlay");
    }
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
        host_path: game_source.clone(),
        container_path: GAME_DEST.to_owned(),
        read_only: false,
        selinux: SelinuxLabel::Private,
    });
    opts.volumes.push(VolumeMount {
        host_path: wine_source.clone(),
        container_path: WINE_DEST.to_owned(),
        read_only: false,
        selinux: SelinuxLabel::Private,
    });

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
    save_view(dirs, v)?;
    Ok(())
}

/// Seal only the ID returned by this Create invocation and the exact inspect
/// result for that ID. It does not resolve the container by its human-readable name.
pub(crate) async fn seal(ctx: Context<'_>, v: &mut View, id: &str) -> Result<()> {
    let proof = request_proof(v)?;
    if id.len() != 64 || !id.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        bail!("Container Create did not return an exact 64-character hexadecimal ID");
    }
    if proof.instance != v.instance || proof.index != v.index {
        bail!("B1 request proof belongs to a different client instance");
    }
    verify_request_proof(&proof)?;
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

/// Return true only for the same fully bound container while running. A
/// stopped result is false only after identity and binding have both verified.
pub(crate) async fn inspect(ctx: Context<'_>, v: &View) -> Result<bool> {
    Ok(inspect_process(ctx, v).await?.0)
}

pub(crate) async fn inspect_process(ctx: Context<'_>, v: &View) -> Result<(bool, Option<i64>)> {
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
    verify_private_roots(&proof)?;
    let info = ctx.manager.inspect(&binding.id).await?;
    verify_inspect(&info, &binding.id, &proof, true)?;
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

fn verify_request_proof(proof: &RequestProof) -> Result<()> {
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
    if state.running != Some(false)
        || state.status.as_ref().map(ToString::to_string).as_deref() != Some("created")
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
    if config.image.as_deref() != Some(proof.image.as_str()) {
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

fn verify_binds(binds: &[String], proof: &RequestProof, allow_normalized: bool) -> Result<()> {
    let expected = &proof.requested_binds;
    if binds.len() != expected.len() {
        bail!("container bind count differs from the reserved B1 request");
    }
    for requested in expected {
        if binds.iter().any(|observed| observed == requested) {
            continue;
        }
        if !allow_normalized || !has_qualified_normalization(binds, requested) {
            bail!("container bind differs from the reserved B1 request");
        }
    }
    Ok(())
}

fn has_qualified_normalization(binds: &[String], requested: &str) -> bool {
    let Some((source, destination, _)) = split_bind(requested) else {
        return false;
    };
    binds.iter().any(|observed| {
        let Some((seen_source, seen_destination, mode)) = split_bind(observed) else {
            return false;
        };
        seen_source == source && seen_destination == destination && matches!(mode, "rw" | "")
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
mod tests {
    use super::*;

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
}
