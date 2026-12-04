use crate::config::{Config, HeadlessConfig};
use crate::container::{ContainerManager, CreateContainerOpts, SelinuxLabel, VolumeMount};
use crate::forge::client::ForgeClient;
use crate::numa::NumaTopology;
use crate::spt::profiles;
use crate::spt::server::SptClient;
use anyhow::{bail, Context, Result};
use bollard::models::DeviceMapping;
use std::collections::HashSet;
use std::path::Path;

use crate::dirs::QumaDirs;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock};

use parking_lot::Mutex;
use tracing::{debug, info, warn};

struct ConvergingGuard(Arc<AtomicBool>);

impl Drop for ConvergingGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// Shared context for convergence operations, avoiding long argument lists.
pub struct ConvergeContext<'a> {
    pub container_mgr: &'a ContainerManager,
    pub headless_config: &'a HeadlessConfig,
    pub config: &'a Config,
    pub dirs: &'a QumaDirs,
    pub spt_client: &'a SptClient,
    pub forge: &'a ForgeClient,
    pub converging: &'a Arc<AtomicBool>,
    pub db: &'a Arc<Mutex<crate::db::Database>>,
}

/// Label key for marking containers as managed by quartermaster
pub const MANAGED_BY_LABEL: &str = "quma.managed-by";
pub const MANAGED_BY_VALUE: &str = "quartermaster-clients";

const FIKA_CONFIG_GENERATION_TIMEOUT_SECS: u64 = 180;

/// Regex for editing UDP port in Fika client config
static PORT_RE: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"(?m)^(UDP Port\s*=\s*)\d+").expect("valid regex"));

/// Regex for editing Force IP in Fika client config
static FORCE_IP_RE: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"(?m)^(Force IP\s*=\s*).*$").expect("valid regex"));

/// Regex for editing Use UPnP in Fika client config
static UPNP_RE: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"(?m)^(Use UPnP\s*=\s*)\S+").expect("valid regex"));

/// Regex for editing Last Version in Fika client config ([Hidden] section)
static LAST_VERSION_RE: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"(?m)^(Last Version\s*=\s*).*$").expect("valid regex"));

#[cfg(test)]
fn is_fika_client_present(install_dir: &Path) -> bool {
    let plugins_dir = install_dir.join("BepInEx/plugins");
    let Ok(entries) = std::fs::read_dir(&plugins_dir) else {
        return false;
    };
    entries.flatten().any(|e| {
        let name = e.file_name();
        let s = name.to_string_lossy();
        s == "Fika" || s.starts_with("Fika.Core")
    })
}

const FIKA_HEADLESS_GITHUB_REPO: &str = "project-fika/Fika-Headless";

fn is_fika_headless_present(install_dir: &Path) -> bool {
    install_dir
        .join("BepInEx/plugins/Fika/Fika.Headless.dll")
        .is_file()
}

/// Ensure the Fika.Headless plugin is installed and up-to-date.
///
/// Unlike Fika.Core (which is on Forge and synced via normal mod sync),
/// Fika.Headless is distributed via GitHub releases only. This function
/// checks a version marker file against the latest GitHub release tag
/// and re-downloads when they differ or the DLL is missing. Current installs
/// require no stopped-consumer preparation; publication returns server-only
/// preparation for the caller's subsequent guarded mount/start.
async fn ensure_fika_headless(
    ctx: &ConvergeContext<'_>,
    guards: &[Arc<crate::headless::exclusions::PolicyOperationGuard>],
    transition: &Arc<crate::server_transition::TransitionGuard>,
) -> Result<Option<crate::server_transition::PreparedUpdate>> {
    ensure_fika_headless_at(
        ctx,
        guards,
        transition,
        &format!("https://api.github.com/repos/{FIKA_HEADLESS_GITHUB_REPO}/releases/latest"),
    )
    .await
}

struct FikaHeadlessDownload {
    tag: String,
    url: String,
}

/// Metadata and installed-state reads only: current installations must not need
/// stopped-consumer authority, download storage, extraction, or marker writes.
async fn plan_fika_headless(
    forge: &ForgeClient,
    install_dir: &Path,
    metadata_url: &str,
) -> Result<Option<FikaHeadlessDownload>> {
    let marker_path = install_dir.join(".fika-headless-version");
    let release: serde_json::Value = forge
        .get_external_json(metadata_url)
        .await
        .context("failed to query GitHub for Fika.Headless releases")?;

    let latest_tag = release["tag_name"]
        .as_str()
        .unwrap_or("unknown")
        .to_string();

    // Check if already up-to-date: marker matches AND DLL exists
    if is_fika_headless_present(install_dir) {
        if let Ok(installed_tag) = std::fs::read_to_string(&marker_path) {
            if installed_tag.trim() == latest_tag {
                debug!(
                    "Fika.Headless {latest_tag} already installed in {}",
                    install_dir.display()
                );
                return Ok(None);
            }
            info!(
                "Fika.Headless version changed: {} → {latest_tag}",
                installed_tag.trim()
            );
        }
    }

    let asset = release["assets"]
        .as_array()
        .and_then(|a| a.first())
        .ok_or_else(|| anyhow::anyhow!("Fika.Headless latest release has no assets"))?;
    let download_url = asset["browser_download_url"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("Fika.Headless asset has no download URL"))?;

    Ok(Some(FikaHeadlessDownload {
        tag: latest_tag,
        url: download_url.to_owned(),
    }))
}

async fn ensure_fika_headless_at(
    ctx: &ConvergeContext<'_>,
    guards: &[Arc<crate::headless::exclusions::PolicyOperationGuard>],
    transition: &Arc<crate::server_transition::TransitionGuard>,
    metadata_url: &str,
) -> Result<Option<crate::server_transition::PreparedUpdate>> {
    let Some(download) =
        plan_fika_headless(ctx.forge, &ctx.dirs.mod_overlay(), metadata_url).await?
    else {
        return Ok(None);
    };
    let guidance =
        "Fika.Headless publication required; stop SPT and all managed headless clients, then retry";
    let prepared = crate::server_transition::prepare_update(
        transition.clone(),
        ctx.config,
        ctx.dirs,
        Some(ctx.container_mgr),
        None,
    )
    .await
    .context(guidance)?;
    let publication = crate::server_transition::prepare_publication_with_guards(
        prepared,
        ctx.dirs,
        Some(ctx.container_mgr),
        guards.to_vec(),
    )
    .await
    .context(guidance)?;
    let prepared = publication.prepared_update().clone();

    info!(tag = %download.tag, "downloading Fika.Headless");
    let archive = tempfile::NamedTempFile::new().context("failed to create temp file")?;
    ctx.forge
        .download_file(&download.url, archive.path())
        .await
        .context("failed to download Fika.Headless archive")?;
    let dirs = ctx.dirs.clone();
    // The committed blocking worker owns the archive and every publication lease.
    // Cancellation cannot release ownership while extraction/publication continues.
    tokio::task::spawn_blocking(move || {
        publish_fika_headless(&publication, &dirs, archive.path(), &download.tag)
    })
    .await??;
    Ok(Some(prepared))
}

fn publish_fika_headless(
    publication: &crate::server_transition::PreparedPublication,
    dirs: &QumaDirs,
    archive: &Path,
    tag: &str,
) -> Result<()> {
    use crate::spt::scoped::{relative_path, ScopedDir};
    const MARKER: &str = ".fika-headless-version";
    publication.validate(dirs)?;
    let staging = crate::ops::staging_tempdir(dirs)?;
    let files = crate::spt::mods::extract_mod_for_layout(
        archive,
        staging.path(),
        crate::spt::layout::detect_layout(&dirs.spt_server)?,
    )
    .context("failed to extract staged Fika.Headless archive")?;
    if !is_fika_headless_present(staging.path()) {
        bail!("Fika.Headless archive is missing its required DLL; publication not applied");
    }
    if files.iter().any(|file| file.path == MARKER) {
        bail!("Fika.Headless archive contains the reserved version marker");
    }
    let paths = files
        .iter()
        .map(|file| file.path.as_str())
        .chain([MARKER])
        .collect::<Vec<_>>();
    publication.validate_paths(dirs, paths.iter().copied())?;
    let install_dir = dirs.mod_overlay();
    let relative_root = install_dir.strip_prefix(&dirs.root)?;
    let root = ScopedDir::open(&dirs.root)?;
    root.require_unaliased_directories(relative_root)?;
    for path in &paths {
        let destination = relative_root.join(relative_path(path)?);
        root.require_unaliased_directories(&destination)?;
        if root
            .entry_type(&destination)?
            .is_some_and(|kind| !kind.is_file())
        {
            bail!("Fika.Headless publication destination is not a regular file: {path}");
        }
    }
    // Stage the trusted marker only after extraction, never trust archive content.
    std::fs::write(staging.path().join(MARKER), tag)?;
    publication.validate(dirs)?;
    let _svm = publication.svm().map(|svm| svm.write());
    crate::ops::move_staged_files(staging.path(), &install_dir, &files)?;
    // A failed payload move must never advertise the latest version as installed.
    // Staging is installation-local; refuse a failed final rename rather than
    // copying through an existing marker or relabeling the entire shared tree.
    std::fs::rename(staging.path().join(MARKER), install_dir.join(MARKER))
        .context("failed to publish Fika.Headless version marker")?;
    info!(tag, "Fika.Headless staged publication complete");
    Ok(())
}

/// Remove all quartermaster-managed headless containers.
///
/// Returns the number of containers removed. Used before re-convergence
/// after a middle deletion to ensure clean index renumbering.
pub async fn remove_all_managed_containers(
    container_mgr: &ContainerManager,
    dirs: &crate::dirs::QumaDirs,
    guards: &[Arc<crate::headless::exclusions::PolicyOperationGuard>],
    transition: &Arc<crate::server_transition::TransitionGuard>,
) -> Result<u32> {
    transition.validate(dirs)?;
    if guards.len() != crate::config::MAX_HEADLESS_CLIENTS as usize {
        bail!("incomplete destructive headless guard set");
    }
    for (offset, guard) in guards.iter().enumerate() {
        guard.validate(dirs, (offset + 1) as u32)?;
    }
    let managed = container_mgr
        .detect_containers_by_label(MANAGED_BY_LABEL, MANAGED_BY_VALUE)
        .await?;

    validate_managed_client_names(&managed)?;
    let mut removed = 0u32;
    for name in &managed {
        if container_mgr.is_running(name).await? {
            container_mgr
                .stop(name)
                .await
                .with_context(|| format!("failed to stop {name}"))?;
        }
        container_mgr
            .remove_container(name)
            .await
            .with_context(|| format!("failed to remove {name}"))?;
        removed += 1;
    }

    if removed > 0 {
        info!("Removed {removed} managed container(s) for clean re-convergence");
    }
    Ok(removed)
}

fn validate_managed_client_names(names: &[String]) -> Result<()> {
    for name in names {
        let index = name
            .strip_prefix("fika-headless-")
            .and_then(|n| n.parse::<u32>().ok())
            .context("unsupported managed headless name")?;
        if index == 0
            || index > crate::config::MAX_HEADLESS_CLIENTS
            || *name != client_container_name(index)
        {
            bail!("managed headless client is outside the guarded namespace");
        }
    }
    Ok(())
}

/// Discover new profile IDs that appeared after a baseline snapshot.
///
/// Compares the current set of .json files in the profiles directory against a baseline
/// set of profile IDs. Returns the profile IDs (filenames without .json extension) that
/// are new.
#[cfg(test)]
#[allow(clippy::unwrap_used)]
pub fn discover_new_profiles(profiles_dir: &Path, before: &HashSet<String>) -> Vec<String> {
    let mut new_profiles = Vec::new();

    if let Ok(entries) = std::fs::read_dir(profiles_dir) {
        for entry in entries.flatten() {
            if let Some(name) = entry.file_name().to_str() {
                if name.ends_with(".json") {
                    let profile_id = name.trim_end_matches(".json");
                    if !before.contains(profile_id) {
                        new_profiles.push(profile_id.to_string());
                    }
                }
            }
        }
    }

    new_profiles.sort();
    new_profiles
}

/// Collect profile IDs already assigned to running managed containers via their PROFILE_ID env var.
async fn assigned_profile_ids(
    container_mgr: &ContainerManager,
    managed_names: &[String],
) -> HashSet<String> {
    let mut assigned = HashSet::new();
    for name in managed_names {
        if let Ok(info) = container_mgr.inspect(name).await {
            if let Some(pid) = info.config.and_then(|c| c.env).and_then(|env| {
                env.iter()
                    .find(|e| e.starts_with("PROFILE_ID="))
                    .and_then(|e| e.strip_prefix("PROFILE_ID="))
                    .map(String::from)
            }) {
                assigned.insert(pid);
            }
        }
    }
    assigned
}

/// Select profile IDs to assign to new containers during scale-up.
///
/// Uses the live profile view and assigns only Fika-generated `headless_` profiles.
/// Missing profiles fail convergence before any new container is launched.
async fn select_profiles_for_assignment(
    container_mgr: &ContainerManager,
    dirs: &QumaDirs,
    managed_names: &[String],
    needed: u32,
) -> Result<Vec<String>> {
    let already_assigned = assigned_profile_ids(container_mgr, managed_names).await;
    let all_profiles = profiles::list_profiles(dirs).context("failed to read headless profiles")?;
    headless_profile_assignments(&all_profiles, &already_assigned, needed)
}

fn headless_profile_assignments(
    all_profiles: &[profiles::SptProfile],
    already_assigned: &HashSet<String>,
    needed: u32,
) -> Result<Vec<String>> {
    let assignments: Vec<String> = all_profiles
        .iter()
        .filter(|profile| {
            profiles::is_headless_username(&profile.username)
                && !profile.aid.is_empty()
                && !already_assigned.contains(&profile.aid)
        })
        .take(needed as usize)
        .map(|profile| profile.aid.clone())
        .collect();
    if assignments.len() != needed as usize {
        bail!(
            "Only {} of {needed} unassigned headless profiles available; refusing to use player profiles or empty tokens",
            assignments.len()
        );
    }
    Ok(assignments)
}

/// Write the UDP port into the Fika client config file in a per-client overlay.
///
/// The Fika client reads its P2P port from `BepInEx/config/com.fika.core.cfg`
/// under the `[Network]` section, `UDP Port = <value>`. This function uses regex
/// replacement to update the port value while preserving comments and formatting.
///
/// If the config file doesn't exist yet (first boot before Fika generates it),
/// a minimal seed config is written. BepInEx fills in defaults for missing entries.
fn write_fika_udp_port(overlay_dir: &Path, port: u16) -> Result<()> {
    let cfg_path = overlay_dir.join("BepInEx/config/com.fika.core.cfg");
    if !cfg_path.exists() {
        if let Some(parent) = cfg_path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("failed to create config dir {}", parent.display()))?;
        }
        let seed =
            format!("[Network]\nForce IP = \nUDP Port = {port}\n\n[Hidden]\nLast Version = \n");
        std::fs::write(&cfg_path, &seed)
            .with_context(|| format!("failed to seed {}", cfg_path.display()))?;
        debug!(
            "Seeded Fika config with UDP port {port} at {}",
            cfg_path.display()
        );
        return Ok(());
    }

    let content = std::fs::read_to_string(&cfg_path)
        .with_context(|| format!("failed to read {}", cfg_path.display()))?;

    if !PORT_RE.is_match(&content) {
        debug!(
            "No UDP Port setting found in {}, skipping",
            cfg_path.display()
        );
        return Ok(());
    }

    let updated = PORT_RE
        .replace(&content, format!("${{1}}{port}"))
        .to_string();
    std::fs::write(&cfg_path, &updated)
        .with_context(|| format!("failed to write {}", cfg_path.display()))?;

    debug!("Set UDP port to {port} in {}", cfg_path.display());
    Ok(())
}

/// Write the Use UPnP setting into the Fika client config in a per-client overlay.
fn write_fika_upnp(overlay_dir: &Path, enabled: bool) -> Result<()> {
    let cfg_path = overlay_dir.join("BepInEx/config/com.fika.core.cfg");
    if !cfg_path.exists() {
        debug!(
            "Fika config not found at {}, skipping UPnP write",
            cfg_path.display()
        );
        return Ok(());
    }

    let content = std::fs::read_to_string(&cfg_path)
        .with_context(|| format!("failed to read {}", cfg_path.display()))?;

    if !UPNP_RE.is_match(&content) {
        debug!(
            "No Use UPnP setting found in {}, skipping",
            cfg_path.display()
        );
        return Ok(());
    }

    let updated = UPNP_RE
        .replace(&content, format!("${{1}}{enabled}"))
        .to_string();
    std::fs::write(&cfg_path, &updated)
        .with_context(|| format!("failed to write {}", cfg_path.display()))?;

    debug!("Set Use UPnP to {enabled} in {}", cfg_path.display());
    Ok(())
}

/// Write the Force IP setting into the Fika client config in a per-client overlay.
fn write_fika_force_ip(overlay_dir: &Path, force_ip: &str) -> Result<()> {
    let cfg_path = overlay_dir.join("BepInEx/config/com.fika.core.cfg");
    if !cfg_path.exists() {
        debug!(
            "Fika config not found at {}, skipping Force IP write",
            cfg_path.display()
        );
        return Ok(());
    }

    let content = std::fs::read_to_string(&cfg_path)
        .with_context(|| format!("failed to read {}", cfg_path.display()))?;

    if !FORCE_IP_RE.is_match(&content) {
        debug!(
            "No Force IP setting found in {}, skipping",
            cfg_path.display()
        );
        return Ok(());
    }

    let updated = FORCE_IP_RE
        .replace(&content, format!("${{1}}{force_ip}"))
        .to_string();
    std::fs::write(&cfg_path, &updated)
        .with_context(|| format!("failed to write {}", cfg_path.display()))?;

    debug!("Set Force IP to {force_ip} in {}", cfg_path.display());
    Ok(())
}

/// Write the Last Version setting into the Fika client config's [Hidden] section.
///
/// Fika's TOS dialog fires when `Last Version` doesn't match the running Fika version.
/// Under Wine the dialog crashes (async void → ThreadPool → main-thread check fails),
/// so we pre-set it to the installed Fika version to suppress the dialog entirely.
fn write_fika_last_version(overlay_dir: &Path, version: &str) -> Result<()> {
    let cfg_path = overlay_dir.join("BepInEx/config/com.fika.core.cfg");
    if !cfg_path.exists() {
        debug!(
            "Fika config not found at {}, skipping Last Version write",
            cfg_path.display()
        );
        return Ok(());
    }

    let content = std::fs::read_to_string(&cfg_path)
        .with_context(|| format!("failed to read {}", cfg_path.display()))?;

    if !LAST_VERSION_RE.is_match(&content) {
        // Append [Hidden] section if it doesn't exist
        let mut updated = content;
        updated.push_str(&format!("\n[Hidden]\nLast Version = {version}\n"));
        std::fs::write(&cfg_path, &updated)
            .with_context(|| format!("failed to write {}", cfg_path.display()))?;
        debug!(
            "Appended [Hidden] section with Last Version = {version} in {}",
            cfg_path.display()
        );
        return Ok(());
    }

    let updated = LAST_VERSION_RE
        .replace(&content, format!("${{1}}{version}"))
        .to_string();
    std::fs::write(&cfg_path, &updated)
        .with_context(|| format!("failed to write {}", cfg_path.display()))?;

    debug!("Set Last Version to {version} in {}", cfg_path.display());
    Ok(())
}

/// Apply Fika config values (Force IP, UPnP, Last Version) to an overlay config.
///
/// Separated from `setup_client_overlay` so the supervisor can re-apply values
/// after Fika regenerates the config on first boot. Fika's BepInEx config binding
/// overwrites our seed config with a full config containing default (empty) values,
/// so we need to re-apply after the container has booted.
fn apply_fika_overlay_config(
    overlay_dir: &Path,
    force_ip: Option<&str>,
    use_upnp: bool,
    fika_version: Option<&str>,
) -> Result<()> {
    if let Some(ip) = force_ip {
        write_fika_force_ip(overlay_dir, ip)?;
    }
    write_fika_upnp(overlay_dir, use_upnp)?;
    if let Some(ver) = fika_version {
        write_fika_last_version(overlay_dir, ver)?;
    }
    Ok(())
}

/// Poll for Fika config generation after first boot.
///
/// Checks every second for `com.fika.core.cfg` to appear in the overlay's
/// upper directory. Also monitors container liveness — if the container
/// exits before the config appears, returns immediately with an error.
async fn await_fika_config(
    container_mgr: &ContainerManager,
    container_name: &str,
    upper_dir: &Path,
    timeout_secs: u64,
) -> Result<()> {
    let cfg_path = upper_dir.join("BepInEx/config/com.fika.core.cfg");
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(timeout_secs);

    loop {
        if cfg_path.exists()
            && std::fs::metadata(&cfg_path)
                .map(|m| m.len() > 0)
                .unwrap_or(false)
        {
            debug!("Fika config generated at {}", cfg_path.display());
            return Ok(());
        }

        if tokio::time::Instant::now() >= deadline {
            bail!(
                "Fika did not generate config within {timeout_secs}s. \
                 Expected config at {}",
                cfg_path.display()
            );
        }

        // Check if container is still running
        match container_mgr.is_running(container_name).await {
            Ok(false) => {
                bail!(
                    "Container {container_name} exited before Fika generated config. \
                     Check container logs for errors."
                );
            }
            Err(e) => {
                warn!("Failed to check container status: {e}");
            }
            Ok(true) => {}
        }

        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    }
}

/// Patch `Game.ini` to control EFT's CPU affinity behaviour.
///
/// EFT's `SetAffinityToLogicalCores` is confusingly named:
/// `true` = restrict to physical cores only, `false` = use all cores.
/// We map `physical_cores_only` directly to this value.
fn write_game_ini_affinity(dirs: &QumaDirs, index: u32, physical_cores_only: bool) -> Result<()> {
    use crate::spt::scoped::ScopedDir;
    use std::io::{Read, Write};

    let relative = Path::new("SPT/user/sptSettings/Game.ini");
    let upper_dir = dirs.headless_upper(index);
    let missing = |error: &anyhow::Error| {
        error
            .downcast_ref::<std::io::Error>()
            .is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound)
    };
    let mut source = None;
    for (layer, root) in [&upper_dir, &dirs.mod_overlay(), &dirs.headless_base]
        .into_iter()
        .enumerate()
    {
        let scope = match ScopedDir::open(root) {
            Ok(scope) => scope,
            Err(error) if missing(&error) => continue,
            Err(error) => return Err(error),
        };
        let mut file = match scope.read_overlay_file(relative) {
            Ok(Some(file)) => file,
            Ok(None) => return Ok(()),
            Err(error) if missing(&error) => {
                if scope.blocks_lower_layer(relative)? {
                    return Ok(());
                }
                continue;
            }
            Err(error) => return Err(error),
        };
        let mut content = String::new();
        file.read_to_string(&mut content)
            .with_context(|| format!("failed to read {}", root.join(relative).display()))?;
        source = Some((content, layer == 0, root.join(relative)));
        break;
    }
    let Some((content, private, source_path)) = source else {
        debug!("Game.ini not found, skipping affinity write for client {index}");
        return Ok(());
    };
    let mut value: serde_json::Value = serde_json::from_str(&content)
        .with_context(|| format!("failed to parse {} as JSON", source_path.display()))?;
    let object = value
        .as_object_mut()
        .with_context(|| format!("{} must contain a JSON object", source_path.display()))?;
    let desired = serde_json::Value::Bool(physical_cores_only);
    if private && object.get("SetAffinityToLogicalCores") == Some(&desired) {
        return Ok(());
    }
    object.insert("SetAffinityToLogicalCores".into(), desired);
    let updated = serde_json::to_vec_pretty(&value)?;
    let upper = ScopedDir::open(&upper_dir)?;
    if private {
        upper.replace_file(relative, &updated)?;
    } else {
        upper.create_new_file(relative)?.write_all(&updated)?;
    }
    debug!(
        "Set SetAffinityToLogicalCores to {physical_cores_only} in {}",
        upper_dir.join(relative).display()
    );
    Ok(())
}

/// Set up overlay directory for a headless client.
///
/// Prepare private directories, GPU stubs and affinity before mounting the
/// host FUSE view that Podman bind-mounts. The caller must own installation and
/// client guards at a stopped boundary; active upper/work mounts are refused.
pub fn setup_client_overlay(dirs: &QumaDirs, index: u32, physical_cores_only: bool) -> Result<()> {
    crate::headless::exclusions::runtime::refuse_busy(dirs, index)?;
    let install_dir = &dirs.headless_base;
    let overlay_dir = dirs.headless_overlay(index);
    let upper_dir = overlay_dir.join("upper");
    let work_dir = overlay_dir.join("work");
    let wine_prefix_dir = overlay_dir.join("wine-prefix");

    std::fs::create_dir_all(&upper_dir)
        .with_context(|| format!("failed to create upper dir {}", upper_dir.display()))?;
    std::fs::create_dir_all(&work_dir)
        .with_context(|| format!("failed to create work dir {}", work_dir.display()))?;

    if !wine_prefix_dir.exists() {
        std::fs::create_dir_all(&wine_prefix_dir).with_context(|| {
            format!(
                "failed to create wine-prefix dir {}",
                wine_prefix_dir.display()
            )
        })?;
        debug!("Created wine-prefix directory at {}", overlay_dir.display());
    }

    ensure_wine_registry(&wine_prefix_dir)?;

    // Stub GPU DLLs into upper layer
    stub_gpu_dlls(install_dir, &upper_dir)?;

    write_game_ini_affinity(dirs, index, physical_cores_only)?;

    debug!(
        "Set up overlay for client {index} at {}",
        overlay_dir.display()
    );
    Ok(())
}

/// Ensure the wine prefix `user.reg` has the registry keys EFT needs under Proton:
///
/// 1. `winhttp=native,builtin` DLL override — BepInEx uses a `winhttp.dll` doorstop
///    to inject itself. Without this override Wine uses its builtin winhttp.dll and
///    BepInEx never loads.
///
/// 2. `ProxyEnable=0` under Internet Settings — Mono's `AutoWebProxyScriptEngine`
///    reads Windows proxy config from the registry. When the key is absent (fresh
///    wine prefix), it dereferences null and crashes every HTTP request, blocking
///    SPT's client patches from initializing.
///
/// The baked container image includes these in its `/.wine` prefix, but quma's
/// per-client wine prefix overlay hides them. This function seeds or patches the
/// overlay's `user.reg` so they survive.
fn ensure_wine_registry(wine_prefix_dir: &Path) -> Result<()> {
    let user_reg = wine_prefix_dir.join("user.reg");

    let winhttp_entry = r#""winhttp"="native,builtin""#;
    let proxy_section = "[Software\\\\Microsoft\\\\Windows\\\\CurrentVersion\\\\Internet Settings]";
    let proxy_entry = "\"ProxyEnable\"=dword:00000000";

    if user_reg.exists() {
        let content = std::fs::read_to_string(&user_reg)
            .with_context(|| format!("failed to read {}", user_reg.display()))?;

        let needs_winhttp = !content.contains(winhttp_entry);
        let needs_proxy = !content.contains(proxy_entry);

        if !needs_winhttp && !needs_proxy {
            return Ok(());
        }

        let mut patched = content;

        if needs_winhttp {
            if let Some(pos) = patched.find("[Software\\\\Wine\\\\DllOverrides]") {
                let insert_at = patched[pos..]
                    .find('\n')
                    .map(|i| pos + i + 1)
                    .unwrap_or(patched.len());
                patched.insert_str(insert_at, &format!("{winhttp_entry}\n"));
            } else {
                patched.push_str(&format!(
                    "\n[Software\\\\Wine\\\\DllOverrides]\n{winhttp_entry}\n\n"
                ));
            }
        }

        if needs_proxy {
            patched.push_str(&format!("\n{proxy_section}\n{proxy_entry}\n\n"));
        }

        std::fs::write(&user_reg, patched)
            .with_context(|| format!("failed to patch {}", user_reg.display()))?;
        debug!("Patched wine registry in {}", user_reg.display());
    } else {
        let seed = format!(
            "WINE REGISTRY Version 2\n\
             ;; All keys relative to \\\\Registry\\\\User\\\\S-1-5-21-0-0-0-1000\n\
             \n\
             #arch=win64\n\
             \n\
             [Software\\\\Wine\\\\DllOverrides]\n\
             {winhttp_entry}\n\
             \n\
             {proxy_section}\n\
             {proxy_entry}\n\
             \n"
        );
        std::fs::write(&user_reg, seed)
            .with_context(|| format!("failed to seed {}", user_reg.display()))?;
        debug!("Seeded wine registry in {}", user_reg.display());
    }

    Ok(())
}

/// Replace GPU-specific DLLs with empty stubs in the overlay so Unity
/// skips them at load time instead of crashing in headless containers.
fn stub_gpu_dlls(install_dir: &Path, overlay_dir: &Path) -> Result<()> {
    let gpu_dlls = ["EscapeFromTarkov_Data/Plugins/x86_64/DLSSImporter.dll"];

    for rel_path in &gpu_dlls {
        let src = install_dir.join(rel_path);
        if !src.exists() {
            continue;
        }

        let dst = overlay_dir.join(rel_path);
        if dst.exists() {
            continue;
        }

        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("failed to create dir {}", parent.display()))?;
        }

        // Write a zero-byte stub — Unity will fail to load it as a
        // native plugin and log a warning instead of crashing.
        std::fs::write(&dst, b"").with_context(|| format!("failed to stub {}", dst.display()))?;

        debug!("Stubbed GPU DLL for headless: {rel_path}");
    }

    Ok(())
}

/// Generate the container name for a client at the given index.
pub fn client_container_name(index: u32) -> String {
    format!("fika-headless-{index}")
}

/// Calculate the UDP port for a client at the given index.
///
/// Ports are assigned sequentially starting from base_udp_port:
/// - index 1 → base_udp_port
/// - index 2 → base_udp_port + 1
/// - index 3 → base_udp_port + 2
pub fn client_port(base: u16, index: u32) -> Result<u16> {
    let offset = u16::try_from(index.checked_sub(1).context("client index must be >= 1")?)
        .context("client index too large for u16 port offset")?;
    base.checked_add(offset)
        .context(format!("port overflow: {base} + {offset} exceeds u16::MAX"))
}

/// Find containers that match the naming pattern but lack the managed-by label.
///
/// This detects name collisions: containers that have names like "fika-headless-N" but
/// were created outside of quartermaster's management. These would conflict with the
/// containers we want to create.
///
/// Returns the names of conflicting containers.
#[cfg(test)]
#[allow(clippy::unwrap_used)]
pub fn find_name_conflicts(
    managed: &[String],
    all_matching_name: &[String],
    desired_count: u32,
) -> Vec<String> {
    let managed_set: HashSet<_> = managed.iter().collect();
    let mut conflicts = Vec::new();

    // Check all containers that match the naming pattern
    for name in all_matching_name {
        if !managed_set.contains(name) {
            conflicts.push(name.clone());
        }
    }

    // Also check if any of the desired names would conflict
    for i in 1..=desired_count {
        let name = client_container_name(i);
        if all_matching_name.contains(&name)
            && !managed_set.contains(&name)
            && !conflicts.contains(&name)
        {
            conflicts.push(name);
        }
    }

    conflicts.sort();
    conflicts.dedup();
    conflicts
}

/// Main convergence function: reconcile desired client count with actual state.
///
/// This function:
/// 1. Sets the converging flag to prevent concurrent modifications
/// 2. Detects currently managed containers by label
/// 3. Checks for name conflicts with unmanaged containers
/// 4. Scales up or down as needed to match desired count
/// 5. Updates overlay directories for existing clients
/// 6. Clears the converging flag
///
/// The `converging` flag is an Arc<AtomicBool> that prevents concurrent convergence
/// operations and signals to the supervisor that state is in flux.
pub async fn converge(ctx: &ConvergeContext<'_>) -> Result<()> {
    let transition = crate::server_transition::acquire(ctx.dirs).await?;
    converge_locked(ctx, transition).await
}

#[allow(deprecated)]
pub(crate) async fn converge_locked(
    ctx: &ConvergeContext<'_>,
    transition: Arc<crate::server_transition::TransitionGuard>,
) -> Result<()> {
    transition.validate(ctx.dirs)?;
    // Set converging flag (atomic compare-exchange for race-free check-and-set)
    if ctx
        .converging
        .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
        .is_err()
    {
        bail!("Convergence already in progress");
    }

    let _guard = ConvergingGuard(ctx.converging.clone());
    let policy_guards = crate::headless::exclusions::lifecycle::acquire_all(ctx.dirs)?;
    for (offset, guard) in policy_guards.iter().enumerate() {
        crate::headless::exclusions::resume_overlay_retirement(ctx.dirs, offset as u32 + 1, guard)?;
    }

    let container_mgr = ctx.container_mgr;
    let headless_config = ctx.headless_config;
    let dirs = ctx.dirs;
    let db = ctx.db;

    // Legacy layout guard — overlay paths are empty in legacy mode
    if dirs.is_legacy() {
        bail!(
            "Headless client management requires the new directory layout. \
             Run `quma migrate` to update from the legacy layout."
        );
    }

    // Verify fuse-overlayfs and fusermount3 are installed
    crate::overlay::check_prerequisites()?;

    // Retain the supported Podman version floor for managed headless clients.
    match container_mgr.docker().version().await {
        Ok(version_info) => {
            if let Some(ref ver) = version_info.version {
                let parts: Vec<&str> = ver.split('.').collect();
                if let (Some(major), Some(minor)) = (
                    parts.first().and_then(|s| s.parse::<u32>().ok()),
                    parts.get(1).and_then(|s| s.parse::<u32>().ok()),
                ) {
                    if major < 4 || (major == 4 && minor < 1) {
                        bail!(
                            "Podman {ver} detected — managed headless clients \
                             require Podman 4.1+. Please upgrade Podman."
                        );
                    }
                }
            }
        }
        Err(e) => {
            warn!("Failed to check container runtime version: {e}");
        }
    }

    // Warn about legacy overlay directories
    let legacy_overlay = headless_config.install_dir.join(".quma/clients");
    if legacy_overlay.is_dir() {
        warn!(
            "Old headless overlay directories found at {}. \
             These are no longer used — overlays now live at {}. \
             Any user-customized Fika settings in the old overlays will need to be \
             re-applied manually after migration. You can remove the old directories \
             once verified.",
            legacy_overlay.display(),
            dirs.overlays.display()
        );
    }

    let ntsync_available = std::path::Path::new("/dev/ntsync").exists();
    if !ntsync_available {
        tracing::warn!(
            "ntsync not available — headless clients will run with degraded performance. \
             Run `sudo modprobe ntsync` or upgrade to kernel 6.14+."
        );
    }

    let topology = NumaTopology::detect().unwrap_or_else(|e| {
        tracing::warn!("Failed to detect NUMA topology: {e} — proceeding without NUMA pinning");
        NumaTopology::empty()
    });
    if !topology.is_empty() {
        info!(
            "Detected {} NUMA node(s): {:?}",
            topology.node_count(),
            topology.node_ids()
        );
    }

    if headless_config.numa_auto && !topology.is_empty() {
        let unpinned_count = headless_config
            .clients
            .iter()
            .filter(|c| c.cpuset_cpus.is_none() && c.cpuset_mems.is_none() && c.numa_node.is_none())
            .count();
        if unpinned_count > 0 && unpinned_count % topology.node_count() != 0 {
            tracing::warn!(
                "numa_auto: {unpinned_count} auto-assigned client(s) across {} node(s) — distribution is uneven",
                topology.node_count()
            );
        }
    }

    // Ensure all required container images are available locally before
    // modifying any state. Collect unique images (global + per-client overrides).
    {
        let mut images: Vec<&str> = vec![&headless_config.image];
        for client in &headless_config.clients {
            if let Some(ref img) = client.image {
                if !images.contains(&img.as_str()) {
                    images.push(img);
                }
            }
        }
        for image in &images {
            container_mgr.ensure_image(image).await.with_context(|| {
                format!("failed to ensure headless image '{image}' is available")
            })?;
        }
    }

    let desired_count = headless_config.client_count();
    info!("Starting convergence: desired count = {desired_count}");

    // Detect currently managed containers
    let managed = container_mgr
        .detect_containers_by_label(MANAGED_BY_LABEL, MANAGED_BY_VALUE)
        .await?;

    debug!("Found {} managed containers", managed.len());
    validate_managed_client_names(&managed)?;

    // Check for name conflicts with unmanaged containers
    // For each desired container name, check if it exists but isn't in our managed list
    let mut conflicts = Vec::new();
    for i in 1..=desired_count {
        let name = client_container_name(i);
        // Try to inspect the container - if it exists but isn't in managed list, it's a conflict
        if container_mgr.inspect(&name).await.is_ok() && !managed.contains(&name) {
            conflicts.push(name);
        }
    }

    if !conflicts.is_empty() {
        bail!(
            "Cannot converge: the following containers have conflicting names but are not managed by quartermaster: {}. \
            Please remove or rename them manually.",
            conflicts.join(", ")
        );
    }

    // Determine current count
    let current_count = managed.len() as u32;

    // Only ensure headless plugin when we'll actually have containers.
    // Mod sync is no longer needed — headless clients see mods via the
    // overlay (mod_overlay is a lower layer in the headless mount), so
    // changes from install/update/remove are visible automatically.
    let bootstrap_prepared = if desired_count > 0 {
        ensure_fika_headless(ctx, &policy_guards, &transition).await?
    } else {
        None
    };

    // Look up installed Fika version for Last Version overlay
    let fika_version = {
        let db_guard = db.lock();
        db_guard
            .get_mod_by_forge_id(crate::config::FIKA_CLIENT_FORGE_ID)
            .ok()
            .flatten()
            .map(|m| m.version)
    };

    // Scale up or down
    if current_count < desired_count {
        ensure_clients(
            ctx,
            current_count,
            desired_count,
            ntsync_available,
            &topology,
            fika_version.as_deref(),
            &policy_guards,
            &transition,
            bootstrap_prepared,
        )
        .await?;
    } else if current_count > desired_count {
        remove_excess_clients(
            ctx,
            current_count,
            desired_count,
            &policy_guards,
            &transition,
            bootstrap_prepared,
        )
        .await?;
    } else {
        if let Some(prepared) = bootstrap_prepared {
            start_server_ready(ctx, &transition, Some(prepared), "publishing Fika.Headless")
                .await?;
        }
        info!("Already at desired count ({desired_count}), checking for overlay updates");
    }

    // Reconcile NUMA pinning on containers that existed before this convergence.
    // New containers (from scale-up) already have the correct pinning; only
    // pre-existing ones can be stale.
    let pre_existing_count = current_count.min(desired_count);
    for i in 1..=pre_existing_count {
        let name = client_container_name(i);
        let client_index = (i - 1) as usize;
        let (desired_cpus, desired_mems) =
            resolve_numa_cpuset(headless_config, client_index, &topology)?;

        let container_info = match container_mgr.inspect(&name).await {
            Ok(info) => info,
            Err(_) => continue,
        };

        let current_cpus = container_info
            .host_config
            .as_ref()
            .and_then(|hc| hc.cpuset_cpus.as_ref())
            .filter(|s| !s.is_empty())
            .cloned();
        let current_mems = container_info
            .host_config
            .as_ref()
            .and_then(|hc| hc.cpuset_mems.as_ref())
            .filter(|s| !s.is_empty())
            .cloned();

        if current_cpus == desired_cpus && current_mems == desired_mems {
            continue;
        }

        let profile_id = container_info
            .config
            .as_ref()
            .and_then(|c| c.env.as_ref())
            .and_then(|env| {
                env.iter()
                    .find_map(|e| e.strip_prefix("PROFILE_ID=").map(|v| v.to_string()))
            })
            .filter(|s| !s.is_empty());

        let topology = &topology;
        let fika_version = fika_version.as_deref();
        let policy_guard = policy_guards[(i - 1) as usize].clone();
        let installation = transition.clone();
        recreate_assigned_client(profile_id, |profile_id| async move {
            info!(
                "Client {i}: NUMA pinning changed ({:?} → {:?}), recreating container",
                current_cpus, desired_cpus
            );
            if container_mgr.is_running(&name).await.unwrap_or(false) {
                container_mgr.stop(&name).await.with_context(|| {
                    format!("failed to stop client {i} for NUMA reconciliation")
                })?;
            }
            container_mgr
                .remove_container(&name)
                .await
                .with_context(|| format!("failed to remove client {i} for NUMA reconciliation"))?;
            create_client_container(
                ctx,
                i,
                Some(profile_id),
                ntsync_available,
                topology,
                fika_version,
                policy_guard,
                installation,
            )
            .await
        })
        .await?;
    }

    refresh_client_overlays(ctx, &policy_guards, &transition).await?;

    info!("Convergence complete");
    Ok(())
}

/// Running clients keep their mounted view until their next stopped preparation.
async fn refresh_client_overlays(
    ctx: &ConvergeContext<'_>,
    guards: &[Arc<crate::headless::exclusions::PolicyOperationGuard>],
    transition: &Arc<crate::server_transition::TransitionGuard>,
) -> Result<()> {
    transition.validate(ctx.dirs)?;
    for index in 1..=ctx.headless_config.client_count() {
        let guard = guards
            .get((index - 1) as usize)
            .context("missing client guard")?;
        guard.validate(ctx.dirs, index)?;
        if ctx
            .container_mgr
            .is_running(&client_container_name(index))
            .await?
        {
            debug!("Deferring private overlay changes for running client {index}");
            continue;
        }
        let policy = crate::headless::exclusions::lifecycle::current_policy(ctx.db)?;
        crate::headless::exclusions::runtime::prepare_stopped_client(
            ctx.container_mgr,
            ctx.dirs,
            policy,
            index,
            Some(ctx.headless_config.physical_cores_only),
            guard.clone(),
            transition.clone(),
        )
        .await?;
    }
    Ok(())
}

/// Poll the SPT server until it responds to ping, or until timeout.
///
/// Returns `true` if the server became ready, `false` on timeout.
async fn await_server_ready(spt_client: &SptClient, timeout_secs: u64) -> bool {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(timeout_secs);
    loop {
        // Check loaded mods, not just ping — the server responds to ping
        // before all mods are loaded and endpoints are ready. Headless
        // clients that connect too early hit Connection refused on
        // endpoints that BepInEx patches depend on.
        if spt_client.loaded_server_mods().await.is_ok() {
            return true;
        }
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    }
}

/// Restart all running managed headless containers so they reconnect to a fresh SPT server.
///
/// After the SPT server is restarted (for config changes, scale-up, or scale-down),
/// existing headless containers retain stale connections and won't appear in the Fika
/// headless API. Restarting them forces a fresh connection to the new server instance.
async fn restart_running_clients(
    ctx: &ConvergeContext<'_>,
    count: u32,
    guards: &[Arc<crate::headless::exclusions::PolicyOperationGuard>],
    transition: &Arc<crate::server_transition::TransitionGuard>,
) -> Result<()> {
    transition.validate(ctx.dirs)?;
    let container_mgr = ctx.container_mgr;
    let futs: Vec<_> = (1..=count)
        .map(|i| {
            let name = client_container_name(i);
            async move {
                match container_mgr.is_running(&name).await {
                    Ok(true) => {
                        info!("Restarting {name} to reconnect to fresh SPT server");
                        if let Err(e) = crate::headless::exclusions::lifecycle::restart_locked(
                            container_mgr,
                            ctx.dirs,
                            ctx.db,
                            i,
                            Some(ctx.headless_config.physical_cores_only),
                            guards[(i - 1) as usize].clone(),
                            transition.clone(),
                        )
                        .await
                        {
                            warn!("Failed to restart {name} after server restart: {e}");
                            return Some(format!("{name}: {e}"));
                        }
                    }
                    Ok(false) => {
                        debug!("Skipping restart of {name} (not running)");
                    }
                    Err(e) => {
                        warn!("Failed to check status of {name}: {e}");
                        return Some(format!("{name}: {e}"));
                    }
                }
                None
            }
        })
        .collect();

    let results = futures_util::future::join_all(futs).await;
    let errors: Vec<_> = results.into_iter().flatten().collect();

    if errors.is_empty() {
        Ok(())
    } else {
        bail!(
            "Failed to restart {} client(s): {}",
            errors.len(),
            errors.join("; ")
        )
    }
}

/// Log a warning if human players are connected when the SPT server is about to restart.
async fn warn_active_players(spt_client: &SptClient, reason: &str) {
    match spt_client.headless_clients().await {
        Ok(resp) => {
            let player_count: usize = resp
                .headlesses
                .values()
                .filter(|info| matches!(info.state, crate::spt::headless::EHeadlessStatus::InRaid))
                .map(|info| info.players.len())
                .sum();
            if player_count > 0 {
                warn!(
                    "Restarting SPT server ({reason}) with {player_count} player(s) \
                     currently in headless raids — they will be disconnected"
                );
            }
        }
        Err(_) => {
            // Server may already be unresponsive — nothing to warn about
        }
    }
}

async fn set_fika_headless_amount(
    ctx: &ConvergeContext<'_>,
    desired_count: u32,
    guards: &[Arc<crate::headless::exclusions::PolicyOperationGuard>],
    transition: &Arc<crate::server_transition::TransitionGuard>,
) -> Result<Option<crate::server_transition::PreparedUpdate>> {
    let permit = crate::fika::config::prepare_fika_edit(
        transition.clone(),
        ctx.config,
        ctx.dirs,
        Some(ctx.container_mgr),
        None,
        Some(guards),
    )
    .await?;
    let prepared = permit.prepared_update();
    let dirs = ctx.dirs.clone();
    tokio::task::spawn_blocking(move || {
        let path = permit.path(&dirs)?;
        let cst = crate::fika::config::read_fika_cst(&path)?;
        crate::fika::config::set_headless_amount(&cst, desired_count);
        permit.write(&dirs, &cst)
    })
    .await??;
    Ok(prepared)
}

/// Ordinary server preparation never requires headless consumers stopped. A
/// publication proof already establishes the stopped boundary, so reuse it.
async fn start_server_ready(
    ctx: &ConvergeContext<'_>,
    transition: &Arc<crate::server_transition::TransitionGuard>,
    prepared: Option<crate::server_transition::PreparedUpdate>,
    reason: &str,
) -> Result<()> {
    transition.validate(ctx.dirs)?;
    let container = ctx
        .config
        .server_container
        .as_deref()
        .context("managed SPT server container required for headless convergence")?;
    let prepared = if let Some(prepared) = prepared {
        prepared.validate(ctx.dirs)?;
        prepared
    } else {
        warn_active_players(ctx.spt_client, reason).await;
        if ctx.container_mgr.is_running(container).await? {
            let manager = ctx.container_mgr.clone();
            let container = container.to_owned();
            let held = transition.clone();
            let dirs = ctx.dirs.clone();
            // Native Stop, like Start, must outlive cancellation with ownership.
            tokio::spawn(async move {
                held.validate(&dirs)?;
                manager.stop(&container).await
            })
            .await??;
        }
        crate::server_transition::prepare_update(
            transition.clone(),
            ctx.config,
            ctx.dirs,
            Some(ctx.container_mgr),
            None,
        )
        .await?
    };
    crate::server_transition::start_prepared(prepared, ctx.dirs, ctx.container_mgr, container)
        .await
        .context("failed to mount/start SPT server for headless convergence")?;
    if !await_server_ready(ctx.spt_client, ctx.headless_config.server_ready_timeout).await {
        bail!(
            "SPT server did not become ready within {}s after {reason}. \
             Headless clients will not be started against a half-initialized server. \
             Increase headless.server_ready_timeout if your server needs more time to load.",
            ctx.headless_config.server_ready_timeout
        );
    }
    Ok(())
}

/// Ensure containers exist from current_count up to desired_count.
#[allow(clippy::too_many_arguments)] // Keep held installation/client leases and server proof explicit.
async fn ensure_clients(
    ctx: &ConvergeContext<'_>,
    current_count: u32,
    desired_count: u32,
    ntsync_available: bool,
    topology: &NumaTopology,
    fika_version: Option<&str>,
    guards: &[Arc<crate::headless::exclusions::PolicyOperationGuard>],
    transition: &Arc<crate::server_transition::TransitionGuard>,
    server_prepared: Option<crate::server_transition::PreparedUpdate>,
) -> Result<()> {
    transition.validate(ctx.dirs)?;
    info!("Ensuring clients: {current_count} → {desired_count}");

    // The installation lease serializes all four Fika CST writers. Shared/base
    // targets additionally require stopped publication authority before any edit.
    let prepared = set_fika_headless_amount(ctx, desired_count, guards, transition)
        .await?
        .or(server_prepared);
    start_server_ready(ctx, transition, prepared, "scaling up headless clients").await?;

    // 3. Restart existing containers so they reconnect to the fresh server
    restart_running_clients(ctx, current_count, guards, transition).await?;

    // 4. Discover available profiles for assignment
    // Fika generates profiles during the guarded server start above. Discover
    // them only after readiness; missing assignments refuse container creation
    // rather than starting an unauthenticated headless client.
    let new_count = desired_count - current_count;
    let managed = ctx
        .container_mgr
        .detect_containers_by_label(MANAGED_BY_LABEL, MANAGED_BY_VALUE)
        .await
        .unwrap_or_default();
    let profile_assignments =
        select_profiles_for_assignment(ctx.container_mgr, ctx.dirs, &managed, new_count).await?;

    // 5. Create containers for new clients
    for (offset, profile_id) in profile_assignments.into_iter().enumerate() {
        let i = current_count + 1 + offset as u32;
        create_client_container(
            ctx,
            i,
            Some(profile_id),
            ntsync_available,
            topology,
            fika_version,
            guards[(i - 1) as usize].clone(),
            transition.clone(),
        )
        .await?;
    }

    Ok(())
}

/// Remove containers above desired_count.
///
/// In-raid checks are now handled by the CLI `headless delete` command before calling
/// converge, so this function simply stops and removes excess containers.
async fn remove_excess_clients(
    ctx: &ConvergeContext<'_>,
    current_count: u32,
    desired_count: u32,
    guards: &[Arc<crate::headless::exclusions::PolicyOperationGuard>],
    transition: &Arc<crate::server_transition::TransitionGuard>,
    server_prepared: Option<crate::server_transition::PreparedUpdate>,
) -> Result<()> {
    transition.validate(ctx.dirs)?;
    info!("Removing excess clients: {current_count} → {desired_count}");

    // 1. Remove containers for clients above desired_count
    for i in (desired_count + 1)..=current_count {
        let name = client_container_name(i);
        info!("Removing container {name}");

        // Stop first if running
        if ctx.container_mgr.is_running(&name).await? {
            ctx.container_mgr.stop(&name).await?;
        }

        ctx.container_mgr.remove_container(&name).await?;
    }

    // Clean up overlay mounts and directories for removed clients
    for i in (desired_count + 1)..=current_count {
        crate::headless::exclusions::destroy_private_overlay(
            ctx.dirs,
            i,
            &guards[(i - 1) as usize],
        )
        .with_context(|| format!("failed to clean overlay for removed client {i}"))?;
        info!("Cleaned overlay directory for client {i}");
    }

    let prepared = set_fika_headless_amount(ctx, desired_count, guards, transition)
        .await?
        .or(server_prepared);
    start_server_ready(ctx, transition, prepared, "scaling down headless clients").await?;

    // 5. Restart remaining clients so they reconnect to the fresh server
    restart_running_clients(ctx, desired_count, guards, transition).await?;

    Ok(())
}

/// Resolve the effective cpuset for a client based on the NUMA priority chain:
/// 1. Raw cpuset_cpus/cpuset_mems (explicit override)
/// 2. Per-client numa_node
/// 3. Global numa_auto round-robin (0-based client_index % node_count)
/// 4. Global numa_node
/// 5. Unpinned (None, None)
///
/// By default, cases 2-4 only pin CPUs, not memory. Pinning memory to a
/// single NUMA node creates a hard ceiling (~64GB on typical hardware) that
/// triggers CONSTRAINT_CPUSET OOM kills when a process leaks past it. The
/// kernel's default NUMA policy already prefers the local node for new
/// allocations, so CPU pinning alone provides most of the locality benefit.
/// Set `numa_pin_memory = true` to also pin memory for tighter locality.
fn resolve_numa_cpuset(
    headless_config: &HeadlessConfig,
    client_index: usize,
    topology: &NumaTopology,
) -> Result<(Option<String>, Option<String>)> {
    let client_def = headless_config.clients.get(client_index);
    let pin_mem = headless_config.numa_pin_memory;

    // 1. Raw cpuset override — explicit user choice, respect both fields
    if let Some(def) = client_def {
        if def.cpuset_cpus.is_some() || def.cpuset_mems.is_some() {
            return Ok((def.cpuset_cpus.clone(), def.cpuset_mems.clone()));
        }
    }

    // 2. Per-client numa_node
    if let Some(node) = client_def.and_then(|d| d.numa_node) {
        let (cpus, mems) = topology.cpuset_for_node(node)?;
        return Ok((Some(cpus), pin_mem.then_some(mems)));
    }

    // 3. Global numa_auto round-robin
    if headless_config.numa_auto {
        if topology.is_empty() {
            tracing::warn!("numa_auto enabled but no NUMA nodes detected — proceeding unpinned");
            return Ok((None, None));
        }
        let node_ids = topology.node_ids();
        let node = node_ids[client_index % node_ids.len()];
        let (cpus, mems) = topology.cpuset_for_node(node)?;
        return Ok((Some(cpus), pin_mem.then_some(mems)));
    }

    // 4. Global numa_node
    if let Some(node) = headless_config.numa_node {
        let (cpus, mems) = topology.cpuset_for_node(node)?;
        return Ok((Some(cpus), pin_mem.then_some(mems)));
    }

    // 5. Unpinned
    Ok((None, None))
}

/// Create a container for a single client.
///
/// A nonempty profile ID is mandatory for authentication and Fika correlation.
///
/// Podman bind-mounts the host FUSE view: clean base, shared mods, then the
/// client's private writable upper. A first-boot flow waits for Fika to generate
/// its config before patching and restarting; Wine state stays client-private.
async fn recreate_assigned_client<F, Fut>(profile_id: Option<String>, recreate: F) -> Result<()>
where
    F: FnOnce(String) -> Fut,
    Fut: std::future::Future<Output = Result<()>>,
{
    let profile_id = profile_id
        .filter(|profile| !profile.trim().is_empty())
        .context("missing headless profile assignment for NUMA recreation")?;
    recreate(profile_id).await
}

#[allow(clippy::too_many_arguments)] // Keep installation and per-client ownership explicit across creation.
async fn create_client_container(
    ctx: &ConvergeContext<'_>,
    index: u32,
    profile_id: Option<String>,
    ntsync_available: bool,
    topology: &NumaTopology,
    fika_version: Option<&str>,
    guard: Arc<crate::headless::exclusions::PolicyOperationGuard>,
    transition: Arc<crate::server_transition::TransitionGuard>,
) -> Result<()> {
    transition.validate(ctx.dirs)?;
    guard.validate(ctx.dirs, index)?;
    let profile_id = profile_id
        .filter(|id| !id.is_empty())
        .context("refusing to create headless client without a profile ID")?;
    let headless_config = ctx.headless_config;
    let dirs = ctx.dirs;
    let container_mgr = ctx.container_mgr;
    let initial_policy = crate::headless::exclusions::lifecycle::current_policy(ctx.db)?;

    let name = client_container_name(index);
    let overlay_dir = dirs.headless_overlay(index);

    // No container has been created yet; refuse an active upper before setup.
    setup_client_overlay(dirs, index, headless_config.physical_cores_only)?;
    let upper_dir = overlay_dir.join("upper");
    let volumes = vec![
        VolumeMount {
            host_path: overlay_dir.join("wine-prefix"),
            container_path: "/.wine".to_string(),
            read_only: false,
            selinux: SelinuxLabel::Private,
        },
        VolumeMount {
            host_path: dirs.headless_runtime(index),
            container_path: "/opt/tarkov".to_string(),
            read_only: false,
            selinux: SelinuxLabel::Private,
        },
    ];
    let overlay_mounts = vec![];

    // Environment variables
    let mut env = vec![(
        "UDP_PORT".to_string(),
        client_port(headless_config.base_udp_port, index)?.to_string(),
    )];

    info!("Assigning profile {profile_id} to client {index}");
    env.push(("PROFILE_ID".to_string(), profile_id));

    // Route through quma's HTTPS proxy.
    // Host-networked containers are on the host's network stack directly,
    // so use 127.0.0.1 instead of host.containers.internal.
    let proxy_host = match ctx.config.web_bind.as_str() {
        "0.0.0.0" | "127.0.0.1" | "localhost" | "" => "127.0.0.1",
        other => other,
    };
    env.push(("SERVER_URL".to_string(), proxy_host.to_string()));
    env.push(("SERVER_PORT".to_string(), ctx.config.web_port.to_string()));

    env.push(("ESYNC".to_string(), headless_config.esync.to_string()));
    env.push(("FSYNC".to_string(), headless_config.fsync.to_string()));

    // Labels
    let labels = vec![
        (MANAGED_BY_LABEL.to_string(), MANAGED_BY_VALUE.to_string()),
        ("quma.client.index".to_string(), index.to_string()),
    ];

    let ports = vec![];

    let mut devices = vec![];
    if ntsync_available && headless_config.ntsync {
        devices.push(DeviceMapping {
            path_on_host: Some("/dev/ntsync".to_string()),
            path_in_container: Some("/dev/ntsync".to_string()),
            cgroup_permissions: Some("rwm".to_string()),
        });
    }

    let security_opt = vec![];

    // Resolve NUMA pinning
    let client_index = (index - 1) as usize;
    let (cpuset_cpus, cpuset_mems) = resolve_numa_cpuset(headless_config, client_index, topology)?;
    if let (Some(ref cpus), Some(ref mems)) = (&cpuset_cpus, &cpuset_mems) {
        info!("Client {index}: NUMA pinning cpuset_cpus={cpus} cpuset_mems={mems}");
    }

    // Create the container
    let opts = CreateContainerOpts {
        name: name.clone(),
        image: headless_config.resolve_image(client_index).to_string(),
        env,
        volumes,
        overlay_mounts,
        ports,
        labels,
        user: None,
        healthcheck: None,
        devices,
        security_opt,
        cpuset_cpus,
        cpuset_mems,
        network_mode: Some("host".to_string()),
    };

    let created = crate::headless::exclusions::runtime::create_owned_client(
        container_mgr,
        dirs,
        index,
        opts,
        initial_policy,
        guard.clone(),
        transition.clone(),
    )
    .await?;
    let owned_first_boot = created.stopped_client();
    let mut created = Some(created);
    info!("Created owned container {name}");

    // First-boot config flow: check if Fika config already exists in upper layer
    let fika_cfg = upper_dir.join("BepInEx/config/com.fika.core.cfg");
    if !fika_cfg.exists() {
        // First boot: let Fika generate the config
        info!("First boot for client {index} — waiting for Fika config generation");
        let first_boot = async {
            let policy = crate::headless::exclusions::lifecycle::current_policy(ctx.db)?;
            crate::headless::exclusions::runtime::prepare_created_client(
                container_mgr,
                dirs,
                policy,
                index,
                headless_config.physical_cores_only,
                created.take().context("missing owned creation proof")?,
                |_| Ok(()),
            )
            .await?;
            crate::headless::exclusions::lifecycle::start_owned(
                container_mgr,
                dirs,
                index,
                guard.clone(),
                transition.clone(),
            )
            .await?;
            await_fika_config(
                container_mgr,
                &name,
                &upper_dir,
                FIKA_CONFIG_GENERATION_TIMEOUT_SECS,
            )
            .await?;
            crate::headless::exclusions::runtime::stop_owned_client(
                container_mgr,
                dirs,
                index,
                owned_first_boot.clone(),
                guard.clone(),
                transition.clone(),
            )
            .await?;
            Ok::<_, anyhow::Error>(())
        }
        .await;
        if let Err(error) = first_boot {
            return Err(
                first_boot_failure(ctx, index, owned_first_boot, guard, transition, error).await,
            );
        }
    }

    let port = client_port(headless_config.base_udp_port, index)?;
    let force_ip = headless_config.force_ip.clone();
    let use_upnp = headless_config.use_upnp;
    let fika_version = fika_version.map(str::to_owned);
    let patch_private_fika = move |upper: &Path| {
        write_fika_udp_port(upper, port)?;
        apply_fika_overlay_config(
            upper,
            force_ip.as_deref(),
            use_upnp,
            fika_version.as_deref(),
        )
    };

    // Start the container for real
    if let Some(created) = created {
        let policy = crate::headless::exclusions::lifecycle::current_policy(ctx.db)?;
        crate::headless::exclusions::runtime::prepare_created_client(
            container_mgr,
            dirs,
            policy,
            index,
            headless_config.physical_cores_only,
            created,
            patch_private_fika,
        )
        .await?;
        guard.validate(dirs, index)?;
        crate::headless::exclusions::lifecycle::start_owned(
            container_mgr,
            dirs,
            index,
            guard.clone(),
            transition.clone(),
        )
        .await?;
    } else {
        // First boot already proved the owned container stopped and unmounted.
        patch_private_fika(&upper_dir)?;
        crate::headless::exclusions::lifecycle::start_locked(
            container_mgr,
            dirs,
            ctx.db,
            index,
            Some(headless_config.physical_cores_only),
            guard.clone(),
            transition.clone(),
        )
        .await?;
    }
    info!("Started container {name}");

    Ok(())
}

/// Only startup output is collected: no inspect/env dump or unbounded follow.
async fn startup_diagnostics(manager: &ContainerManager, id: &str) -> Result<String> {
    use futures_util::StreamExt;
    let capture = async {
        let mut stream = manager.log_stream(id, 100, false);
        let mut bytes = Vec::new();
        while let Some(chunk) = stream.next().await {
            let message = match chunk? {
                bollard::container::LogOutput::StdOut { message }
                | bollard::container::LogOutput::StdErr { message } => message,
                _ => continue,
            };
            let remaining = 8192 - bytes.len();
            bytes.extend_from_slice(&message[..message.len().min(remaining)]);
            if bytes.len() == 8192 {
                break;
            }
        }
        let text = String::from_utf8_lossy(&bytes);
        let lines = text
            .lines()
            .take(100)
            .map(|line| {
                let lower = line.to_ascii_lowercase();
                if [
                    "password",
                    "secret",
                    "token",
                    "api_key",
                    "apikey",
                    "authorization",
                    "environment",
                    "server_url=",
                ]
                .iter()
                .any(|key| lower.contains(key))
                {
                    "[redacted sensitive startup log line]"
                } else {
                    line
                }
            })
            .collect::<Vec<_>>();
        Ok::<_, anyhow::Error>(lines.join("\n"))
    };
    tokio::time::timeout(std::time::Duration::from_secs(5), capture)
        .await
        .context("startup log capture timed out")?
}

async fn first_boot_failure(
    ctx: &ConvergeContext<'_>,
    index: u32,
    stopped: crate::headless::exclusions::runtime::StoppedClient,
    guard: Arc<crate::headless::exclusions::PolicyOperationGuard>,
    transition: Arc<crate::server_transition::TransitionGuard>,
    error: anyhow::Error,
) -> anyhow::Error {
    let error = match startup_diagnostics(ctx.container_mgr, stopped.container_id()).await {
        Ok(logs) if !logs.is_empty() => {
            error.context(format!("bounded first-boot startup logs:\n{logs}"))
        }
        Ok(_) => error,
        Err(capture) => {
            warn!(client = index, err = %capture, "failed to capture first-boot startup logs");
            error
        }
    };
    match crate::headless::exclusions::runtime::remove_owned_client(
        ctx.container_mgr, ctx.dirs, index, stopped, guard, transition,
    ).await {
        Ok(()) => error,
        Err(cleanup) => error.context(format!(
            "first-boot cleanup failed; owned container/runtime retained for diagnosis; resolve before retrying: {cleanup:#}"
        )),
    }
}

#[cfg(test)]
#[path = "converge/bootstrap_lifecycle_tests.rs"]
mod bootstrap_lifecycle_tests;
#[cfg(test)]
#[path = "converge/bootstrap_publication_tests.rs"]
mod bootstrap_publication_tests;

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    #[test]
    fn scale_down_reuse_and_container_only_recreation_preserve_generation_boundaries() {
        for case in ["generation-scale", "generation-container"] {
            crate::headless::exclusions::test_support::run(
                "client::converge::tests::scale_down_reuse_and_container_only_recreation_preserve_generation_boundaries",
                case,
                |f| async move {
                    crate::headless::exclusions::test_support::seed_generation(&f, &[1, 2]);
                    let journal = f.dirs.root.join("headless-policy/client-1/journal.json");
                    let before_bytes = std::fs::read(&journal).unwrap();
                    let before: serde_json::Value = serde_json::from_slice(&before_bytes).unwrap();
                    let peer = f.dirs.root.join("headless-policy/client-2/journal.json");
                    let peer_before = std::fs::read(&peer).unwrap();
                    let config = crate::config::Config::default();
                    let hc = crate::config::HeadlessConfig::default();
                    let spt = crate::spt::server::SptClient::new("127.0.0.1", 1).unwrap();
                    let forge = crate::forge::client::ForgeClient::new().unwrap();
                    let flag = Default::default();
                    let ctx = super::ConvergeContext {
                        container_mgr: &f.manager, headless_config: &hc, config: &config,
                        dirs: &f.dirs, spt_client: &spt, forge: &forge, converging: &flag, db: &f.db,
                    };
                    let transition = crate::server_transition::acquire(&f.dirs).await.unwrap();
                    let guards = crate::headless::exclusions::lifecycle::acquire_all(&f.dirs).unwrap();
                    let scaling = std::env::var("QUMA_TASK2_CASE").unwrap() == "generation-scale";
                    if scaling {
                        // Deliberately no server Fika config: this bounds the test
                        // after real excess-client teardown, before server access.
                        assert!(super::remove_excess_clients(&ctx, 1, 0, &guards, &transition, None).await.is_err());
                        assert!(!f.dirs.headless_overlay(1).exists());
                    } else {
                        super::remove_all_managed_containers(&f.manager, &f.dirs, &guards, &transition).await.unwrap();
                        assert_eq!(std::fs::read(&journal).unwrap(), before_bytes);
                    }
                    assert_eq!(std::fs::read(peer).unwrap(), peer_before);
                    let cfg = f.dirs.headless_upper(1).join("BepInEx/config/com.fika.core.cfg");
                    std::fs::create_dir_all(cfg.parent().unwrap()).unwrap();
                    std::fs::write(cfg, "[Network]\nUDPPort = 0\n").unwrap();
                    super::create_client_container(&ctx, 1, Some("profile".into()), false,
                        &crate::numa::NumaTopology::empty(), None, guards[0].clone(), transition.clone()).await.unwrap();
                    let after: serde_json::Value = serde_json::from_slice(&std::fs::read(journal).unwrap()).unwrap();
                    if !scaling {
                        assert_eq!(after["generation"], before["generation"]);
                        assert_eq!(after["entries"]["BepInEx/plugins/Excluded.dll"]["mask"], before["entries"]["BepInEx/plugins/Excluded.dll"]["mask"]);
                    }
                },
            );
        }
    }

    #[test]
    fn destroyed_overlay_generation_can_prepare_reused_index() {
        use crate::headless::exclusions::{
            reconcile_private_overlay, PolicyOperationGuard, PolicySnapshot,
        };
        let temp = tempfile::tempdir().unwrap();
        let dirs = crate::dirs::QumaDirs::from_root(temp.path().to_owned());
        let relative = "BepInEx/plugins/Excluded.dll";
        for root in [
            dirs.headless_base.clone(),
            dirs.mod_overlay(),
            dirs.headless_upper(1),
        ] {
            std::fs::create_dir_all(root.join("BepInEx/plugins")).unwrap();
            std::fs::write(root.join(relative), b"published").unwrap();
        }
        std::fs::create_dir_all(dirs.headless_work(1)).unwrap();
        let db = crate::db::Database::open_in_memory().unwrap();
        let id = db
            .insert_mod(None, None, "Excluded", None, "1", "local", None, None)
            .unwrap();
        db.save_groups_atomic(&[(
            "No Headless".into(),
            "no-headless".into(),
            "optional".into(),
            true,
            vec![id],
        )])
        .unwrap();
        let hash = format!("{:032x}", xxhash_rust::xxh3::xxh3_128(b"published"));
        db.insert_file(id, relative, Some(&hash), Some(9)).unwrap();
        let policy = PolicySnapshot::load(&db).unwrap();
        let guard = PolicyOperationGuard::acquire(&dirs, 1).unwrap();
        reconcile_private_overlay(&dirs, &policy, 1, &guard).unwrap();
        let journal = dirs.root.join("headless-policy/client-1/journal.json");
        let populated: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&journal).unwrap()).unwrap();
        assert!(
            populated["entries"][relative]["mask"].is_object(),
            "requires real native lower whiteout ownership"
        );
        assert!(dirs
            .root
            .join("headless-policy/client-1/quarantine")
            .join(relative)
            .join(&hash)
            .is_file());
        crate::headless::exclusions::destroy_private_overlay(&dirs, 1, &guard).unwrap();
        std::fs::create_dir_all(dirs.headless_upper(1)).unwrap();
        std::fs::create_dir_all(dirs.headless_work(1)).unwrap();
        reconcile_private_overlay(&dirs, &policy, 1, &guard)
            .expect("first preparation of replacement generation must reapply exclusions");
    }

    #[test]
    fn convergence_restarts_prepare_and_refuse_invalid_policy() {
        for case in ["memory", "memory-invalid"] {
            crate::headless::exclusions::test_support::run(
                "client::converge::tests::convergence_restarts_prepare_and_refuse_invalid_policy",
                case,
                |f| async move {
                    let invalid = std::env::var("QUMA_TASK2_CASE").unwrap() == "memory-invalid";
                    if invalid {
                        f.db.lock()
                            .conn()
                            .execute("DROP TABLE mod_groups", [])
                            .unwrap();
                    }
                    let config = crate::config::Config::default();
                    let hc = crate::config::HeadlessConfig::default();
                    let spt = crate::spt::server::SptClient::new("127.0.0.1", 1).unwrap();
                    let forge = crate::forge::client::ForgeClient::new().unwrap();
                    let flag = Default::default();
                    let ctx = super::ConvergeContext {
                        container_mgr: &f.manager,
                        headless_config: &hc,
                        config: &config,
                        dirs: &f.dirs,
                        spt_client: &spt,
                        forge: &forge,
                        converging: &flag,
                        db: &f.db,
                    };
                    let transition = crate::server_transition::acquire(&f.dirs).await.unwrap();
                    let guards =
                        crate::headless::exclusions::lifecycle::acquire_all(&f.dirs).unwrap();
                    let result =
                        super::restart_running_clients(&ctx, 1, &guards, &transition).await;
                    if invalid {
                        assert!(result.is_err());
                    } else {
                        result.unwrap();
                    }
                },
            );
        }
    }
    async fn assert_copied_up_publication_refused(
        f: &crate::headless::exclusions::test_support::Fixture,
        config: &crate::config::Config,
        mod_id: i64,
        remove: bool,
        guards: Vec<Arc<crate::headless::exclusions::PolicyOperationGuard>>,
        transition: Arc<crate::server_transition::TransitionGuard>,
    ) {
        use std::io::Write;
        const RELATIVE: &str = "BepInEx/plugins/Included.dll";
        let upper = f.dirs.headless_upper(1).join(RELATIVE);
        assert!(
            !upper.exists(),
            "creation must start with an included shared-only DLL"
        );
        assert_eq!(
            std::fs::read(f.dirs.headless_runtime(1).join(RELATIVE)).unwrap(),
            b"Included.dll"
        );
        std::fs::write(f.dirs.headless_runtime(1).join(RELATIVE), b"Included.dll").unwrap();
        assert_eq!(
            std::fs::read(&upper).unwrap(),
            b"Included.dll",
            "write must really copy up through FUSE"
        );
        let journal_path = f.dirs.root.join("headless-policy/client-1/journal.json");
        let journal_before = std::fs::read(&journal_path).unwrap();
        let journal: serde_json::Value = serde_json::from_slice(&journal_before).unwrap();
        assert!(
            journal["entries"].get(RELATIVE).is_none(),
            "copy-up must not invent exclusion ownership"
        );

        // Stop the just-created inspected ID under the retained root/client leases,
        // then obtain strict stopped proof for the production idempotent stop/unmount.
        let info = f.manager.inspect("fika-headless-1").await.unwrap();
        f.manager.stop(info.id.as_deref().unwrap()).await.unwrap();
        let stopped =
            crate::headless::exclusions::runtime::inspect_stopped_client(&f.manager, &f.dirs, 1)
                .await
                .unwrap();
        crate::headless::exclusions::runtime::stop_owned_client(
            &f.manager,
            &f.dirs,
            1,
            stopped,
            guards[0].clone(),
            transition.clone(),
        )
        .await
        .unwrap();
        assert!(!f.dirs.headless_overlay_mount(1).is_mounted().unwrap());
        let prepared = crate::server_transition::prepare_update(
            transition,
            config,
            &f.dirs,
            Some(&f.manager),
            None,
        )
        .await
        .unwrap();
        let publication = crate::server_transition::prepare_publication_with_guards(
            prepared,
            &f.dirs,
            Some(&f.manager),
            guards,
        )
        .await
        .unwrap();

        let archive = f.dirs.root.join("pending-included-v2.zip");
        let mut zip = zip::ZipWriter::new(std::fs::File::create(&archive).unwrap());
        zip.start_file(RELATIVE, zip::write::SimpleFileOptions::default())
            .unwrap();
        zip.write_all(b"updated DLL").unwrap();
        zip.finish().unwrap();
        let archive_before = std::fs::read(&archive).unwrap();
        let db = f.db.lock();
        let paths_json = serde_json::to_string(&[RELATIVE]).unwrap();
        db.insert_pending_update(mod_id, 2, "2.0.0", &paths_json, &paths_json)
            .unwrap();
        let pending_before = db.list_pending_updates().unwrap().pop().unwrap();
        let files_before = db.get_files_for_mod(mod_id).unwrap();
        assert_eq!(files_before.len(), 1);
        let before = &files_before[0];
        let result = if remove {
            crate::ops::remove_mod_by_id(&publication, &db, &f.dirs, config, mod_id)
        } else {
            crate::ops::update_mod_from_archive(
                &publication,
                &db,
                &f.dirs,
                config,
                mod_id,
                Some(2),
                "2.0.0",
                &archive,
                None,
            )
        };
        let error = format!("{:#}", result.unwrap_err());
        assert!(error.contains("private headless client 1 shadows publication BepInEx/plugins/Included.dll"), "must refuse the actual unknown copy-up before mutation, not fail incidentally: {error}");
        assert_eq!(std::fs::read(&upper).unwrap(), b"Included.dll");
        assert_eq!(
            std::fs::read(f.dirs.mod_overlay().join(RELATIVE)).unwrap(),
            b"Included.dll"
        );
        assert!(!f.dirs.headless_base.join(RELATIVE).exists());
        let installed = db.get_mod(mod_id).unwrap().unwrap();
        assert_eq!(installed.version, "1.0.0");
        assert_eq!(installed.forge_version_id, Some(1));
        assert!(!installed.disabled);
        let files_after = db.get_files_for_mod(mod_id).unwrap();
        assert_eq!(files_after.len(), 1);
        let after = &files_after[0];
        assert_eq!(
            (
                &after.id,
                &after.mod_id,
                &after.addon_id,
                &after.file_path,
                &after.file_hash,
                &after.file_size,
                &after.source,
                after.legacy_pending
            ),
            (
                &before.id,
                &before.mod_id,
                &before.addon_id,
                &before.file_path,
                &before.file_hash,
                &before.file_size,
                &before.source,
                before.legacy_pending
            )
        );
        let pending_after = db.list_pending_updates().unwrap();
        assert_eq!(
            pending_after.len(),
            1,
            "refusal must retain pending evidence"
        );
        let after = &pending_after[0];
        assert_eq!(
            (
                after.id,
                after.mod_db_id,
                after.version_id,
                &after.version_str,
                &after.new_file_paths,
                &after.old_file_paths,
                &after.started_at,
                &after.item_type,
                after.forge_addon_id
            ),
            (
                pending_before.id,
                pending_before.mod_db_id,
                pending_before.version_id,
                &pending_before.version_str,
                &pending_before.new_file_paths,
                &pending_before.old_file_paths,
                &pending_before.started_at,
                &pending_before.item_type,
                pending_before.forge_addon_id
            )
        );
        assert_eq!(
            db.count_backups_for_mod(401).unwrap(),
            0,
            "private-shadow refusal must precede backup"
        );
        assert_eq!(std::fs::read(archive).unwrap(), archive_before);
        assert_eq!(std::fs::read(journal_path).unwrap(), journal_before);
    }

    fn run_clean_shared_creation(test_name: &str, case: &str) {
        crate::headless::exclusions::test_support::run(test_name, case, |f| async move {
            let case = std::env::var("QUMA_TASK2_CASE").unwrap();
            let copied_up = case.starts_with("unit1d-copied-up-");
            for name in [
                "Fika.Core.dll",
                "Fika.Headless.dll",
                "Included.dll",
                "Excluded.dll",
            ] {
                let relative = format!("BepInEx/plugins/{name}");
                let path = f.dirs.mod_overlay().join(&relative);
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(path, name.as_bytes()).unwrap();
                assert!(!f.dirs.headless_base.join(&relative).exists());
                assert!(!f.dirs.headless_upper(1).join(&relative).exists());
            }
            if std::env::var("QUMA_TASK2_CASE").unwrap() == "shared-excluded" {
                let db = f.db.lock();
                let id = db
                    .insert_mod(None, None, "Excluded", None, "1", "local", None, None)
                    .unwrap();
                db.save_groups_atomic(&[(
                    "No Headless".into(),
                    "no-headless".into(),
                    "optional".into(),
                    true,
                    vec![id],
                )])
                .unwrap();
                let bytes = b"Excluded.dll";
                let hash = format!("{:032x}", xxhash_rust::xxh3::xxh3_128(bytes));
                db.insert_file(
                    id,
                    "BepInEx/plugins/Excluded.dll",
                    Some(&hash),
                    Some(bytes.len() as i64),
                )
                .unwrap();
            }
            let mod_id = copied_up.then(|| {
                let db = f.db.lock();
                let id = db
                    .insert_mod(
                        Some(401),
                        Some(1),
                        "Included",
                        None,
                        "1.0.0",
                        "forge",
                        None,
                        None,
                    )
                    .unwrap();
                let hash = format!("{:032x}", xxhash_rust::xxh3::xxh3_128(b"Included.dll"));
                db.insert_file(id, "BepInEx/plugins/Included.dll", Some(&hash), Some(12))
                    .unwrap();
                id
            });
            let config = crate::config::Config {
                server_container: copied_up.then(|| "spt-server".into()),
                ..Default::default()
            };
            let hc = crate::config::HeadlessConfig::default();
            let spt = crate::spt::server::SptClient::new("127.0.0.1", 1).unwrap();
            let forge = crate::forge::client::ForgeClient::new().unwrap();
            let flag = Default::default();
            let ctx = super::ConvergeContext {
                container_mgr: &f.manager,
                headless_config: &hc,
                config: &config,
                dirs: &f.dirs,
                spt_client: &spt,
                forge: &forge,
                converging: &flag,
                db: &f.db,
            };
            let transition = crate::server_transition::acquire(&f.dirs).await.unwrap();
            let guards = crate::headless::exclusions::lifecycle::acquire_all(&f.dirs).unwrap();
            super::create_client_container(
                &ctx,
                1,
                Some("profile".into()),
                false,
                &crate::numa::NumaTopology::empty(),
                None,
                guards[0].clone(),
                transition.clone(),
            )
            .await
            .unwrap();
            for name in [
                "Fika.Core.dll",
                "Fika.Headless.dll",
                "Included.dll",
                "Excluded.dll",
            ] {
                let relative = format!("BepInEx/plugins/{name}");
                assert_eq!(
                    std::fs::read(f.dirs.mod_overlay().join(&relative)).unwrap(),
                    name.as_bytes()
                );
                assert!(!f.dirs.headless_base.join(&relative).exists());
            }
            if let Some(mod_id) = mod_id {
                assert_copied_up_publication_refused(
                    &f,
                    &config,
                    mod_id,
                    case == "unit1d-copied-up-remove",
                    guards,
                    transition,
                )
                .await;
            }
        });
    }

    #[test]
    fn new_client_copied_up_plugin_update_is_current_or_refused() {
        run_clean_shared_creation(
            "client::converge::tests::new_client_copied_up_plugin_update_is_current_or_refused",
            "unit1d-copied-up-update",
        );
    }

    #[test]
    fn new_client_copied_up_plugin_remove_never_resurrects() {
        run_clean_shared_creation(
            "client::converge::tests::new_client_copied_up_plugin_remove_never_resurrects",
            "unit1d-copied-up-remove",
        );
    }

    #[test]
    fn clean_base_shared_plugins_visible_before_first_boot() {
        run_clean_shared_creation(
            "client::converge::tests::clean_base_shared_plugins_visible_before_first_boot",
            "clean-shared",
        );
    }

    #[test]
    fn shared_only_excluded_plugin_is_masked() {
        run_clean_shared_creation(
            "client::converge::tests::shared_only_excluded_plugin_is_masked",
            "shared-excluded",
        );
    }

    #[test]
    fn creation_patches_existing_fika_config_only_while_unmounted() {
        crate::headless::exclusions::test_support::run(
            "client::converge::tests::creation_patches_existing_fika_config_only_while_unmounted",
            "unit1d-existing-config",
            |f| async move {
                const RELATIVE: &str = "BepInEx/config/com.fika.core.cfg";
                const ORIGINAL: &str = "# Keep this comment\n[Network]\nUDP Port = 9\nForce IP = 192.0.2.10\nUse UPnP = true\n\n[Hidden]\nLast Version = 0.0.0\n\n[User Settings]\nCustom Setting = keep me\n";
                const PATCHED: &str = "# Keep this comment\n[Network]\nUDP Port = 27000\nForce IP = 198.51.100.42\nUse UPnP = false\n\n[Hidden]\nLast Version = 9.8.7\n\n[User Settings]\nCustom Setting = keep me\n";
                for (root, bytes) in [
                    (f.dirs.headless_upper(1), ORIGINAL),
                    (
                        f.dirs.headless_base.clone(),
                        "[Network]\nUDP Port = 10001\n",
                    ),
                    (f.dirs.mod_overlay(), "[Network]\nUDP Port = 10002\n"),
                ] {
                    let path = root.join(RELATIVE);
                    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                    std::fs::write(path, bytes).unwrap();
                }
                let config = crate::config::Config::default();
                let hc = crate::config::HeadlessConfig {
                    base_udp_port: 27000,
                    force_ip: Some("198.51.100.42".into()),
                    use_upnp: false,
                    ..Default::default()
                };
                let spt = crate::spt::server::SptClient::new("127.0.0.1", 1).unwrap();
                let forge = crate::forge::client::ForgeClient::new().unwrap();
                let flag = Default::default();
                let ctx = super::ConvergeContext {
                    container_mgr: &f.manager,
                    headless_config: &hc,
                    config: &config,
                    dirs: &f.dirs,
                    spt_client: &spt,
                    forge: &forge,
                    converging: &flag,
                    db: &f.db,
                };
                let transition = crate::server_transition::acquire(&f.dirs).await.unwrap();
                let guard = crate::headless::exclusions::lifecycle::acquire(&f.dirs, 1).unwrap();
                super::create_client_container(
                    &ctx,
                    1,
                    Some("profile".into()),
                    false,
                    &crate::numa::NumaTopology::empty(),
                    Some("9.8.7"),
                    guard,
                    transition,
                )
                .await
                .unwrap();

                let mountinfo = std::fs::read_to_string(
                    f.dirs.root.join("fika-before-first-unmount.mountinfo"),
                )
                .unwrap();
                let target = f.dirs.headless_runtime(1);
                assert!(
                    mountinfo.lines().any(|line| {
                        line.split_whitespace().nth(4) == target.to_str()
                            && line.contains(" - fuse.fuse-overlayfs ")
                    }),
                    "the observed config must belong to an actually mounted canonical FUSE view"
                );
                assert_eq!(
                    std::fs::read_to_string(f.dirs.root.join("fika-before-first-unmount.cfg"))
                        .unwrap(),
                    ORIGINAL,
                    "physical Fika config was patched before the canonical FUSE view was unmounted"
                );
                assert_eq!(
                    std::fs::read_to_string(f.dirs.root.join("fika-before-mount.cfg")).unwrap(),
                    PATCHED,
                    "managed Fika patches must be complete before remount, not after preparation returns"
                );
                for root in [f.dirs.headless_upper(1), f.dirs.headless_runtime(1)] {
                    assert_eq!(
                        std::fs::read_to_string(root.join(RELATIVE)).unwrap(),
                        PATCHED
                    );
                }
                assert_eq!(
                    std::fs::read_to_string(f.dirs.headless_base.join(RELATIVE)).unwrap(),
                    "[Network]\nUDP Port = 10001\n"
                );
                assert_eq!(
                    std::fs::read_to_string(f.dirs.mod_overlay().join(RELATIVE)).unwrap(),
                    "[Network]\nUDP Port = 10002\n"
                );
            },
        );
    }

    #[test]
    fn creation_prepares_before_initial_boot_and_refuses_bad_policy_or_identity() {
        for case in [
            "valid",
            "invalid",
            "wrong-id",
            "cancel",
            "native",
            "preconfigured",
            "boot-policy-change",
        ] {
            crate::headless::exclusions::test_support::run(
                "client::converge::tests::creation_prepares_before_initial_boot_and_refuses_bad_policy_or_identity",
                case,
                |f| async move {
                    let case = std::env::var("QUMA_TASK2_CASE").unwrap();
                    if case == "invalid" { f.db.lock().conn().execute("DROP TABLE mod_groups", []).unwrap(); }
                    if case=="cancel" || case=="native" {
                        let db=f.db.lock();let id=db.insert_mod(None,None,"Excluded",None,"1","local",None,None).unwrap();
                        db.save_groups_atomic(&[("No Headless".into(),"no-headless".into(),"optional".into(),true,vec![id])]).unwrap();
                        let bytes=b"published";let hash=format!("{:032x}",xxhash_rust::xxh3::xxh3_128(bytes));
                        db.insert_file(id,"BepInEx/plugins/Excluded.dll",Some(&hash),Some(9)).unwrap();
                        for root in [f.dirs.headless_upper(1),f.dirs.headless_base.clone(),f.dirs.mod_overlay()] {std::fs::create_dir_all(root.join("BepInEx/plugins")).unwrap();std::fs::write(root.join("BepInEx/plugins/Excluded.dll"),bytes).unwrap();}
                    }
                    let config = crate::config::Config::default();
                    let hc = crate::config::HeadlessConfig::default();
                    let spt = crate::spt::server::SptClient::new("127.0.0.1", 1).unwrap();
                    let forge = crate::forge::client::ForgeClient::new().unwrap();
                    let flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
                    let ctx = super::ConvergeContext {container_mgr:&f.manager,headless_config:&hc,config:&config,dirs:&f.dirs,spt_client:&spt,forge:&forge,converging:&flag,db:&f.db};
                    let transition = crate::server_transition::acquire(&f.dirs).await.unwrap();
                    let guard = crate::headless::exclusions::lifecycle::acquire(&f.dirs,1).unwrap();
                    let topology=crate::numa::NumaTopology::empty();
                    let mut future = Box::pin(super::create_client_container(&ctx,1,Some("profile".into()),false,&topology,None,guard,transition));
                    if case=="cancel" {
                        let entered=f.dirs.root.join("entered");
                        tokio::time::timeout(std::time::Duration::from_secs(10),async {
                            loop {tokio::select! { result=&mut future=>panic!("preparation ended before cancellation: {result:?}"),_ = tokio::time::sleep(std::time::Duration::from_millis(5))=>{if entered.exists(){break}}}}
                        }).await.unwrap();
                        drop(future);
                        let retained=crate::headless::exclusions::PolicyOperationGuard::acquire(&f.dirs,1).is_err();
                        let installation_retained = crate::server_transition::TransitionGuard::try_acquire(&f.dirs).is_err();
                        std::fs::write(f.dirs.root.join("release"),b"go").unwrap();
                        assert!(retained,"detached blocking work lost guard");
                        assert!(installation_retained, "detached blocking work lost installation ownership");
                        tokio::time::timeout(std::time::Duration::from_secs(10),async {loop {if let Ok(guard)=crate::headless::exclusions::PolicyOperationGuard::acquire(&f.dirs,1){drop(guard);break}tokio::time::sleep(std::time::Duration::from_millis(5)).await;}}).await.unwrap();
                        let journal=std::fs::read_to_string(f.dirs.root.join("headless-policy/client-1/journal.json")).unwrap();assert!(journal.contains("hidden"));
                    } else {
                        let result=future.await;
                        if ["valid","native","preconfigured"].contains(&case.as_str()) { result.unwrap(); } else { assert!(result.is_err(), "unsafe creation must refuse"); }
                        if case=="native" {assert_eq!(std::fs::read(f.dirs.headless_base.join("BepInEx/plugins/Excluded.dll")).unwrap(),b"published");assert_eq!(std::fs::read(f.dirs.mod_overlay().join("BepInEx/plugins/Excluded.dll")).unwrap(),b"published");}
                    }
                },
            );
        }
    }
    use super::*;
    use crate::config::HeadlessClientDef;
    use std::collections::HashSet;

    #[test]
    fn headless_firstboot_window_covers_measured_locale_load() {
        assert!(
            (120..=300).contains(&FIKA_CONFIG_GENERATION_TIMEOUT_SECS),
            "First boot generated config between60–90s; allow margin but keep the wait bounded"
        );
    }

    #[test]
    fn headless_assignments_never_use_human_profiles() {
        let profiles = vec![
            profiles::SptProfile {
                aid: "human-id".into(),
                username: "player".into(),
            },
            profiles::SptProfile {
                aid: "headless-id".into(),
                username: "headless_generated".into(),
            },
        ];
        assert!(headless_profile_assignments(&profiles, &HashSet::new(), 2).is_err());
        assert_eq!(
            headless_profile_assignments(&profiles, &HashSet::new(), 1).unwrap(),
            vec!["headless-id".to_string()]
        );
        assert!(
            headless_profile_assignments(&profiles, &HashSet::from(["headless-id".into()]), 1)
                .is_err()
        );
        assert!(headless_profile_assignments(&profiles, &HashSet::new(), 0)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn fika_headless_version_marker_written_and_read() {
        let tmp = tempfile::tempdir().unwrap();
        let marker_path = tmp.path().join(".fika-headless-version");

        // No marker file yet
        assert!(!marker_path.exists());

        // Write a marker
        std::fs::write(&marker_path, "v2.1.3").unwrap();
        assert_eq!(
            std::fs::read_to_string(&marker_path).unwrap().trim(),
            "v2.1.3"
        );

        // Overwrite with new version
        std::fs::write(&marker_path, "v2.2.0").unwrap();
        assert_eq!(
            std::fs::read_to_string(&marker_path).unwrap().trim(),
            "v2.2.0"
        );
    }

    #[test]
    fn discover_new_profiles_finds_diff() {
        let tmp = tempfile::tempdir().unwrap();
        let profiles_dir = tmp.path();
        std::fs::write(profiles_dir.join("existing123.json"), "{}").unwrap();
        std::fs::write(profiles_dir.join("new456.json"), "{}").unwrap();

        let before: HashSet<String> = ["existing123".to_string()].into_iter().collect();
        let new = discover_new_profiles(profiles_dir, &before);
        assert_eq!(new, vec!["new456"]);
    }

    #[test]
    fn container_name_for_index() {
        assert_eq!(client_container_name(1), "fika-headless-1");
        assert_eq!(client_container_name(10), "fika-headless-10");
    }

    #[test]
    fn client_udp_port() {
        assert_eq!(client_port(25565, 1).unwrap(), 25565);
        assert_eq!(client_port(25565, 3).unwrap(), 25567);
    }

    #[test]
    fn setup_client_overlay_creates_dirs() {
        let tmp = tempfile::tempdir().unwrap();
        let dirs = QumaDirs::from_root(tmp.path().to_owned());
        let overlay_dir = dirs.headless_overlay(1);
        std::fs::create_dir_all(&dirs.headless_base).unwrap();

        setup_client_overlay(&dirs, 1, false).unwrap();

        assert!(overlay_dir.join("upper").is_dir());
        assert!(overlay_dir.join("work").is_dir());
        assert!(overlay_dir.join("wine-prefix").is_dir());
    }

    #[test]
    fn container_name_collision_detected() {
        let managed = vec!["fika-headless-1".to_string()];
        let all_matching_name = vec!["fika-headless-1".to_string(), "fika-headless-2".to_string()];
        let conflicts = find_name_conflicts(&managed, &all_matching_name, 3);
        // fika-headless-2 exists but isn't managed, fika-headless-3 doesn't exist
        assert_eq!(conflicts, vec!["fika-headless-2"]);
    }

    #[test]
    fn fika_client_detected_by_dll() {
        let tmp = tempfile::tempdir().unwrap();
        let plugins = tmp.path().join("BepInEx/plugins");
        std::fs::create_dir_all(&plugins).unwrap();
        std::fs::write(plugins.join("Fika.Core.dll"), b"fake dll").unwrap();

        assert!(is_fika_client_present(tmp.path()));
    }

    #[test]
    fn fika_client_detected_by_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let fika_dir = tmp.path().join("BepInEx/plugins/Fika.Core");
        std::fs::create_dir_all(&fika_dir).unwrap();
        std::fs::write(fika_dir.join("Fika.Core.dll"), b"fake dll").unwrap();

        assert!(is_fika_client_present(tmp.path()));
    }

    #[test]
    fn fika_client_not_detected_when_absent() {
        let tmp = tempfile::tempdir().unwrap();
        let plugins = tmp.path().join("BepInEx/plugins");
        std::fs::create_dir_all(&plugins).unwrap();
        std::fs::write(plugins.join("SomeOtherMod.dll"), b"other").unwrap();

        assert!(!is_fika_client_present(tmp.path()));
    }

    #[test]
    fn fika_client_not_detected_no_plugins_dir() {
        let tmp = tempfile::tempdir().unwrap();
        // No BepInEx/plugins directory at all
        assert!(!is_fika_client_present(tmp.path()));
    }

    #[test]
    fn fika_client_detected_by_fika_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let fika_dir = tmp.path().join("BepInEx/plugins/Fika");
        std::fs::create_dir_all(&fika_dir).unwrap();
        std::fs::write(fika_dir.join("Fika.Core.dll"), b"fake dll").unwrap();

        assert!(is_fika_client_present(tmp.path()));
    }

    #[tokio::test]
    async fn review_regression_numa_missing_profile_preserves_existing_container() {
        for profile in [None, Some(String::new()), Some("   ".to_string())] {
            let changed = std::cell::Cell::new(false);
            let effects = &changed;
            let result = recreate_assigned_client(profile, |profile| async move {
                effects.set(true);
                anyhow::ensure!(!profile.trim().is_empty(), "replacement profile missing");
                Ok(())
            })
            .await;
            assert!(result.is_err());
            assert!(
                !changed.get(),
                "stop/remove callback ran before validating the replacement profile"
            );
        }
        let changed = std::cell::Cell::new(false);
        let effects = &changed;
        recreate_assigned_client(Some("assigned".to_string()), |profile| async move {
            assert_eq!(profile, "assigned");
            effects.set(true);
            Ok(())
        })
        .await
        .unwrap();
        assert!(changed.get());
    }

    #[test]
    fn fika_compat_mod_not_false_positive() {
        let tmp = tempfile::tempdir().unwrap();
        let plugins = tmp.path().join("BepInEx/plugins");
        std::fs::create_dir_all(&plugins).unwrap();
        // "Fika.Compat" should NOT trigger detection — only "Fika.Core" matters
        std::fs::write(plugins.join("Fika.Compat.dll"), b"compat mod").unwrap();

        assert!(!is_fika_client_present(tmp.path()));
    }

    #[test]
    fn write_fika_udp_port_updates_config() {
        let tmp = tempfile::tempdir().unwrap();
        let config_dir = tmp.path().join("BepInEx/config");
        std::fs::create_dir_all(&config_dir).unwrap();

        let cfg_path = config_dir.join("com.fika.core.cfg");
        std::fs::write(
            &cfg_path,
            "[Network]\n\n## UDP Port\n# Setting type: UInt16\n# Default value: 25565\nUDP Port = 25565\n",
        )
        .unwrap();

        write_fika_udp_port(tmp.path(), 25567).unwrap();

        let content = std::fs::read_to_string(&cfg_path).unwrap();
        assert!(content.contains("UDP Port = 25567"));
        assert!(!content.contains("UDP Port = 25565"));
    }

    #[test]
    fn write_fika_udp_port_seeds_config_when_missing() {
        let tmp = tempfile::tempdir().unwrap();
        let result = write_fika_udp_port(tmp.path(), 25567);
        assert!(result.is_ok());

        let cfg_path = tmp.path().join("BepInEx/config/com.fika.core.cfg");
        assert!(cfg_path.exists());
        let content = std::fs::read_to_string(cfg_path).unwrap();
        assert!(content.contains("UDP Port = 25567"));
    }

    #[test]
    fn write_fika_upnp_updates_config() {
        let tmp = tempfile::tempdir().unwrap();
        let config_dir = tmp.path().join("BepInEx/config");
        std::fs::create_dir_all(&config_dir).unwrap();

        let cfg_path = config_dir.join("com.fika.core.cfg");
        std::fs::write(
            &cfg_path,
            "[Network]\n\n## Use UPnP\n# Setting type: Boolean\n# Default value: false\nUse UPnP = false\n",
        )
        .unwrap();

        write_fika_upnp(tmp.path(), true).unwrap();

        let content = std::fs::read_to_string(&cfg_path).unwrap();
        assert!(content.contains("Use UPnP = true"));
        assert!(!content.contains("Use UPnP = false"));
    }

    #[test]
    fn write_fika_upnp_no_config_file_is_ok() {
        let tmp = tempfile::tempdir().unwrap();
        let result = write_fika_upnp(tmp.path(), true);
        assert!(result.is_ok());
    }

    #[test]
    fn resolve_numa_raw_cpuset_overrides_node() {
        let h = HeadlessConfig {
            numa_node: Some(0),
            clients: vec![HeadlessClientDef {
                cpuset_cpus: Some("16-23".to_string()),
                cpuset_mems: Some("2".to_string()),
                ..Default::default()
            }],
            ..Default::default()
        };
        let tmp = tempfile::tempdir().unwrap();
        crate::numa::tests::mock_sysfs(tmp.path(), &[(0, "0-7"), (1, "8-15")]);
        let topo = crate::numa::NumaTopology::detect_from(tmp.path()).unwrap();
        let (cpus, mems) = resolve_numa_cpuset(&h, 0, &topo).unwrap();
        assert_eq!(cpus, Some("16-23".to_string()));
        assert_eq!(mems, Some("2".to_string()));
    }

    #[test]
    fn resolve_numa_per_client_node_overrides_global() {
        let h = HeadlessConfig {
            numa_node: Some(0),
            clients: vec![HeadlessClientDef {
                numa_node: Some(1),
                ..Default::default()
            }],
            ..Default::default()
        };
        let tmp = tempfile::tempdir().unwrap();
        crate::numa::tests::mock_sysfs(tmp.path(), &[(0, "0-7"), (1, "8-15")]);
        let topo = crate::numa::NumaTopology::detect_from(tmp.path()).unwrap();
        let (cpus, mems) = resolve_numa_cpuset(&h, 0, &topo).unwrap();
        assert_eq!(cpus, Some("8-15".to_string()));
        assert_eq!(mems, None); // memory not pinned — avoids per-node OOM ceiling
    }

    #[test]
    fn resolve_numa_auto_round_robin() {
        let h = HeadlessConfig {
            numa_auto: true,
            clients: vec![
                HeadlessClientDef::default(),
                HeadlessClientDef::default(),
                HeadlessClientDef::default(),
            ],
            ..Default::default()
        };
        let tmp = tempfile::tempdir().unwrap();
        crate::numa::tests::mock_sysfs(tmp.path(), &[(0, "0-7"), (1, "8-15")]);
        let topo = crate::numa::NumaTopology::detect_from(tmp.path()).unwrap();

        let (cpus0, mems0) = resolve_numa_cpuset(&h, 0, &topo).unwrap();
        let (cpus1, mems1) = resolve_numa_cpuset(&h, 1, &topo).unwrap();
        let (cpus2, mems2) = resolve_numa_cpuset(&h, 2, &topo).unwrap();

        assert_eq!(cpus0, Some("0-7".to_string()));
        assert_eq!(mems0, None); // memory not pinned — avoids per-node OOM ceiling
        assert_eq!(cpus1, Some("8-15".to_string()));
        assert_eq!(mems1, None);
        assert_eq!(cpus2, Some("0-7".to_string())); // wraps around
        assert_eq!(mems2, None);
    }

    #[test]
    fn resolve_numa_auto_pins_memory_when_configured() {
        let h = HeadlessConfig {
            numa_auto: true,
            numa_pin_memory: true,
            clients: vec![HeadlessClientDef::default(), HeadlessClientDef::default()],
            ..Default::default()
        };
        let tmp = tempfile::tempdir().unwrap();
        crate::numa::tests::mock_sysfs(tmp.path(), &[(0, "0-7"), (1, "8-15")]);
        let topo = crate::numa::NumaTopology::detect_from(tmp.path()).unwrap();

        let (cpus0, mems0) = resolve_numa_cpuset(&h, 0, &topo).unwrap();
        let (cpus1, mems1) = resolve_numa_cpuset(&h, 1, &topo).unwrap();

        assert_eq!(cpus0, Some("0-7".to_string()));
        assert_eq!(mems0, Some("0".to_string()));
        assert_eq!(cpus1, Some("8-15".to_string()));
        assert_eq!(mems1, Some("1".to_string()));
    }

    #[test]
    fn resolve_numa_auto_no_nodes_returns_unpinned() {
        let h = HeadlessConfig {
            numa_auto: true,
            clients: vec![HeadlessClientDef::default()],
            ..Default::default()
        };
        let tmp = tempfile::tempdir().unwrap();
        let bogus = tmp.path().join("empty");
        let topo = crate::numa::NumaTopology::detect_from(&bogus).unwrap();
        let (cpus, mems) = resolve_numa_cpuset(&h, 0, &topo).unwrap();
        assert_eq!(cpus, None);
        assert_eq!(mems, None);
    }

    #[test]
    fn resolve_numa_global_default_node() {
        let h = HeadlessConfig {
            numa_node: Some(1),
            clients: vec![HeadlessClientDef::default()],
            ..Default::default()
        };
        let tmp = tempfile::tempdir().unwrap();
        crate::numa::tests::mock_sysfs(tmp.path(), &[(0, "0-7"), (1, "8-15")]);
        let topo = crate::numa::NumaTopology::detect_from(tmp.path()).unwrap();
        let (cpus, mems) = resolve_numa_cpuset(&h, 0, &topo).unwrap();
        assert_eq!(cpus, Some("8-15".to_string()));
        assert_eq!(mems, None); // memory not pinned — avoids per-node OOM ceiling
    }

    #[test]
    fn resolve_numa_no_config_returns_unpinned() {
        let h = HeadlessConfig {
            clients: vec![HeadlessClientDef::default()],
            ..Default::default()
        };
        let tmp = tempfile::tempdir().unwrap();
        crate::numa::tests::mock_sysfs(tmp.path(), &[(0, "0-7")]);
        let topo = crate::numa::NumaTopology::detect_from(tmp.path()).unwrap();
        let (cpus, mems) = resolve_numa_cpuset(&h, 0, &topo).unwrap();
        assert_eq!(cpus, None);
        assert_eq!(mems, None);
    }

    #[test]
    fn resolve_numa_per_client_overrides_auto_round_robin() {
        let h = HeadlessConfig {
            numa_auto: true,
            clients: vec![
                HeadlessClientDef {
                    numa_node: Some(1),
                    ..Default::default()
                },
                HeadlessClientDef::default(), // should get auto-assigned
            ],
            ..Default::default()
        };
        let tmp = tempfile::tempdir().unwrap();
        crate::numa::tests::mock_sysfs(tmp.path(), &[(0, "0-7"), (1, "8-15")]);
        let topo = crate::numa::NumaTopology::detect_from(tmp.path()).unwrap();

        // Client 0 has explicit node 1 — CPU pinned, memory unpinned
        let (cpus0, mems0) = resolve_numa_cpuset(&h, 0, &topo).unwrap();
        assert_eq!(cpus0, Some("8-15".to_string()));
        assert_eq!(mems0, None);

        // Client 1 gets auto round-robin (0-based index 1 % 2 = node 1)
        let (cpus1, mems1) = resolve_numa_cpuset(&h, 1, &topo).unwrap();
        assert_eq!(cpus1, Some("8-15".to_string()));
        assert_eq!(mems1, None);
    }

    #[test]
    fn private_game_ini_affinity_is_independent_and_keeps_lower_layers_immutable() {
        let tmp = tempfile::tempdir().unwrap();
        let dirs = QumaDirs::from_root(tmp.path().to_owned());
        let relative = "SPT/user/sptSettings/Game.ini";
        let base = dirs.headless_base.join(relative);
        let shared = dirs.mod_overlay().join(relative);
        for (path, content) in [
            (
                &base,
                r#"{"SetAffinityToLogicalCores":false,"BaseOnly":17}"#,
            ),
            (
                &shared,
                r#"{"SetAffinityToLogicalCores":false,"SharedOnly":{"keep":true},"FieldOfView":75}"#,
            ),
        ] {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, content).unwrap();
        }
        let lower_hashes =
            [&base, &shared].map(|path| xxhash_rust::xxh3::xxh3_128(&std::fs::read(path).unwrap()));

        for (client, desired) in [(1, false), (2, true)] {
            setup_client_overlay(&dirs, client, desired).unwrap();
            let private = dirs.headless_upper(client).join(relative);
            let value: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&private).unwrap()).unwrap();
            assert_eq!(
                value,
                serde_json::json!({
                    "SetAffinityToLogicalCores": desired,
                    "SharedOnly": {"keep": true},
                    "FieldOfView": 75,
                })
            );
        }
        assert_eq!(
            lower_hashes,
            [&base, &shared]
                .map(|path| { xxhash_rust::xxh3::xxh3_128(&std::fs::read(path).unwrap()) })
        );
    }

    #[test]
    fn private_game_ini_affinity_from_base_seeds_once() {
        let tmp = tempfile::tempdir().unwrap();
        let dirs = QumaDirs::from_root(tmp.path().to_owned());
        let relative = "SPT/user/sptSettings/Game.ini";
        let base = dirs.headless_base.join(relative);
        let shared = dirs.mod_overlay().join(relative);
        std::fs::create_dir_all(base.parent().unwrap()).unwrap();
        let original = br#"{"SetAffinityToLogicalCores":false,"BaseOnly":17}"#;
        std::fs::write(&base, original).unwrap();
        setup_client_overlay(&dirs, 2, true).unwrap();
        assert_eq!(std::fs::read(&base).unwrap(), original);
        let private = dirs.headless_upper(2).join(relative);
        let value: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&private).unwrap()).unwrap();
        assert_eq!(
            value,
            serde_json::json!({"SetAffinityToLogicalCores":true,"BaseOnly":17})
        );

        std::fs::create_dir_all(shared.parent().unwrap()).unwrap();
        let replacement = br#"{"SetAffinityToLogicalCores":true,"SharedOnly":23}"#;
        std::fs::write(&shared, replacement).unwrap();
        setup_client_overlay(&dirs, 2, false).unwrap();
        let value: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&private).unwrap()).unwrap();
        assert_eq!(
            value,
            serde_json::json!({"SetAffinityToLogicalCores":false,"BaseOnly":17})
        );
        assert_eq!(std::fs::read(&base).unwrap(), original);
        assert_eq!(std::fs::read(&shared).unwrap(), replacement);
    }

    #[test]
    fn private_game_ini_affinity_malformed_data_is_not_replaced_or_bypassed() {
        for (layer, malformed) in [(0, "{bad"), (0, "[]"), (1, "{bad"), (2, "{bad")] {
            let tmp = tempfile::tempdir().unwrap();
            let dirs = QumaDirs::from_root(tmp.path().to_owned());
            let relative = "SPT/user/sptSettings/Game.ini";
            let paths = [
                dirs.headless_upper(1).join(relative),
                dirs.mod_overlay().join(relative),
                dirs.headless_base.join(relative),
            ];
            for path in &paths {
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            }
            std::fs::write(
                &paths[2],
                br#"{"SetAffinityToLogicalCores":false,"BaseOnly":17}"#,
            )
            .unwrap();
            std::fs::write(&paths[layer], malformed).unwrap();
            let before = paths.each_ref().map(|path| std::fs::read(path).ok());

            assert!(setup_client_overlay(&dirs, 1, true).is_err());

            assert_eq!(
                paths.each_ref().map(|path| std::fs::read(path).ok()),
                before
            );
        }
    }

    #[test]
    fn private_game_ini_affinity_skips_a_hidden_lower_file() {
        let tmp = tempfile::tempdir().unwrap();
        let dirs = QumaDirs::from_root(tmp.path().to_owned());
        let relative = "SPT/user/sptSettings/Game.ini";
        let base = dirs.headless_base.join(relative);
        let whiteout = dirs.mod_overlay().join("SPT/user/sptSettings/.wh.Game.ini");
        std::fs::create_dir_all(base.parent().unwrap()).unwrap();
        std::fs::create_dir_all(whiteout.parent().unwrap()).unwrap();
        let original = br#"{"SetAffinityToLogicalCores":false,"BaseOnly":17}"#;
        std::fs::write(&base, original).unwrap();
        std::fs::write(&whiteout, b"").unwrap();

        setup_client_overlay(&dirs, 1, true).unwrap();

        assert!(!dirs.headless_upper(1).join(relative).exists());
        assert_eq!(std::fs::read(base).unwrap(), original);
        assert_eq!(std::fs::read(whiteout).unwrap(), b"");
    }

    #[test]
    fn private_game_ini_affinity_breaks_a_lower_hardlink_without_mutating_it() {
        let tmp = tempfile::tempdir().unwrap();
        let dirs = QumaDirs::from_root(tmp.path().to_owned());
        let relative = "SPT/user/sptSettings/Game.ini";
        let base = dirs.headless_base.join(relative);
        let private = dirs.headless_upper(1).join(relative);
        std::fs::create_dir_all(base.parent().unwrap()).unwrap();
        std::fs::create_dir_all(private.parent().unwrap()).unwrap();
        let original = br#"{"SetAffinityToLogicalCores":false,"PrivateOnly":42}"#;
        std::fs::write(&base, original).unwrap();
        std::fs::hard_link(&base, &private).unwrap();

        setup_client_overlay(&dirs, 1, true).unwrap();

        assert_eq!(std::fs::read(base).unwrap(), original);
        let value: serde_json::Value =
            serde_json::from_slice(&std::fs::read(private).unwrap()).unwrap();
        assert_eq!(
            value,
            serde_json::json!({"SetAffinityToLogicalCores":true,"PrivateOnly":42})
        );
    }

    #[test]
    fn private_game_ini_affinity_unchanged_value_does_not_rewrite() {
        let tmp = tempfile::tempdir().unwrap();
        let dirs = QumaDirs::from_root(tmp.path().to_owned());
        let ini = dirs.headless_upper(1).join("SPT/user/sptSettings/Game.ini");
        std::fs::create_dir_all(ini.parent().unwrap()).unwrap();
        let content = b"{\"SetAffinityToLogicalCores\":false,\"PrivateOnly\":42}\n";
        std::fs::write(&ini, content).unwrap();
        let old_time = std::time::UNIX_EPOCH + std::time::Duration::from_secs(12345);
        std::fs::File::options()
            .write(true)
            .open(&ini)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(old_time))
            .unwrap();

        write_game_ini_affinity(&dirs, 1, false).unwrap();

        assert_eq!(
            std::fs::metadata(&ini).unwrap().modified().unwrap(),
            old_time
        );
        assert_eq!(std::fs::read(&ini).unwrap(), content);
    }

    #[test]
    fn private_game_ini_affinity_running_refresh_defers_until_stopped_preparation() {
        crate::headless::exclusions::test_support::run(
            "client::converge::tests::private_game_ini_affinity_running_refresh_defers_until_stopped_preparation",
            "affinity-running",
            |f| async move {
                let relative = "SPT/user/sptSettings/Game.ini";
                let base = f.dirs.headless_base.join(relative);
                let shared = f.dirs.mod_overlay().join(relative);
                let private = f.dirs.headless_upper(1).join(relative);
                for (path, content) in [
                    (&base, r#"{"SetAffinityToLogicalCores":false,"BaseOnly":17}"#),
                    (&shared, r#"{"SetAffinityToLogicalCores":false,"SharedOnly":23}"#),
                    (&private, r#"{"SetAffinityToLogicalCores":false,"PrivateOnly":42}"#),
                ] {
                    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                    std::fs::write(path, content).unwrap();
                }
                let config = Config::default();
                let hc = HeadlessConfig {
                    physical_cores_only: true,
                    clients: vec![crate::config::HeadlessClientDef::default()],
                    ..Default::default()
                };
                let spt = SptClient::new("127.0.0.1", 1).unwrap();
                let forge = ForgeClient::new().unwrap();
                let flag = Default::default();
                let ctx = ConvergeContext {
                    container_mgr: &f.manager, headless_config: &hc, config: &config,
                    dirs: &f.dirs, spt_client: &spt, forge: &forge, converging: &flag, db: &f.db,
                };
                let transition = crate::server_transition::acquire(&f.dirs).await.unwrap();
                let guards = crate::headless::exclusions::lifecycle::acquire_all(&f.dirs).unwrap();
                let policy = crate::headless::exclusions::lifecycle::current_policy(&f.db).unwrap();
                crate::headless::exclusions::runtime::prepare_stopped_client(
                    &f.manager, &f.dirs, policy, 1, Some(false), guards[0].clone(), transition.clone(),
                ).await.unwrap();
                crate::headless::exclusions::lifecycle::start_owned(
                    &f.manager, &f.dirs, 1, guards[0].clone(), transition.clone(),
                ).await.unwrap();
                assert!(f.dirs.headless_overlay_mount(1).is_mounted().unwrap());
                let before = [&base, &shared, &private].map(|path| std::fs::read(path).unwrap());
                let private_time = std::fs::metadata(&private).unwrap().modified().unwrap();

                assert!(setup_client_overlay(&f.dirs, 1, true).is_err());
                refresh_client_overlays(&ctx, &guards, &transition).await.unwrap();

                assert!(f.manager.is_running("fika-headless-1").await.unwrap());
                assert_eq!(before, [&base, &shared, &private].map(|path| std::fs::read(path).unwrap()));
                assert_eq!(std::fs::metadata(&private).unwrap().modified().unwrap(), private_time);
                f.manager.stop("fika-headless-1").await.unwrap();
                crate::headless::exclusions::lifecycle::start_locked(
                    &f.manager, &f.dirs, &f.db, 1, Some(true), guards[0].clone(), transition.clone(),
                ).await.unwrap();
                let value: serde_json::Value = serde_json::from_slice(
                    &std::fs::read(f.dirs.headless_runtime(1).join(relative)).unwrap(),
                ).unwrap();
                assert_eq!(value, serde_json::json!({"SetAffinityToLogicalCores": true, "PrivateOnly": 42}));
                assert_eq!(&before[..2], [&base, &shared].map(|path| std::fs::read(path).unwrap()));
            },
        );
    }
    #[test]
    fn write_game_ini_affinity_patches_setting() {
        let tmp = tempfile::tempdir().unwrap();
        let dirs = QumaDirs::from_root(tmp.path().to_owned());
        let settings_dir = dirs.headless_upper(1).join("SPT/user/sptSettings");
        std::fs::create_dir_all(&settings_dir).unwrap();
        let ini_path = settings_dir.join("Game.ini");
        std::fs::write(
            &ini_path,
            r#"{"SetAffinityToLogicalCores": true, "FieldOfView": 50}"#,
        )
        .unwrap();

        write_game_ini_affinity(&dirs, 1, false).unwrap();

        let result: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&ini_path).unwrap()).unwrap();
        assert_eq!(result["SetAffinityToLogicalCores"], false);
        assert_eq!(result["FieldOfView"], 50);
    }

    #[test]
    fn write_game_ini_affinity_missing_file_is_ok() {
        let tmp = tempfile::tempdir().unwrap();
        let dirs = QumaDirs::from_root(tmp.path().to_owned());
        setup_client_overlay(&dirs, 1, true).unwrap();
        assert!(!dirs
            .headless_upper(1)
            .join("SPT/user/sptSettings/Game.ini")
            .exists());
    }
}
