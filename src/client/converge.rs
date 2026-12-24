use crate::config::{Config, HeadlessConfig};
use crate::container::{
    ContainerManager, CreateContainerOpts, OverlayMount, SelinuxLabel, VolumeMount,
};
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
    /// Supervisor's per-client state when convergence runs inside the daemon. Automatic
    /// repair consults it so an operator's explicit stop is not silently undone.
    pub client_states: Option<ClientStates>,
}

/// Shared supervisor view of client state.
pub type ClientStates = Arc<tokio::sync::RwLock<Vec<crate::client::ClientState>>>;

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
/// and re-downloads when they differ or the DLL is missing.
async fn ensure_fika_headless(forge: &ForgeClient, install_dir: &Path) -> Result<()> {
    let marker_path = install_dir.join(".fika-headless-version");

    let release: serde_json::Value = forge
        .get_external_json(&format!(
            "https://api.github.com/repos/{FIKA_HEADLESS_GITHUB_REPO}/releases/latest"
        ))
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
                return Ok(());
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

    info!("Downloading Fika.Headless {latest_tag}...");

    let tmp_file = tempfile::NamedTempFile::new().context("failed to create temp file")?;
    forge
        .download_file(download_url, tmp_file.path())
        .await
        .context("failed to download Fika.Headless archive")?;

    crate::spt::mods::extract_mod(tmp_file.path(), install_dir)
        .context("failed to extract Fika.Headless archive")?;

    // Write version marker after successful install
    std::fs::write(&marker_path, &latest_tag).with_context(|| {
        format!(
            "failed to write version marker at {}",
            marker_path.display()
        )
    })?;

    info!(
        "Fika.Headless {latest_tag} installed to {}",
        install_dir.display()
    );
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
) -> Result<u32> {
    for index in 1..=crate::config::MAX_HEADLESS_CLIENTS {
        if crate::headless::b1::read_view(dirs, index)?.is_some() {
            bail!(
                "B1 instances require exact guarded retirement; refusing native container cleanup"
            );
        }
    }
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
        if container_mgr.is_running(name).await.unwrap_or(false) {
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

pub(crate) fn validate_b1_profile_pins(dirs: &QumaDirs, headless: &HeadlessConfig) -> Result<()> {
    let mut seen = HashSet::new();
    for profile in headless
        .clients
        .iter()
        .filter_map(|client| client.profile_id.as_deref())
    {
        anyhow::ensure!(
            !profile.is_empty() && profiles::has_headless_profile(dirs, profile),
            "Pinned headless profile {profile:?} is missing or is not a headless profile; restore the assignment, never substitute another profile"
        );
        anyhow::ensure!(
            seen.insert(profile),
            "Duplicate pinned headless profile {profile}"
        );
    }
    Ok(())
}

/// Verify existing assignments by sealed ID before using any unassigned profiles.
pub(crate) async fn b1_profile_pins(ctx: &ConvergeContext<'_>) -> Result<HeadlessConfig> {
    let mut headless = ctx.headless_config.clone();
    let b1_ctx = crate::headless::b1::Context {
        dirs: ctx.dirs,
        manager: ctx.container_mgr,
        db: ctx.db.as_ref(),
        spt: ctx.spt_client,
        config: ctx.config,
    };
    for (offset, client) in headless.clients.iter_mut().enumerate() {
        let Some(view) = crate::headless::b1::read_view(ctx.dirs, offset as u32 + 1)? else {
            continue;
        };
        crate::headless::b1::binding::inspect(b1_ctx, &view).await?;
        let id = &view.binding.as_ref().context("B1 binding missing")?.id;
        let info = ctx.container_mgr.inspect(id).await?;
        anyhow::ensure!(
            info.id.as_deref() == Some(id.as_str()),
            "B1 profile observation returned a different exact ID"
        );
        let assigned = info
            .config
            .and_then(|config| config.env)
            .unwrap_or_default()
            .into_iter()
            .filter_map(|env| env.strip_prefix("PROFILE_ID=").map(str::to_owned))
            .collect::<Vec<_>>();
        anyhow::ensure!(
            assigned.len() == 1 && !assigned[0].is_empty(),
            "B1 client has no unique profile assignment"
        );
        let profile = &assigned[0];
        anyhow::ensure!(
            view.roots
                .get("profile_id")
                .and_then(serde_json::Value::as_str)
                == Some(profile.as_str()),
            "B1 profile differs from the durable bootstrap assignment"
        );
        anyhow::ensure!(
            client.profile_id.as_ref().is_none_or(|pin| pin == profile),
            "Pinned B1 profile differs from its sealed container"
        );
        client.profile_id = Some(profile.clone());
    }
    validate_b1_profile_pins(ctx.dirs, &headless)?;
    Ok(headless)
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

/// Validate and render all requested B1 settings in memory. The waiter discards
/// this output; only the stopped client’s persisted input is rendered for patching.
pub(crate) fn render_b1_fika_config(
    input: Option<&[u8]>,
    port: u16,
    force_ip: Option<&str>,
    use_upnp: bool,
    fika_version: Option<String>,
) -> Result<Vec<u8>> {
    let text = std::str::from_utf8(input.context("Fika did not generate a config")?)?;
    let port = port.to_string();
    let upnp = use_upnp.to_string();
    let mut edits = std::collections::BTreeMap::from([
        ("UDP Port", Some(port.as_str())),
        ("Use UPnP", Some(upnp.as_str())),
        ("Force IP", force_ip),
        ("Last Version", fika_version.as_deref()),
    ]);
    let required = edits
        .iter()
        .filter_map(|(key, value)| value.is_some().then_some(*key))
        .collect::<Vec<_>>();
    let mut output = String::with_capacity(text.len());
    let mut seen = std::collections::HashSet::new();
    for line in text.split_inclusive('\n') {
        let body = line.trim_end_matches(['\r', '\n']);
        if let Some((key, value)) = body.split_once('=') {
            let key = match key.trim() {
                "Use Port Mapping" => "Use UPnP",
                key => key,
            };
            if let Some(replacement) = edits.get_mut(key) {
                anyhow::ensure!(seen.insert(key), "duplicate Fika setting: {key}");
                if let Some(next) = replacement.take() {
                    anyhow::ensure!(!next.contains(['\r', '\n']), "invalid multiline Fika value");
                    let start = body.len() - value.trim_start().len();
                    output.push_str(&body[..start]);
                    output.push_str(next);
                    output.push_str(&line[body.len()..]);
                    continue;
                }
            }
        }
        output.push_str(line);
    }
    for key in required {
        anyhow::ensure!(seen.contains(key), "missing Fika {key}");
    }
    Ok(output.into_bytes())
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

/// Seed effective settings into the private upper before applying affinity.
fn apply_private_affinity(
    install_dir: &Path,
    upper_root: &Path,
    physical_cores_only: bool,
) -> Result<()> {
    use crate::spt::scoped::ScopedDir;
    use std::sync::atomic::AtomicU64;

    let relative = Path::new("SPT/user/sptSettings/Game.ini");
    let upper = ScopedDir::open(upper_root)?;
    let mask = relative.with_file_name(".wh.Game.ini");
    match upper.entry_type(&mask)? {
        Some(kind) if kind.is_file() => return Ok(()),
        #[cfg(target_os = "linux")]
        Some(_) if upper.is_native_whiteout(&mask)? => return Ok(()),
        _ => {}
    }
    match upper.entry_type(relative)? {
        #[cfg(target_os = "linux")]
        Some(_) if upper.is_native_whiteout(relative)? => return Ok(()),
        Some(_) => return write_game_ini_affinity(upper_root, physical_cores_only),
        None => {}
    }
    if !install_dir.try_exists()? {
        return Ok(());
    }
    let base = ScopedDir::open(install_dir)?;
    if base.entry_type(relative)?.is_none() {
        return Ok(());
    }
    let mut source = base.read_file(relative)?;
    let parent = relative.parent().context("Game.ini has no parent")?;
    upper.require_unaliased_directories(parent)?;
    static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);
    let (temporary, mut target) = loop {
        let next = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
        let path = parent.join(format!(".quma-affinity-{}-{next}", std::process::id()));
        match upper.create_new_file(&path) {
            Ok(file) => break (path, file),
            Err(error)
                if error
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|error| error.kind() == std::io::ErrorKind::AlreadyExists) =>
            {
                continue
            }
            Err(error) => return Err(error),
        }
    };
    let seed = (|| -> Result<()> {
        std::io::copy(&mut source, &mut target)?;
        target.sync_all()?;
        upper.publish_new_file(&temporary, relative)
    })();
    if seed.is_err() {
        let _ = upper.remove_file(&temporary);
    }
    seed?;
    write_game_ini_affinity(upper_root, physical_cores_only)
}

/// Patch a private root's `Game.ini` to control EFT's CPU affinity behaviour.
///
/// EFT's `SetAffinityToLogicalCores` is confusingly named:
/// `true` = restrict to physical cores only, `false` = use all cores.
/// We map `physical_cores_only` directly to this value.
fn write_game_ini_affinity(install_dir: &Path, physical_cores_only: bool) -> Result<()> {
    use std::io::Read;

    let relative = Path::new("SPT/user/sptSettings/Game.ini");
    let ini_path = install_dir.join(relative);
    if !install_dir.try_exists()? {
        debug!(
            "Game.ini not found at {}, skipping affinity write",
            ini_path.display()
        );
        return Ok(());
    }

    let scope = crate::spt::scoped::ScopedDir::open(install_dir)?;
    match scope.entry_type(relative)? {
        None => {
            debug!(
                "Game.ini not found at {}, skipping affinity write",
                ini_path.display()
            );
            return Ok(());
        }
        Some(kind) if !kind.is_file() => {
            bail!(
                "refusing affinity write to nonregular {}",
                ini_path.display()
            );
        }
        Some(_) => {}
    }

    let mut content = String::new();
    scope
        .read_file(relative)?
        .read_to_string(&mut content)
        .with_context(|| format!("failed to read {}", ini_path.display()))?;

    let mut value: serde_json::Value = serde_json::from_str(&content)
        .with_context(|| format!("failed to parse {} as JSON", ini_path.display()))?;
    if value["SetAffinityToLogicalCores"].as_bool() == Some(physical_cores_only) {
        return Ok(());
    }

    value["SetAffinityToLogicalCores"] = serde_json::Value::Bool(physical_cores_only);

    let updated = serde_json::to_string_pretty(&value)
        .with_context(|| format!("failed to serialize {}", ini_path.display()))?;
    scope
        .replace_file(relative, updated.as_bytes())
        .with_context(|| format!("failed to write {}", ini_path.display()))?;

    debug!(
        "Set SetAffinityToLogicalCores to {physical_cores_only} in {}",
        ini_path.display()
    );
    Ok(())
}

/// Set up overlay directory for a headless client.
///
/// Creates the overlay subdirectories (upper, work, wine-prefix) at
/// `overlay_dir` and stubs GPU DLLs into the upper layer. The overlayfs
/// mount itself is handled by Podman via `OverlayMount` — this function
/// only prepares the host-side directories.
pub fn setup_client_overlay(
    install_dir: &Path,
    overlay_dir: &Path,
    index: u32,
    _physical_cores_only: bool, // Affinity is applied only during guarded private preparation.
) -> Result<()> {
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

    debug!(
        "Set up overlay for client {index} at {}",
        overlay_dir.display()
    );
    Ok(())
}

const WINHTTP_ENTRY: &str = r#""winhttp"="native,builtin""#;
const PROXY_SECTION: &str =
    "[Software\\\\Microsoft\\\\Windows\\\\CurrentVersion\\\\Internet Settings]";
const PROXY_ENTRY: &str = "\"ProxyEnable\"=dword:00000000";

/// Minimal Wine registry for a newly allocated client prefix.
///
/// B1 creates this only through its descriptor-bound fresh-prefix path; legacy
/// setup may still patch an existing registry through `ensure_wine_registry`.
pub(crate) fn initial_wine_registry() -> String {
    format!(
        "WINE REGISTRY Version 2\n;; All keys relative to \\\\Registry\\\\User\\\\S-1-5-21-0-0-0-1000\n\n#arch=win64\n\n[Software\\\\Wine\\\\DllOverrides]\n{WINHTTP_ENTRY}\n\n{PROXY_SECTION}\n{PROXY_ENTRY}\n\n"
    )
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

    if user_reg.exists() {
        let content = std::fs::read_to_string(&user_reg)
            .with_context(|| format!("failed to read {}", user_reg.display()))?;

        let needs_winhttp = !content.contains(WINHTTP_ENTRY);
        let needs_proxy = !content.contains(PROXY_ENTRY);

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
                patched.insert_str(insert_at, &format!("{WINHTTP_ENTRY}\n"));
            } else {
                patched.push_str(&format!(
                    "\n[Software\\\\Wine\\\\DllOverrides]\n{WINHTTP_ENTRY}\n\n"
                ));
            }
        }

        if needs_proxy {
            patched.push_str(&format!("\n{PROXY_SECTION}\n{PROXY_ENTRY}\n\n"));
        }

        std::fs::write(&user_reg, patched)
            .with_context(|| format!("failed to patch {}", user_reg.display()))?;
        debug!("Patched wine registry in {}", user_reg.display());
    } else {
        std::fs::write(&user_reg, initial_wine_registry())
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
pub(crate) fn client_port(base: u16, index: u32) -> Result<u16> {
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
    anyhow::ensure!(
        !crate::headless::service::b1_retirement_pending(ctx.dirs)?,
        "B1 retirement is pending; use headless converge through the service to resume the recorded operation"
    );
    let b1_enabled = crate::headless::b1::enabled(ctx.config);
    let has_b1_views = (1..=crate::config::MAX_HEADLESS_CLIENTS)
        .map(|index| crate::headless::b1::read_view(ctx.dirs, index))
        .collect::<Result<Vec<_>>>()?
        .into_iter()
        .any(|view| view.is_some());
    anyhow::ensure!(
        b1_enabled || !has_b1_views,
        "B1 client state exists while immutable generations are disabled; refusing native mutation"
    );
    if b1_enabled {
        anyhow::ensure!(
            !ctx.dirs.is_legacy(),
            "B1 requires the nested installation layout"
        );
        if ctx.headless_config.client_count() > 0 {
            crate::headless::b1::release::discover_for_start(ctx.dirs, ctx.forge).await;
        }
    }
    let transition = crate::server_transition::acquire(ctx.dirs).await?;
    let previous_attempts = if b1_enabled {
        (1..=crate::config::MAX_HEADLESS_CLIENTS)
            .map(|index| {
                Ok(crate::headless::b1::read_view(ctx.dirs, index)?
                    .and_then(|view| view.bootstrap.map(|attempt| attempt.id)))
            })
            .collect::<Result<Vec<Option<String>>>>()?
    } else {
        Vec::new()
    };

    converge_locked(ctx, transition).await?;

    // Continue only attempts created by this successful convergence call. If
    // that call is interrupted, the durable attempt predates the next run and
    // only explicit resume-bootstrap may continue it.
    if b1_enabled {
        for index in 1..=crate::config::MAX_HEADLESS_CLIENTS {
            let Some(attempt) =
                crate::headless::b1::read_view(ctx.dirs, index)?.and_then(|view| view.bootstrap)
            else {
                continue;
            };
            let prior = previous_attempts
                .get((index - 1) as usize)
                .and_then(|value| value.as_deref());
            if prior != Some(attempt.id.as_str()) && attempt.phase == "config_running" {
                crate::headless::b1::bootstrap::resume(
                    crate::headless::b1::Context {
                        dirs: ctx.dirs,
                        manager: ctx.container_mgr,
                        db: ctx.db.as_ref(),
                        spt: ctx.spt_client,
                        config: ctx.config,
                    },
                    index,
                    &attempt.id,
                )
                .await?;
            }
        }
    }
    Ok(())
}

#[allow(deprecated)]
pub(crate) async fn converge_locked(
    ctx: &ConvergeContext<'_>,
    transition: Arc<crate::server_transition::TransitionGuard>,
) -> Result<()> {
    transition.validate(ctx.dirs)?;
    anyhow::ensure!(
        !crate::headless::service::b1_retirement_pending(ctx.dirs)?,
        "B1 retirement is pending; resume the recorded service operation before convergence"
    );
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
    let policy_guards = policy_guards
        .into_iter()
        .enumerate()
        .map(|(offset, policy)| {
            crate::headless::exclusions::PreparationGuard::from_held(
                ctx.dirs,
                offset as u32 + 1,
                transition.clone(),
                policy,
            )
        })
        .collect::<Result<Vec<_>>>()?;

    let container_mgr = ctx.container_mgr;
    let headless_config = ctx.headless_config;
    let dirs = ctx.dirs;
    let forge = ctx.forge;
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

    // Check Podman version — overlay mounts with custom upperdir/workdir require 4.1+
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
                            "Podman {ver} detected — overlay mounts with custom upperdir/workdir \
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

    let ntsync_available = std::path::Path::new(crate::client::ntsync::HOST_PATH).exists();
    if !ntsync_available {
        tracing::warn!(
            "ntsync not available — headless clients will run with degraded performance. \
             Run `sudo modprobe ntsync` or upgrade to kernel 6.14+."
        );
    }

    // Captured once per convergence: existing container mappings are compared against
    // the device the host actually provides now, not the one recorded at creation.
    let ntsync_device = crate::client::ntsync::DeviceId::live_ntsync();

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
    if crate::headless::b1::enabled(ctx.config) {
        anyhow::ensure!((1..=current_count).all(|index| managed.contains(&client_container_name(index))),
            "B1 convergence requires a contiguous preserved prefix; refusing to reuse a missing slot");
        b1_profile_pins(ctx).await?;
        for index in 1..=current_count {
            let view = crate::headless::b1::read_view(dirs, index)?
                .context("Managed B1 client has no durable view")?;
            let name_info = container_mgr.inspect(&client_container_name(index)).await?;
            anyhow::ensure!(
                name_info.id.as_deref() == view.binding.as_ref().map(|binding| binding.id.as_str()),
                "B1 managed name was replaced; refusing convergence"
            );
        }
    }

    // Only ensure the headless plugin when we'll actually have containers.
    // The mod overlay publishes inputs to guarded private preparation; it is
    // not a lower layer in a headless client's game mount. Changes become
    // visible only after a stopped client's next successful preparation.
    if desired_count > 0 && !crate::headless::b1::enabled(ctx.config) {
        // Ensure Fika.Headless plugin is installed (GitHub-only, not on Forge).
        // Publish to mod_overlay for the SPT server and for private headless
        // preparation without modifying the base headless installation.
        ensure_fika_headless(forge, &dirs.mod_overlay()).await?;
    }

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
        )
        .await?;
    } else if current_count > desired_count {
        remove_excess_clients(ctx, current_count, desired_count, &policy_guards).await?;
    } else {
        info!("Already at desired count ({desired_count}), checking for overlay updates");
    }

    // Reconcile persisted container settings on clients that existed before this
    // convergence. New containers (from scale-up) are created from current config; only
    // pre-existing ones can be stale.
    let pre_existing_count = current_count.min(desired_count);
    for i in 1..=pre_existing_count {
        if crate::headless::b1::enabled(ctx.config) {
            continue;
        }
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

        // Podman freezes device mappings when it creates a container, so a reboot can
        // leave it bound to a device node that is no longer NTSync.
        let ntsync_drift =
            crate::client::ntsync::drift(&container_info, headless_config.ntsync, ntsync_device);
        let numa_drift = current_cpus != desired_cpus || current_mems != desired_mems;
        if !numa_drift && ntsync_drift.is_none() {
            continue;
        }
        let reason = match (numa_drift, ntsync_drift.as_ref()) {
            (true, Some(drift)) => format!(
                "NUMA pinning changed ({current_cpus:?} → {desired_cpus:?}); NTSync {drift}"
            ),
            (true, None) => format!("NUMA pinning changed ({current_cpus:?} → {desired_cpus:?})"),
            (false, Some(drift)) => format!("NTSync {drift}"),
            (false, None) => continue,
        };

        let profile_id = container_info
            .config
            .as_ref()
            .and_then(|c| c.env.as_ref())
            .and_then(|env| {
                env.iter()
                    .find_map(|e| e.strip_prefix("PROFILE_ID=").map(|v| v.to_string()))
            })
            .filter(|s| !s.is_empty());

        // Repair is destructive, and a stale device mapping is not urgent: unlike a NUMA
        // config change it can appear by itself, so it can also wait for a moment when
        // nobody is losing anything.
        if ntsync_drift.is_some() && !numa_drift {
            if operator_stopped(ctx.client_states.as_ref(), i).await {
                info!("Client {i}: deferring repair ({reason}) — client was stopped manually");
                continue;
            }
            if client_in_raid(ctx.spt_client, profile_id.as_deref()).await {
                info!("Client {i}: deferring repair ({reason}) — client is in a live raid");
                continue;
            }
        }

        let topology = &topology;
        let fika_version = fika_version.as_deref();
        let policy_guard = policy_guards[(i - 1) as usize].clone();
        recreate_assigned_client(profile_id, |profile_id| async move {
            info!("Client {i}: {reason}, recreating container");
            if container_mgr.is_running(&name).await.unwrap_or(false) {
                container_mgr
                    .stop(&name)
                    .await
                    .with_context(|| format!("failed to stop client {i} for reconciliation"))?;
            }
            container_mgr
                .remove_container(&name)
                .await
                .with_context(|| format!("failed to remove client {i} for reconciliation"))?;
            create_client_container(
                ctx,
                i,
                Some(profile_id),
                ntsync_available,
                topology,
                fika_version,
                policy_guard,
            )
            .await
        })
        .await?;
    }

    // Native overlay preparation is never run against B1-owned view roots.
    if !crate::headless::b1::enabled(ctx.config) {
        for (i, _client_def) in headless_config.clients.iter().enumerate() {
            let index = (i + 1) as u32;
            let overlay_dir = dirs.headless_overlay(index);
            setup_client_overlay(
                &dirs.headless_base,
                &overlay_dir,
                index,
                headless_config.physical_cores_only,
            )?;
        }
    }

    info!("Convergence complete");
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
pub(crate) async fn restart_running_clients(
    ctx: &ConvergeContext<'_>,
    count: u32,
    guards: &[crate::headless::exclusions::PreparationGuard],
) -> Result<()> {
    if crate::headless::b1::enabled(ctx.config) {
        for index in 1..=count {
            let mut view = crate::headless::b1::read_view(ctx.dirs, index)?
                .context("B1 client has no durable view receipt")?;
            anyhow::ensure!(
                view.bootstrap.is_none(),
                "bootstrap_incomplete: refusing convergence restart"
            );
            let b1_ctx = crate::headless::b1::Context {
                dirs: ctx.dirs,
                manager: ctx.container_mgr,
                db: ctx.db.as_ref(),
                spt: ctx.spt_client,
                config: ctx.config,
            };
            if !crate::headless::b1::binding::inspect_running_for_start(b1_ctx, &view).await? {
                continue;
            }
            let guard = &guards[(index - 1) as usize];
            let t = guard.transition().clone();
            let p = guard.policy().clone();
            let id = view
                .binding
                .as_ref()
                .context("B1 binding missing")?
                .id
                .clone();
            info!("Restarting B1 client {index} against the ready SPT server");
            let generation = crate::headless::b1::generation::publish(b1_ctx, &t).await?;
            ctx.container_mgr.stop(&id).await?;
            crate::headless::b1::switch::unmount(b1_ctx, &t, &p, &mut view).await?;
            crate::headless::b1::switch::mount_target(b1_ctx, &t, &p, &mut view, &generation)
                .await?;
            crate::headless::b1::switch::launch(b1_ctx, &t, &p, &mut view, &generation).await?;
        }
        return Ok(());
    }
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
                            ctx.spt_client,
                            ctx.db,
                            i,
                            guards[(i - 1) as usize].clone(),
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

/// True when the operator explicitly stopped this client, so automatic repair must not
/// bring it back unasked.
async fn operator_stopped(states: Option<&ClientStates>, index: u32) -> bool {
    let Some(states) = states else {
        return false;
    };
    states
        .read()
        .await
        .iter()
        .any(|state| state.index == index && state.manually_stopped)
}

/// True when this client's profile is in a live raid, so replacing the container would
/// disconnect players.
async fn client_in_raid(spt_client: &SptClient, profile_id: Option<&str>) -> bool {
    let Some(profile_id) = profile_id else {
        return false;
    };
    match spt_client.headless_clients().await {
        Ok(resp) => resp.headlesses.get(profile_id).is_some_and(|info| {
            matches!(info.state, crate::spt::headless::EHeadlessStatus::InRaid)
        }),
        // An unreachable server cannot be hosting a raid.
        Err(_) => false,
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

/// Ensure containers exist from current_count up to desired_count.
pub(crate) async fn ensure_clients(
    ctx: &ConvergeContext<'_>,
    current_count: u32,
    desired_count: u32,
    ntsync_available: bool,
    topology: &NumaTopology,
    fika_version: Option<&str>,
    guards: &[crate::headless::exclusions::PreparationGuard],
) -> Result<()> {
    info!("Ensuring clients: {current_count} → {desired_count}");

    if crate::headless::b1::enabled(ctx.config) {
        let pinned = b1_profile_pins(ctx).await?;
        let assignments = pinned
            .clients
            .get(current_count as usize..desired_count as usize)
            .and_then(|clients| {
                clients
                    .iter()
                    .map(|client| client.profile_id.clone())
                    .collect::<Option<Vec<_>>>()
            });
        if let Some(assignments) = assignments {
            // A retired suffix already has valid profiles. Recreating it must
            // not restart the server or any member of the preserved prefix.
            anyhow::ensure!(
                await_server_ready(ctx.spt_client, ctx.headless_config.server_ready_timeout).await,
                "SPT server is not ready; pinned B1 rebuild remains pending"
            );
            for (offset, profile) in assignments.into_iter().enumerate() {
                let index = current_count + offset as u32 + 1;
                create_client_container(
                    ctx,
                    index,
                    Some(profile),
                    ntsync_available,
                    topology,
                    fika_version,
                    guards[(index - 1) as usize].clone(),
                )
                .await?;
            }
            return Ok(());
        }
    }

    // 1. Edit fika.jsonc to set amount
    {
        // ponytail: no fika_config_lock here — convergence is serialized by the converging flag,
        // and the config UI save handler is the only other writer. Race window is narrow.
        let fika_path = crate::fika::config::fika_config_path(ctx.dirs)?;
        let cst = crate::fika::config::read_fika_cst(&fika_path)?;
        crate::fika::config::set_headless_amount(&cst, desired_count);
        crate::fika::config::write_fika_cst(&cst, &fika_path)?;
    }

    // 2. Restart SPT server to pick up new headless count and generate profiles
    let container = ctx
        .config
        .server_container
        .as_deref()
        .expect("server_container validated by HeadlessConfig::validate");

    warn_active_players(ctx.spt_client, "scaling up headless clients").await;
    info!("Stopping SPT server");
    ctx.container_mgr
        .stop(container)
        .await
        .context("failed to stop SPT server for headless config update")?;

    info!("Starting SPT server");
    if crate::headless::b1::enabled(ctx.config) {
        let prepared = crate::server_transition::prepare_update(
            Arc::clone(
                guards
                    .first()
                    .context("missing convergence authority")?
                    .transition(),
            ),
            ctx.config,
            ctx.dirs,
            Some(ctx.container_mgr),
            None,
        )
        .await?;
        crate::server_transition::activate_fika_release_shared(
            ctx.dirs,
            Arc::clone(ctx.db),
            prepared.clone(),
        )
        .await?;
        crate::server_transition::start_prepared(prepared, ctx.dirs, ctx.container_mgr, container)
            .await?;
    } else {
        ctx.container_mgr
            .start(container)
            .await
            .context("failed to start SPT server after headless config update")?;
    }

    info!(
        "Waiting for SPT server to become ready (timeout: {}s)",
        ctx.headless_config.server_ready_timeout
    );
    if !await_server_ready(ctx.spt_client, ctx.headless_config.server_ready_timeout).await {
        bail!(
            "SPT server did not become ready within {}s after restart. \
             Headless clients will not be started against a half-initialized server. \
             Increase headless.server_ready_timeout if your server needs more time to load.",
            ctx.headless_config.server_ready_timeout
        );
    }

    // 3. Restart existing containers so they reconnect to the fresh server
    restart_running_clients(ctx, current_count, guards).await?;

    // 4. Discover available profiles for assignment
    // Headless profiles are created by the SPT server when it starts with Fika's
    // headless.amount > 0. If profiles don't exist yet (server hasn't been restarted
    // since headless amount was increased), containers are created without PROFILE_ID
    // and will need a re-scale after the server generates the profiles.
    let new_count = desired_count - current_count;
    let managed = ctx
        .container_mgr
        .detect_containers_by_label(MANAGED_BY_LABEL, MANAGED_BY_VALUE)
        .await
        .unwrap_or_default();
    let profile_assignments = if crate::headless::b1::enabled(ctx.config) {
        let pinned = b1_profile_pins(ctx).await?;
        let mut used = pinned
            .clients
            .iter()
            .filter_map(|client| client.profile_id.clone())
            .collect::<HashSet<_>>();
        let available = profiles::list_profiles(ctx.dirs)?;
        let mut assignments = Vec::new();
        for client in &pinned.clients[current_count as usize..desired_count as usize] {
            let profile = match &client.profile_id {
                Some(profile) => profile.clone(),
                None => headless_profile_assignments(&available, &used, 1)?.remove(0),
            };
            anyhow::ensure!(
                profiles::has_headless_profile(ctx.dirs, &profile),
                "Selected B1 profile is missing or is not headless"
            );
            used.insert(profile.clone());
            assignments.push(profile);
        }
        assignments
    } else {
        select_profiles_for_assignment(ctx.container_mgr, ctx.dirs, &managed, new_count).await?
    };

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
    guards: &[crate::headless::exclusions::PreparationGuard],
) -> Result<()> {
    if crate::headless::b1::enabled(ctx.config) {
        bail!("B1 scale-down is allowed only through the explicit guarded service operation");
    }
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
            guards[(i - 1) as usize].policy(),
        )
        .with_context(|| format!("failed to clean overlay for removed client {i}"))?;
        info!("Cleaned overlay directory for client {i}");
    }

    // 2. Edit fika.jsonc to set amount
    {
        // ponytail: no fika_config_lock here — convergence is serialized by the converging flag,
        // and the config UI save handler is the only other writer. Race window is narrow.
        let fika_path = crate::fika::config::fika_config_path(ctx.dirs)?;
        let cst = crate::fika::config::read_fika_cst(&fika_path)?;
        crate::fika::config::set_headless_amount(&cst, desired_count);
        crate::fika::config::write_fika_cst(&cst, &fika_path)?;
    }

    // 3. Restart SPT server to deregister removed clients
    let container = ctx
        .config
        .server_container
        .as_deref()
        .expect("server_container validated by HeadlessConfig::validate");

    warn_active_players(ctx.spt_client, "scaling down headless clients").await;
    info!("Restarting SPT server to deregister removed headless clients");
    ctx.container_mgr
        .restart(container)
        .await
        .context("failed to restart SPT server for client deregistration")?;

    // 4. Wait for server readiness before restarting remaining clients
    info!(
        "Waiting for SPT server to become ready (timeout: {}s)",
        ctx.headless_config.server_ready_timeout
    );
    if !await_server_ready(ctx.spt_client, ctx.headless_config.server_ready_timeout).await {
        bail!(
            "SPT server did not become ready within {}s after restart. \
             Remaining clients will not be restarted against a half-initialized server. \
             Increase headless.server_ready_timeout if your server needs more time to load.",
            ctx.headless_config.server_ready_timeout
        );
    }

    // 5. Restart remaining clients so they reconnect to the fresh server
    restart_running_clients(ctx, desired_count, guards).await?;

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
/// The game directory is mounted via Podman's overlay mount (`:O`), giving each
/// container a private writable layer over the shared install_dir. A first-boot
/// flow waits for Fika to generate its config before patching and restarting.
async fn recreate_assigned_client<F, Fut>(profile_id: Option<String>, recreate: F) -> Result<()>
where
    F: FnOnce(String) -> Fut,
    Fut: std::future::Future<Output = Result<()>>,
{
    let profile_id = profile_id
        .filter(|profile| !profile.trim().is_empty())
        .context("missing headless profile assignment for container recreation")?;
    recreate(profile_id).await
}

/// Build the native request without filesystem or engine mutation.
/// B1 reservation and retry apply the same game/Wine bind replacement afterward.
pub(crate) fn client_create_options(
    dirs: &QumaDirs,
    config: &Config,
    headless_config: &HeadlessConfig,
    index: u32,
    profile_id: &str,
    ntsync_available: bool,
    topology: &NumaTopology,
) -> Result<CreateContainerOpts> {
    anyhow::ensure!(
        (1..=crate::config::MAX_HEADLESS_CLIENTS).contains(&index) && !profile_id.trim().is_empty(),
        "invalid headless client index or missing profile assignment"
    );
    let overlay_dir = dirs.headless_overlay(index);
    let mut env = vec![
        (
            "UDP_PORT".to_owned(),
            client_port(headless_config.base_udp_port, index)?.to_string(),
        ),
        ("PROFILE_ID".to_owned(), profile_id.to_owned()),
    ];
    let proxy_host = match config.web_bind.as_str() {
        "0.0.0.0" | "127.0.0.1" | "localhost" | "" => "127.0.0.1",
        other => other,
    };
    env.extend([
        ("SERVER_URL".to_owned(), proxy_host.to_owned()),
        ("SERVER_PORT".to_owned(), config.web_port.to_string()),
        ("ESYNC".to_owned(), headless_config.esync.to_string()),
        ("FSYNC".to_owned(), headless_config.fsync.to_string()),
    ]);
    let mut devices = vec![];
    if ntsync_available && headless_config.ntsync {
        devices.push(DeviceMapping {
            path_on_host: Some(crate::client::ntsync::HOST_PATH.to_owned()),
            path_in_container: Some(crate::client::ntsync::CONTAINER_PATH.to_owned()),
            cgroup_permissions: Some("rwm".to_owned()),
        });
    }
    let client_index = (index - 1) as usize;
    let (cpuset_cpus, cpuset_mems) = resolve_numa_cpuset(headless_config, client_index, topology)?;
    Ok(CreateContainerOpts {
        name: client_container_name(index),
        image: headless_config.resolve_image(client_index).to_owned(),
        env,
        volumes: vec![VolumeMount {
            host_path: overlay_dir.join("wine-prefix"),
            container_path: "/.wine".to_owned(),
            read_only: false,
            selinux: SelinuxLabel::Private,
        }],
        overlay_mounts: vec![OverlayMount {
            lower_dir: dirs.headless_base.clone(),
            upper_dir: overlay_dir.join("upper"),
            work_dir: overlay_dir.join("work"),
        }],
        ports: vec![],
        labels: vec![
            (MANAGED_BY_LABEL.to_owned(), MANAGED_BY_VALUE.to_owned()),
            ("quma.client.index".to_owned(), index.to_string()),
        ],
        user: None,
        healthcheck: None,
        devices,
        security_opt: vec![],
        cpuset_cpus,
        cpuset_mems,
        network_mode: Some("host".to_owned()),
    })
}

/// Bounded startup-log evidence attached to a first-boot failure: the
/// container is removed before the operator ever sees the error, so these
/// bytes are the only surviving trace of why the boot failed.
const STARTUP_LOG_MAX_BYTES: usize = 8192;
const STARTUP_LOG_MAX_LINES: usize = 100;
const STARTUP_LOG_CAPTURE_TIMEOUT_SECS: u64 = 5;

/// Bound and mask startup output so a crash reason survives without leaking
/// credentials or flooding the operation log.
fn redact_startup_logs(text: &str) -> String {
    text.lines()
        .take(STARTUP_LOG_MAX_LINES)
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
        .collect::<Vec<_>>()
        .join("\n")
}

async fn startup_diagnostics(container_mgr: &ContainerManager, name: &str) -> Result<String> {
    use futures_util::StreamExt;
    let mut stream = container_mgr.log_stream(name, STARTUP_LOG_MAX_LINES, false);
    let mut bytes = Vec::new();
    while let Some(chunk) = stream.next().await {
        let message = match chunk? {
            bollard::container::LogOutput::StdOut { message }
            | bollard::container::LogOutput::StdErr { message } => message,
            _ => continue,
        };
        let remaining = STARTUP_LOG_MAX_BYTES - bytes.len();
        bytes.extend_from_slice(&message[..message.len().min(remaining)]);
        if bytes.len() == STARTUP_LOG_MAX_BYTES {
            break;
        }
    }
    Ok(redact_startup_logs(&String::from_utf8_lossy(&bytes)))
}

async fn create_client_container(
    ctx: &ConvergeContext<'_>,
    index: u32,
    profile_id: Option<String>,
    ntsync_available: bool,
    topology: &NumaTopology,
    fika_version: Option<&str>,
    guard: crate::headless::exclusions::PreparationGuard,
) -> Result<()> {
    guard.validate(ctx.dirs, index)?;
    let profile_id = profile_id
        .filter(|id| !id.is_empty())
        .context("refusing to create headless client without a profile ID")?;
    let headless_config = ctx.headless_config;
    let dirs = ctx.dirs;
    let container_mgr = ctx.container_mgr;

    let name = client_container_name(index);
    let overlay_dir = dirs.headless_overlay(index);

    let b1_enabled = crate::headless::b1::enabled(ctx.config);
    let upper_dir = overlay_dir.join("upper");
    let work_dir = overlay_dir.join("work");
    if !b1_enabled {
        setup_client_overlay(
            &dirs.headless_base,
            &overlay_dir,
            index,
            headless_config.physical_cores_only,
        )?;
        apply_private_affinity(
            &dirs.headless_base,
            &upper_dir,
            headless_config.physical_cores_only,
        )?;
        // Native overlay workdirs must be empty before their first mount.
        crate::overlay::prepare_work_dir(&work_dir)?;
    }

    info!("Assigning profile {profile_id} to client {index}");
    let opts = client_create_options(
        dirs,
        ctx.config,
        headless_config,
        index,
        &profile_id,
        ntsync_available,
        topology,
    )?;
    if let (Some(cpus), Some(mems)) = (&opts.cpuset_cpus, &opts.cpuset_mems) {
        info!("Client {index}: NUMA pinning cpuset_cpus={cpus} cpuset_mems={mems}");
    }

    if b1_enabled {
        let b1_ctx = crate::headless::b1::Context {
            dirs,
            manager: container_mgr,
            db: ctx.db.as_ref(),
            spt: ctx.spt_client,
            config: ctx.config,
        };
        return crate::headless::b1::bootstrap::create_locked(
            b1_ctx,
            index,
            opts,
            &profile_id,
            guard.transition(),
            guard.policy(),
        )
        .await;
    }

    let created = crate::headless::exclusions::runtime::create_owned_client(
        container_mgr,
        dirs,
        index,
        opts,
        guard.clone(),
    )
    .await?;
    let mut created = Some(created);
    info!("Created owned container {name}");

    // First-boot config flow: check if Fika config already exists in upper layer
    let fika_cfg = upper_dir.join("BepInEx/config/com.fika.core.cfg");
    if !fika_cfg.exists() {
        // First boot: let Fika generate the config
        info!("First boot for client {index} — waiting for Fika config generation");
        let policy = crate::headless::exclusions::lifecycle::current_policy(ctx.db)?;
        crate::headless::exclusions::runtime::prepare_created_client(
            container_mgr,
            dirs,
            ctx.spt_client,
            policy,
            index,
            created.take().context("missing owned creation proof")?,
        )
        .await?;
        guard.validate(dirs, index)?;
        container_mgr.start(&name).await?;

        match await_fika_config(
            container_mgr,
            &name,
            &upper_dir,
            FIKA_CONFIG_GENERATION_TIMEOUT_SECS,
        )
        .await
        {
            Ok(()) => {
                container_mgr.stop(&name).await?;
            }
            Err(e) => {
                // The container is removed before the operator ever sees this
                // error, so bounded startup logs are the only surviving
                // evidence of why first boot failed.
                let e = match tokio::time::timeout(
                    std::time::Duration::from_secs(STARTUP_LOG_CAPTURE_TIMEOUT_SECS),
                    startup_diagnostics(container_mgr, &name),
                )
                .await
                {
                    Ok(Ok(logs)) if !logs.is_empty() => {
                        e.context(format!("bounded first-boot startup logs:\n{logs}"))
                    }
                    Ok(Ok(_)) => e,
                    Ok(Err(capture)) => {
                        warn!(client = index, err = %capture, "failed to capture first-boot startup logs");
                        e
                    }
                    Err(_) => {
                        warn!(client = index, "first-boot startup log capture timed out");
                        e
                    }
                };
                // Stop and remove the container so re-convergence will
                // recreate it rather than finding a stale unpatched container.
                // A failed cleanup must not look like a clean retry.
                let _ = container_mgr.stop(&name).await;
                if let Err(cleanup) = container_mgr.remove_container(&name).await {
                    return Err(e.context(format!(
                        "first-boot cleanup failed; stale container retained; resolve before retrying: {cleanup:#}"
                    )));
                }
                return Err(e);
            }
        }
    }

    // Patch Fika config with quma-managed values
    let port = client_port(headless_config.base_udp_port, index)?;
    write_fika_udp_port(&upper_dir, port)?;
    apply_fika_overlay_config(
        &upper_dir,
        headless_config.force_ip.as_deref(),
        headless_config.use_upnp,
        fika_version,
    )?;

    // Start the container for real
    if let Some(created) = created {
        let policy = crate::headless::exclusions::lifecycle::current_policy(ctx.db)?;
        crate::headless::exclusions::runtime::prepare_created_client(
            container_mgr,
            dirs,
            ctx.spt_client,
            policy,
            index,
            created,
        )
        .await?;
        guard.validate(dirs, index)?;
        container_mgr.start(&name).await?;
    } else {
        crate::headless::exclusions::lifecycle::start_locked(
            container_mgr,
            dirs,
            ctx.spt_client,
            ctx.db,
            index,
            guard.clone(),
        )
        .await?;
    }
    info!("Started container {name}");

    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
pub(crate) mod tests {
    #[test]
    fn redact_startup_logs_bounds_and_masks_sensitive_lines() {
        let text = format!(
            "boot ok\nPassword = hunter2\nx-token: abc\nServer_url=https://x\n{}",
            "filler line\n".repeat(150)
        );
        let redacted = super::redact_startup_logs(&text);
        assert!(redacted.contains("boot ok"));
        assert!(!redacted.contains("hunter2"), "password line leaked");
        assert!(!redacted.contains("abc"), "token line leaked");
        assert!(!redacted.contains("https://x"), "server_url line leaked");
        assert!(redacted.contains("[redacted sensitive startup log line]"));
        assert_eq!(
            redacted.lines().count(),
            super::STARTUP_LOG_MAX_LINES,
            "capture must be bounded to the line cap"
        );
    }

    #[tokio::test]
    async fn b1_scale_up_verifies_local_release_before_spt_start() {
        use std::sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        };
        use wiremock::{
            matchers::{method, path_regex},
            Mock, MockServer, ResponseTemplate,
        };
        let docker = MockServer::start().await;
        let stopped = Arc::new(AtomicBool::new(false));
        let observed = stopped.clone();
        Mock::given(method("POST"))
            .and(path_regex("/containers/server/stop$"))
            .respond_with(move |_: &wiremock::Request| {
                observed.store(true, Ordering::SeqCst);
                ResponseTemplate::new(204)
            })
            .expect(1)
            .mount(&docker)
            .await;
        Mock::given(method("GET"))
            .and(path_regex("/containers/server/json$"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(
                    serde_json::json!({"State":{"Status":"exited","Running":false}}),
                ),
            )
            .mount(&docker)
            .await;
        let manager = crate::container::tests::manager(&docker.uri());
        let root = tempfile::tempdir().unwrap();
        let dirs = crate::dirs::QumaDirs::from_root(root.path().into());
        std::fs::create_dir_all(dirs.mod_overlay()).unwrap();
        let fika = dirs.fika_config().unwrap();
        std::fs::create_dir_all(fika.parent().unwrap()).unwrap();
        std::fs::write(&fika, r#"{"headless":{"profiles":{"amount":0}}}"#).unwrap();
        let marker = dirs.mod_overlay().join(".fika-headless-version");
        std::fs::write(&marker, "invalid/local-release").unwrap();
        // Even a regression must fail directory preparation before executing FUSE.
        let runtime = dirs.spt_runtime();
        std::fs::create_dir_all(runtime.parent().unwrap()).unwrap();
        std::fs::write(runtime, b"mount forbidden in this fixture").unwrap();
        let db = Arc::new(parking_lot::Mutex::new(
            crate::db::Database::open(&dirs.db_path()).unwrap(),
        ));
        db.lock()
            .conn()
            .execute(
                "UPDATE headless_publication SET pending_fika_id = ?1",
                ["invalid/local-release"],
            )
            .unwrap();
        let hc = crate::config::HeadlessConfig {
            immutable_generations: true,
            ..Default::default()
        };
        let config = crate::config::Config {
            server_container: Some("server".into()),
            headless: Some(hc.clone()),
            ..Default::default()
        };
        let (_http, spt) = crate::headless::exclusions::test_support::empty_manifest_client().await;
        let forge = crate::forge::client::ForgeClient::new().unwrap();
        let converging = Arc::new(AtomicBool::new(false));
        let ctx = super::ConvergeContext {
            container_mgr: &manager,
            headless_config: &hc,
            config: &config,
            dirs: &dirs,
            spt_client: &spt,
            forge: &forge,
            converging: &converging,
            db: &db,
            client_states: None,
        };
        let transition = crate::server_transition::TransitionGuard::try_acquire(&dirs).unwrap();
        let guards = crate::headless::exclusions::lifecycle::acquire_all(&dirs)
            .unwrap()
            .into_iter()
            .enumerate()
            .map(|(i, p)| {
                crate::headless::exclusions::PreparationGuard::from_held(
                    &dirs,
                    i as u32 + 1,
                    transition.clone(),
                    p,
                )
                .unwrap()
            })
            .collect::<Vec<_>>();
        let result = super::ensure_clients(
            &ctx,
            0,
            1,
            false,
            &crate::numa::NumaTopology::empty(),
            None,
            &guards,
        )
        .await;
        let error = result.expect_err("bad local release was admitted");
        assert!(
            error.to_string().contains("invalid Fika candidate ID"),
            "unexpected failure: {error:#}"
        );
        assert!(stopped.load(Ordering::SeqCst));
        let requests = docker.received_requests().await.unwrap();
        assert!(
            requests.iter().any(|r| r.url.path().ends_with("/json")),
            "stopped state was not inspected"
        );
        assert!(
            !requests.iter().any(|r| r.url.path().ends_with("/start")),
            "SPT started before release verification"
        );
        assert_eq!(
            std::fs::read_to_string(marker).unwrap(),
            "invalid/local-release"
        );
    }

    /// Real consumer with an explicit private provider and fixture-owned guard.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn native_create(
        manager: &crate::container::ContainerManager,
        dirs: &crate::dirs::QumaDirs,
        db: &std::sync::Arc<parking_lot::Mutex<crate::db::Database>>,
        config: &crate::config::Config,
        hc: &crate::config::HeadlessConfig,
        spt: &crate::spt::server::SptClient,
        guard: crate::headless::exclusions::PreparationGuard,
    ) -> anyhow::Result<()> {
        let forge = crate::forge::client::ForgeClient::new()?;
        let flag = Default::default();
        let ctx = super::ConvergeContext {
            container_mgr: manager,
            headless_config: hc,
            config,
            dirs,
            spt_client: spt,
            forge: &forge,
            converging: &flag,
            db,
            client_states: None,
        };
        super::create_client_container(
            &ctx,
            1,
            Some("profile".into()),
            false,
            &crate::numa::NumaTopology::empty(),
            None,
            guard,
        )
        .await
    }

    pub(crate) async fn cold_create(
        f: &crate::headless::exclusions::test_support::Fixture,
        config: &crate::config::Config,
        hc: &crate::config::HeadlessConfig,
        guard: crate::headless::exclusions::PreparationGuard,
    ) -> anyhow::Result<()> {
        let spt = crate::spt::server::SptClient::new(
            config.server_host.as_deref().unwrap(),
            config.server_port.unwrap(),
        )?;
        let forge = crate::forge::client::ForgeClient::new()?;
        let flag = Default::default();
        let ctx = super::ConvergeContext {
            container_mgr: &f.manager,
            headless_config: hc,
            config,
            dirs: &f.dirs,
            spt_client: &spt,
            forge: &forge,
            converging: &flag,
            db: &f.db,
            client_states: None,
        };
        super::create_client_container(
            &ctx,
            1,
            Some("profile".into()),
            false,
            &crate::numa::NumaTopology::empty(),
            None,
            guard,
        )
        .await
    }

    #[test]
    fn owned_unconfigured_cold_publication_two_boot_matrix() {
        crate::headless::exclusions::test_support::run_cold_creation_matrix(
            "client::converge::tests::owned_unconfigured_cold_publication_two_boot_matrix",
        );
    }
    #[derive(serde::Serialize, serde::Deserialize)]
    struct GuardPreservation {
        files: std::collections::BTreeMap<std::path::PathBuf, Vec<u8>>,
        journal: Vec<u8>,
        receipt: Vec<u8>,
        upper_shape: Vec<String>,
        state_shape: Vec<String>,
        large_sha256: String,
        large_size: usize,
    }

    fn guard_shape(root: &std::path::Path) -> Vec<String> {
        fn visit(root: &std::path::Path, at: &std::path::Path, entries: &mut Vec<String>) {
            for entry in std::fs::read_dir(at).unwrap() {
                let entry = entry.unwrap();
                let path = entry.path();
                let name = path.strip_prefix(root).unwrap().display();
                if path.is_dir() {
                    entries.push(format!("dir:{name}"));
                    visit(root, &path, entries);
                } else {
                    entries.push(format!("file:{name}"));
                }
            }
        }
        let mut entries = Vec::new();
        visit(root, root, &mut entries);
        entries.sort();
        entries
    }

    fn guard_preservation(dirs: &crate::dirs::QumaDirs, large: &[u8]) -> GuardPreservation {
        use sha2::Digest;
        let upper = dirs.headless_upper(1);
        let paths = [
            upper.join("BepInEx/config/example.cfg"),
            upper.join("BepInEx/patchers/Example.dll"),
            upper.join("BepInEx/plugins/Example.dll"),
            upper.join("SPT_Runtime/user/cache/bundles/A57B32FD/example.bundle"),
            upper.join("BepInEx/config/com.fika.core.cfg"),
            dirs.profiles_dir().unwrap().join("profile.json"),
            dirs.headless_wine_prefix(1).join("user.reg"),
            upper.join("unrelated-client.txt"),
            dirs.config_path(),
        ];
        let files = paths
            .into_iter()
            .map(|path| {
                let bytes = std::fs::read(&path).unwrap();
                (path, bytes)
            })
            .collect();
        let state = dirs.root.join("headless-policy/client-1");
        GuardPreservation {
            files,
            journal: std::fs::read(state.join("journal.json")).unwrap(),
            receipt: std::fs::read(state.join("preparation.json")).unwrap(),
            upper_shape: guard_shape(&upper),
            state_shape: guard_shape(&state),
            large_sha256: format!("{:x}", sha2::Sha256::digest(large)),
            large_size: large.len(),
        }
    }

    fn assert_guard_preserved(
        dirs: &crate::dirs::QumaDirs,
        baseline: &GuardPreservation,
        large_present: bool,
        pending_directory: bool,
        edited_plugin: bool,
        current_receipt: bool,
    ) {
        use sha2::Digest;
        let upper = dirs.headless_upper(1);
        let state = dirs.root.join("headless-policy/client-1");
        for (path, bytes) in &baseline.files {
            let expected = if edited_plugin && path == &upper.join("BepInEx/plugins/Example.dll") {
                b"edited".as_slice()
            } else {
                bytes.as_slice()
            };
            assert_eq!(
                std::fs::read(path).unwrap(),
                expected,
                "changed owned/personal file: {}",
                path.display()
            );
        }
        let journal = std::fs::read(state.join("journal.json")).unwrap();
        if large_present {
            // The baseline predates this one genuine creation, not its ownership peers.
            let key = "BepInEx/plugins/A-large.dll";
            let expected: serde_json::Value = serde_json::from_slice(&baseline.journal).unwrap();
            assert!(expected["materializations"]["files"].get(key).is_none());
            let mut current: serde_json::Value = serde_json::from_slice(&journal).unwrap();
            let record = current["materializations"]["files"]
                .as_object_mut()
                .unwrap()
                .remove(key)
                .expect("placed large plugin has no ownership record");
            let owned: crate::headless::provisioning::OwnedMaterialization =
                serde_json::from_value(record.clone()).unwrap();
            assert_eq!(record, serde_json::to_value(&owned).unwrap());
            assert!(owned.valid(), "invalid large-plugin ownership record");
            owned
                .verify_full(
                    &crate::spt::scoped::ScopedDir::open(&upper).unwrap(),
                    std::path::Path::new(key),
                )
                .unwrap();
            assert_eq!(
                current, expected,
                "journal delta exceeds large-plugin ownership"
            );
            // Compact journal encoding and the following Example.dll entry are fixed
            // by this fixture. Remove only the validated entry, retaining all other bytes.
            let entry = format!("\"{key}\":{},", serde_json::to_string(&owned).unwrap());
            let journal = std::str::from_utf8(&journal).unwrap();
            assert_eq!(journal.matches(&entry).count(), 1);
            assert_eq!(journal.replacen(&entry, "", 1).as_bytes(), baseline.journal);
        } else {
            assert_eq!(journal, baseline.journal);
        }
        let receipt = std::fs::read(state.join("preparation.json")).unwrap();
        if current_receipt {
            assert_ne!(
                receipt, baseline.receipt,
                "current completion not published"
            );
        } else {
            assert_eq!(receipt, baseline.receipt, "prior receipt changed");
        }
        let large = upper.join("BepInEx/plugins/A-large.dll");
        if large_present {
            let bytes = std::fs::read(&large).unwrap();
            assert_eq!(bytes.len(), baseline.large_size);
            assert_eq!(
                format!("{:x}", sha2::Sha256::digest(&bytes)),
                baseline.large_sha256
            );
        } else {
            assert!(!large.exists(), "partial final placement");
        }
        let mut expected_upper = baseline.upper_shape.clone();
        if large_present {
            expected_upper.push("file:BepInEx/plugins/A-large.dll".into());
            expected_upper.sort();
        }
        assert_eq!(guard_shape(&upper), expected_upper, "upper shape changed");
        let mut expected_state = baseline.state_shape.clone();
        if pending_directory {
            expected_state.push("dir:preparation.next".into());
            expected_state.sort();
        }
        assert_eq!(guard_shape(&state), expected_state, "state shape changed");
    }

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
                    let (_http, spt) = crate::headless::exclusions::test_support::empty_manifest_client().await;
                    let forge = crate::forge::client::ForgeClient::new().unwrap();
                    let flag = Default::default();
                    let ctx = super::ConvergeContext {
                        container_mgr: &f.manager, headless_config: &hc, config: &config,
                        dirs: &f.dirs, spt_client: &spt, forge: &forge, converging: &flag, db: &f.db,
                        client_states: None,
                    };
                    let scaling = std::env::var("QUMA_TASK2_CASE").unwrap() == "generation-scale";
                    let transition = crate::server_transition::TransitionGuard::try_acquire(&f.dirs).unwrap();
                    let guards = crate::headless::exclusions::lifecycle::acquire_all(&f.dirs).unwrap();
                    let preparation_guards = guards.iter().enumerate().map(|(offset, policy)| {
                        crate::headless::exclusions::PreparationGuard::from_held(&f.dirs, offset as u32 + 1, transition.clone(), policy.clone()).unwrap()
                    }).collect::<Vec<_>>();
                    if scaling {
                        // Deliberately no server Fika config: this bounds the test
                        // after real excess-client teardown, before server access.
                        assert!(super::remove_excess_clients(&ctx, 1, 0, &preparation_guards).await.is_err());
                        assert!(!f.dirs.headless_overlay(1).exists());
                    } else {
                        super::remove_all_managed_containers(&f.manager, &f.dirs, &guards).await.unwrap();
                        assert_eq!(std::fs::read(&journal).unwrap(), before_bytes);
                    }
                    assert_eq!(std::fs::read(peer).unwrap(), peer_before);
                    let cfg = f.dirs.headless_upper(1).join("BepInEx/config/com.fika.core.cfg");
                    std::fs::create_dir_all(cfg.parent().unwrap()).unwrap();
                    std::fs::write(cfg, "[Network]\nUDPPort = 0\n").unwrap();
                    super::create_client_container(&ctx, 1, Some("profile".into()), false,
                        &crate::numa::NumaTopology::empty(), None, preparation_guards[0].clone()).await.unwrap();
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
        use crate::headless::exclusions::{reconcile_private_overlay, PolicySnapshot};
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
        let guard = crate::headless::exclusions::test_support::preparation_guard(&dirs, 1).unwrap();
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
        crate::headless::exclusions::destroy_private_overlay(&dirs, 1, guard.policy()).unwrap();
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
                        client_states: None,
                    };
                    let transition =
                        crate::server_transition::TransitionGuard::try_acquire(&f.dirs).unwrap();
                    let guards = crate::headless::exclusions::lifecycle::acquire_all(&f.dirs)
                        .unwrap()
                        .into_iter()
                        .enumerate()
                        .map(|(offset, policy)| {
                            crate::headless::exclusions::PreparationGuard::from_held(
                                &f.dirs,
                                offset as u32 + 1,
                                transition.clone(),
                                policy,
                            )
                            .unwrap()
                        })
                        .collect::<Vec<_>>();
                    let result = super::restart_running_clients(&ctx, 1, &guards).await;
                    if invalid {
                        assert!(result.is_err());
                    } else {
                        result.unwrap();
                    }
                },
            );
        }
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
                    let (_http, spt) = crate::headless::exclusions::test_support::empty_manifest_client().await;
                    let forge = crate::forge::client::ForgeClient::new().unwrap();
                    let flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
                    let ctx = super::ConvergeContext {container_mgr:&f.manager,headless_config:&hc,config:&config,dirs:&f.dirs,spt_client:&spt,forge:&forge,converging:&flag,db:&f.db,client_states:None};
                    let guard = crate::headless::exclusions::test_support::preparation_guard(&f.dirs,1).unwrap();
                    let topology=crate::numa::NumaTopology::empty();
                    let mut future = Box::pin(super::create_client_container(&ctx,1,Some("profile".into()),false,&topology,None,guard));
                    if case=="cancel" {
                        let entered=f.dirs.root.join("entered");
                        tokio::time::timeout(std::time::Duration::from_secs(10),async {
                            loop {tokio::select! { result=&mut future=>panic!("preparation ended before cancellation: {result:?}"),_ = tokio::time::sleep(std::time::Duration::from_millis(5))=>{if entered.exists(){break}}}}
                        }).await.unwrap();
                        drop(future);
                        let retained=crate::headless::exclusions::PolicyOperationGuard::acquire(&f.dirs,1).is_err();
                        std::fs::write(f.dirs.root.join("release"),b"go").unwrap();
                        assert!(retained,"detached blocking work lost guard");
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
    #[test]
    fn owned_creation_has_complete_published_payload_before_first_start() {
        crate::headless::exclusions::test_support::run(
            "client::converge::tests::owned_creation_has_complete_published_payload_before_first_start",
            "payload-cold",
            |f| async move {
                use wiremock::matchers::{method, path};
                use wiremock::{Mock, MockServer, ResponseTemplate};
                let http = MockServer::start().await;
                Mock::given(method("GET"))
                    .and(path("/singleplayer/bundles"))
                    .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                        {"ModPath":"user/mods/Example",
                         "FileName":"example.bundle","Crc":2776314621u64,"Size":6}
                    ])))
                    .mount(&http).await;
                let config = crate::config::Config::default();
                let hc = crate::config::HeadlessConfig::default();
                let spt = crate::spt::server::SptClient::for_test_url(&http.uri()).unwrap();
                let forge = crate::forge::client::ForgeClient::new().unwrap();
                let flag = Default::default();
                let ctx = super::ConvergeContext {
                    container_mgr: &f.manager, headless_config: &hc, config: &config,
                    dirs: &f.dirs, spt_client: &spt, forge: &forge, converging: &flag, db: &f.db,
                    client_states: None,
                };
                let guard = crate::headless::exclusions::test_support::preparation_guard(&f.dirs, 1).unwrap();
                super::create_client_container(&ctx, 1, Some("profile".into()), false,
                    &crate::numa::NumaTopology::empty(), None, guard).await.unwrap();
            },
        );
    }
    #[test]
    fn cancelled_stopped_start_keeps_copy_guard_until_completion() {
        crate::headless::exclusions::test_support::run(
            "client::converge::tests::cancelled_stopped_start_keeps_copy_guard_until_completion",
            "guard-copy",
            |f| async move {
                use crate::headless::{exclusions::PolicyOperationGuard, provisioning::copy_probe};
                use std::time::Duration;
                let server = crate::headless::exclusions::test_support::ManifestServer::start();
                let mut config = crate::config::Config::default();
                config.server_host = Some("127.0.0.1".into());
                config.server_port = Some(server.port);
                config.save(&f.dirs.config_path()).unwrap();
                let spt = crate::spt::server::SptClient::new("127.0.0.1", server.port).unwrap();
                let upper = f.dirs.headless_upper(1);
                let final_file = upper.join("BepInEx/plugins/A-large.dll");
                let receipt = f
                    .dirs
                    .root
                    .join("headless-policy/client-1/preparation.json");
                let unrelated = upper.join("unrelated.txt");
                std::fs::write(&unrelated, b"keep").unwrap();
                let profile = f.dirs.root.join("profile-sentinel");
                std::fs::write(&profile, b"profile").unwrap();
                let wine = f.dirs.headless_overlay(1).join("wine-prefix/user.reg");
                std::fs::create_dir_all(wine.parent().unwrap()).unwrap();
                std::fs::write(&wine, b"wine").unwrap();
                let (entered, release) = copy_probe::arm(false);
                let guard =
                    crate::headless::exclusions::test_support::preparation_guard(&f.dirs, 1)
                        .unwrap();
                let mut future = Box::pin(crate::headless::exclusions::lifecycle::start_locked(
                    &f.manager, &f.dirs, &spt, &f.db, 1, guard,
                ));
                let arrived = tokio::task::spawn_blocking(move || {
                    entered.recv_timeout(Duration::from_secs(10))
                });
                let reached = tokio::select! {
                    result = &mut future => panic!("start returned before copy latch: {result:?}"),
                    result = arrived => result.unwrap(),
                };
                let temporary =
                    crate::headless::exclusions::test_support::preparation_temporary_with_size(
                        &upper,
                        Some(64 * 1024),
                    );
                let temporary_size =
                    temporary.and_then(|path| std::fs::metadata(path).ok().map(|m| m.len()));
                let before = std::fs::read_to_string(f.dirs.root.join("docker-requests.log"))
                    .unwrap_or_default();
                let final_before = final_file.exists();
                let receipt_before = receipt.exists();
                drop(future); // Drops caller-owned guard, not the blocking clone.
                let contender = PolicyOperationGuard::acquire(&f.dirs, 1)
                    .err()
                    .map(|e| format!("{e:#}"));
                release.send(()).unwrap();
                let reacquired = tokio::time::timeout(Duration::from_secs(10), async {
                    loop {
                        if let Ok(guard) = PolicyOperationGuard::acquire(&f.dirs, 1) {
                            break guard;
                        }
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .unwrap();
                drop(reacquired);
                assert!(reached.is_ok(), "copy did not reach I/O latch: {reached:?}");
                assert_eq!(temporary_size, Some(64 * 1024));
                assert!(!final_before && !receipt_before);
                assert_eq!(contender.as_deref(), Some("headless policy operation is busy: lock acquisition failed because the operation would block"));
                assert!(
                    !before.contains("/start")
                        && !before.contains("/stop")
                        && !before.contains("/create?")
                        && !before.contains("DELETE ")
                );
                assert_eq!(std::fs::metadata(&final_file).unwrap().len(), 192 * 1024);
                assert!(receipt.is_file());
                let after =
                    std::fs::read_to_string(f.dirs.root.join("docker-requests.log")).unwrap();
                assert_eq!(after, before, "cancelled caller continued into lifecycle");
                assert_eq!(std::fs::read(&unrelated).unwrap(), b"keep");
                assert_eq!(std::fs::read(&profile).unwrap(), b"profile");
                assert_eq!(std::fs::read(&wine).unwrap(), b"wine");
                assert_eq!(server.requests.load(std::sync::atomic::Ordering::SeqCst), 1);
                let guard =
                    crate::headless::exclusions::test_support::preparation_guard(&f.dirs, 1)
                        .unwrap();
                crate::headless::exclusions::lifecycle::start_locked(
                    &f.manager, &f.dirs, &spt, &f.db, 1, guard,
                )
                .await
                .unwrap();
                crate::headless::exclusions::test_support::assert_guard_start_oracle_sensitivity(
                    &f.dirs,
                );
                let started =
                    std::fs::read_to_string(f.dirs.root.join("docker-requests.log")).unwrap();
                assert_eq!(
                    started.matches("/start").count(),
                    1,
                    "control did not start exactly once"
                );
                assert!(
                    !started.contains("/stop")
                        && !started.contains("/create?")
                        && !started.contains("DELETE ")
                );
                println!("guard-copy original=owned-id temp_bytes={} contender={:?} manifest_requests={} receipt={} requests_before={:?} requests_after={:?}",
                    temporary_size.unwrap(), contender, server.requests.load(std::sync::atomic::Ordering::SeqCst), receipt.display(), before, after);
            },
        );
    }

    #[test]
    fn mid_copy_and_completion_failure_reopen_into_guarded_start() {
        crate::headless::exclusions::test_support::run(
            "client::converge::tests::mid_copy_and_completion_failure_reopen_into_guarded_start",
            "guard-resume",
            |f| async move {
                use crate::headless::{exclusions::lifecycle, provisioning::copy_probe};
                use sha2::Digest;
                use std::time::Duration;
                if std::env::var_os("QUMA_TASK3_REOPEN").is_some() {
                    let config =
                        crate::config::Config::load_read_only_with_env(&f.dirs.config_path())
                            .unwrap();
                    let (host, port) = crate::server_detect::resolve_server_addr(&config, &f.dirs);
                    let spt = crate::spt::server::SptClient::new(&host, port).unwrap();
                    let state = f.dirs.root.join("headless-policy/client-1");
                    let baseline: GuardPreservation = serde_json::from_slice(
                        &std::fs::read(f.dirs.root.join("guard-preservation.json")).unwrap(),
                    )
                    .unwrap();
                    assert_guard_preserved(&f.dirs, &baseline, true, false, false, false);
                    let prior: serde_json::Value = serde_json::from_slice(
                        &std::fs::read(state.join("preparation.json")).unwrap(),
                    )
                    .unwrap();
                    let plugin = f.dirs.headless_upper(1).join("BepInEx/plugins/Example.dll");
                    std::fs::write(&plugin, b"edited").unwrap();
                    let guard =
                        crate::headless::exclusions::test_support::preparation_guard(&f.dirs, 1)
                            .unwrap();
                    let conflict =
                        lifecycle::start_locked(&f.manager, &f.dirs, &spt, &f.db, 1, guard)
                            .await
                            .unwrap_err();
                    assert!(format!("{conflict:#}").contains("conflicting published files"));
                    assert_eq!(std::fs::read(&plugin).unwrap(), b"edited");
                    assert_guard_preserved(&f.dirs, &baseline, true, false, true, false);
                    assert_eq!(
                        serde_json::from_slice::<serde_json::Value>(
                            &std::fs::read(state.join("preparation.json")).unwrap()
                        )
                        .unwrap(),
                        prior
                    );
                    // Explicit fixture-owner resolution, never preparation overwriting the edit.
                    std::fs::write(&plugin, b"plugin").unwrap();
                    assert_guard_preserved(&f.dirs, &baseline, true, false, false, false);
                    let placed = f.dirs.headless_upper(1).join("BepInEx/plugins/A-large.dll");
                    let inode =
                        std::os::unix::fs::MetadataExt::ino(&std::fs::metadata(&placed).unwrap());
                    let guard =
                        crate::headless::exclusions::test_support::preparation_guard(&f.dirs, 1)
                            .unwrap();
                    lifecycle::start_locked(&f.manager, &f.dirs, &spt, &f.db, 1, guard)
                        .await
                        .unwrap();
                    let started =
                        std::fs::read_to_string(f.dirs.root.join("docker-requests.log")).unwrap();
                    assert_eq!(
                        started.matches("/start").count(),
                        1,
                        "retry did not start exactly once"
                    );
                    assert!(
                        !started.contains("/stop")
                            && !started.contains("/create?")
                            && !started.contains("DELETE ")
                    );
                    let reads = crate::headless::provisioning::take_bulk_reads();
                    assert_eq!(reads[2], 0, "fresh process recopied an already valid file");
                    assert_eq!(
                        std::os::unix::fs::MetadataExt::ino(&std::fs::metadata(&placed).unwrap()),
                        inode
                    );
                    let current: serde_json::Value = serde_json::from_slice(
                        &std::fs::read(state.join("preparation.json")).unwrap(),
                    )
                    .unwrap();
                    let current_bytes = std::fs::read(state.join("preparation.json")).unwrap();
                    assert_ne!(current["inventory"], prior["inventory"]);
                    assert_eq!(current["files"].as_object().unwrap().len(), 5);
                    assert_guard_preserved(&f.dirs, &baseline, true, false, false, true);
                    println!("reopened conflict={conflict:#} reused_inode={inode} current_inventory={} current_receipt_sha256={:x} complete_files=5 inventory_calls={} hashed_bytes={} copied_bytes={}", current["inventory"], sha2::Sha256::digest(&current_bytes), reads[0], reads[1], reads[2]);
                    return;
                }
                let server = crate::headless::exclusions::test_support::ManifestServer::start();
                let mut config = crate::config::Config::default();
                config.server_host = Some("127.0.0.1".into());
                config.server_port = Some(server.port);
                config.save(&f.dirs.config_path()).unwrap();
                let spt = crate::spt::server::SptClient::new("127.0.0.1", server.port).unwrap();
                let profile = f.dirs.profiles_dir().unwrap().join("profile.json");
                std::fs::create_dir_all(profile.parent().unwrap()).unwrap();
                std::fs::write(&profile, br#"{"_id":"profile","characters":{}}"#).unwrap();
                let wine = f.dirs.headless_wine_prefix(1).join("user.reg");
                std::fs::create_dir_all(wine.parent().unwrap()).unwrap();
                std::fs::write(&wine, b"WINE REGISTRY Version 2\n").unwrap();
                std::fs::write(
                    f.dirs.headless_upper(1).join("unrelated-client.txt"),
                    b"personal",
                )
                .unwrap();
                let source = f.dirs.mod_overlay().join("BepInEx/plugins/A-large.dll");
                let bytes = std::fs::read(&source).unwrap();
                std::fs::remove_file(&source).unwrap();
                let guard =
                    crate::headless::exclusions::test_support::preparation_guard(&f.dirs, 1)
                        .unwrap();
                let policy = lifecycle::current_policy(&f.db).unwrap();
                crate::headless::exclusions::runtime::prepare_stopped_client(
                    &f.manager, &f.dirs, &spt, policy, 1, guard,
                )
                .await
                .unwrap();
                let state = f.dirs.root.join("headless-policy/client-1");
                let prior = std::fs::read(state.join("preparation.json")).unwrap();
                let old: serde_json::Value = serde_json::from_slice(&prior).unwrap();
                assert_eq!(old["files"].as_object().unwrap().len(), 4);
                let baseline = guard_preservation(&f.dirs, &bytes);
                std::fs::write(
                    f.dirs.root.join("guard-preservation.json"),
                    serde_json::to_vec(&baseline).unwrap(),
                )
                .unwrap();
                assert_guard_preserved(&f.dirs, &baseline, false, false, false, false);
                std::fs::write(&source, &bytes).unwrap();
                let (entered, release) = copy_probe::arm(true);
                let guard =
                    crate::headless::exclusions::test_support::preparation_guard(&f.dirs, 1)
                        .unwrap();
                let mut future = Box::pin(lifecycle::start_locked(
                    &f.manager, &f.dirs, &spt, &f.db, 1, guard,
                ));
                let arrival = tokio::task::spawn_blocking(move || {
                    entered.recv_timeout(Duration::from_secs(10))
                });
                let reached = tokio::select! {
                    result = &mut future => panic!("start returned before failure latch: {result:?}"),
                    result = arrival => result.unwrap(),
                };
                let final_file = f.dirs.headless_upper(1).join("BepInEx/plugins/A-large.dll");
                let temporary =
                    crate::headless::exclusions::test_support::preparation_temporary_with_size(
                        &f.dirs.headless_upper(1),
                        Some(64 * 1024),
                    );
                let partial_size =
                    temporary.and_then(|p| std::fs::metadata(p).ok().map(|m| m.len()));
                let final_before = final_file.exists();
                release.send(()).unwrap();
                let failure = future.await.unwrap_err();
                assert!(
                    reached.is_ok()
                        && format!("{failure:#}").contains("injected mid-copy I/O failure")
                );
                let copy_failure = format!("{failure:#}");
                assert_eq!(partial_size, Some(64 * 1024));
                assert!(!final_before && !final_file.exists());
                assert_eq!(
                    std::fs::read(state.join("preparation.json")).unwrap(),
                    prior
                );
                assert!(!std::fs::read_dir(f.dirs.headless_upper(1))
                    .unwrap()
                    .any(|e| e
                        .unwrap()
                        .file_name()
                        .to_string_lossy()
                        .starts_with(".quma-preparation-")));
                assert_guard_preserved(&f.dirs, &baseline, false, false, false, false);
                std::fs::create_dir(state.join("preparation.next")).unwrap();
                let guard =
                    crate::headless::exclusions::test_support::preparation_guard(&f.dirs, 1)
                        .unwrap();
                let failure = lifecycle::start_locked(&f.manager, &f.dirs, &spt, &f.db, 1, guard)
                    .await
                    .unwrap_err();
                assert_eq!(
                    format!("{failure:#}"),
                    "File exists (os error 17)",
                    "unexpected completion-state failure"
                );
                assert_eq!(
                    std::fs::metadata(&final_file).unwrap().len(),
                    bytes.len() as u64
                );
                assert_eq!(
                    std::fs::read(state.join("preparation.json")).unwrap(),
                    prior
                );
                assert_guard_preserved(&f.dirs, &baseline, true, true, false, false);
                std::fs::remove_dir(state.join("preparation.next")).unwrap();
                assert_guard_preserved(&f.dirs, &baseline, true, false, false, false);
                let before =
                    std::fs::read_to_string(f.dirs.root.join("docker-requests.log")).unwrap();
                assert!(
                    !before.contains("/start")
                        && !before.contains("/stop")
                        && !before.contains("/create?")
                        && !before.contains("DELETE ")
                );
                let child = std::process::Command::new(std::env::current_exe().unwrap())
                    .args(["--exact", "client::converge::tests::mid_copy_and_completion_failure_reopen_into_guarded_start", "--nocapture"])
                    .env("QUMA_TASK3_REOPEN", "1").output().unwrap();
                assert!(
                    child.status.success(),
                    "reopen: {} {}",
                    String::from_utf8_lossy(&child.stdout),
                    String::from_utf8_lossy(&child.stderr)
                );
                print!("{}", String::from_utf8_lossy(&child.stdout));
                assert!(server.requests.load(std::sync::atomic::Ordering::SeqCst) >= 4);
                println!("midcopy_error={copy_failure} completion_error={failure:#} partial_bytes={partial_size:?} old_inventory={} old_receipt_sha256={:x} payload_sha256={:x} manifest_requests={} lifecycle_before_reopen={before:?}",
                    old["inventory"], sha2::Sha256::digest(&prior), sha2::Sha256::digest(&bytes), server.requests.load(std::sync::atomic::Ordering::SeqCst));
            },
        );
    }

    #[test]
    fn replaced_backing_refuses_creation_preparation_without_start_or_journal_change() {
        crate::headless::exclusions::test_support::run(
            "client::converge::tests::replaced_backing_refuses_creation_preparation_without_start_or_journal_change",
            "backing-replace",
            |f| async move {
                crate::headless::exclusions::test_support::seed_generation(&f, &[1]);
                let journal = f.dirs.root.join("headless-policy/client-1/journal.json");
                let before = std::fs::read(&journal).unwrap();
                std::fs::write(f.dirs.headless_upper(1).join("original-sentinel"), b"original").unwrap();
                let (_http, spt) = crate::headless::exclusions::test_support::empty_manifest_client().await;
                let config = crate::config::Config::default();
                let hc = crate::config::HeadlessConfig::default();
                let forge = crate::forge::client::ForgeClient::new().unwrap();
                let flag = Default::default();
                let ctx = super::ConvergeContext {
                    container_mgr: &f.manager, headless_config: &hc, config: &config,
                    dirs: &f.dirs, spt_client: &spt, forge: &forge, converging: &flag, db: &f.db,
                    client_states: None,
                };
                let guard = crate::headless::exclusions::test_support::preparation_guard(&f.dirs, 1).unwrap();
                assert!(super::create_client_container(&ctx, 1, Some("profile".into()), false,
                    &crate::numa::NumaTopology::empty(), None, guard).await.is_err());
                assert_eq!(std::fs::read(journal).unwrap(), before);
                assert_eq!(std::fs::read(f.dirs.root.join("original-upper/original-sentinel")).unwrap(), b"original");
                assert_eq!(std::fs::read(f.dirs.headless_upper(1).join("replacement-sentinel")).unwrap(), b"replacement");
            },
        );
    }
    #[test]
    fn running_incomplete_ticks_defer_bulk_work_and_stopped_creation_prepares() {
        use crate::headless::exclusions::test_support;
        for case in ["tick-running", "tick-create"] {
            test_support::run(
                "client::converge::tests::running_incomplete_ticks_defer_bulk_work_and_stopped_creation_prepares",
                case,
                |f| async move {
                    use wiremock::matchers::{method, path};
                    use wiremock::{Mock, MockServer, ResponseTemplate};
                    let case = std::env::var("QUMA_TASK2_CASE").unwrap();
                    let http = MockServer::start().await;
                    for (url, body) in [
                        ("/singleplayer/bundles", serde_json::json!([{
                            "ModPath":"user/mods/Example",
                            "FileName":"example.bundle","Crc":2776314621u64,"Size":6
                        }])),
                        ("/launcher/v2/ping", serde_json::json!({"Response":"Pong!"})),
                        ("/fika/headless/get", serde_json::json!({"headlesses":{}})),
                    ] {
                        Mock::given(method("GET")).and(path(url))
                            .respond_with(ResponseTemplate::new(200).set_body_json(body))
                            .mount(&http).await;
                    }
                    let spt = crate::spt::server::SptClient::for_test_url(&http.uri()).unwrap();
                    let mut config = crate::config::Config::default();
                    let diagnostic_server = (case == "tick-running")
                        .then(test_support::ManifestServer::start);
                    if let Some(server) = &diagnostic_server {
                        config.server_host = Some("127.0.0.1".into());
                        config.server_port = Some(server.port);
                    }
                    let mut hc = crate::config::HeadlessConfig::default();
                    hc.clients.push(crate::config::HeadlessClientDef::default());
                    hc.memory_restart_threshold = 0;
                    config.headless = Some(hc.clone());
                    config.save(&f.dirs.config_path()).unwrap();
                    let forge = crate::forge::client::ForgeClient::new().unwrap();
                    let flag = Default::default();
                    if case == "tick-create" {
                        let ctx = super::ConvergeContext {
                            container_mgr: &f.manager, headless_config: &hc, config: &config,
                            dirs: &f.dirs, spt_client: &spt, forge: &forge, converging: &flag, db: &f.db,
                            client_states: None,
                        };
                        let guard = crate::headless::exclusions::test_support::preparation_guard(&f.dirs, 1).unwrap();
                        super::create_client_container(&ctx, 1, Some("profile".into()), false,
                            &crate::numa::NumaTopology::empty(), None, guard).await.unwrap();
                        let requests = http.received_requests().await.unwrap();
                        let manifest = requests.iter().filter(|r| r.url.path() == "/singleplayer/bundles").count();
                        let reads = crate::headless::provisioning::take_bulk_reads();
                        assert!(manifest > 0 && reads[0] > 0 && reads[1] > 0 && reads[2] > 0,
                            "stopped/create positive control did not prepare: manifest={manifest} reads={reads:?}");
                        println!("positive manifest={manifest} inventory_calls={} hashed_bytes={} copied_bytes={}", reads[0], reads[1], reads[2]);
                        return;
                    }

                    // Existing running client has no preparation receipt or published payload.
                    test_support::seed_generation(&f, &[1]);
                    let upper = f.dirs.headless_upper(1);
                    let cfg = upper.join("BepInEx/config/com.fika.core.cfg");
                    std::fs::create_dir_all(cfg.parent().unwrap()).unwrap();
                    std::fs::write(&cfg, b"[Network]\nUDP Port = 25565\n").unwrap();
                    let profile = f.dirs.root.join("headless-profile-sentinel");
                    std::fs::write(&profile, b"profile unchanged").unwrap();
                    let wine = f.dirs.headless_overlay(1).join("wine-prefix/user.reg");
                    std::fs::create_dir_all(wine.parent().unwrap()).unwrap();
                    std::fs::write(&wine, b"wine unchanged").unwrap();
                    let receipt = f.dirs.root.join("headless-policy/client-1/preparation.json");
                    assert!(!receipt.exists());
                    assert!(!upper.join("BepInEx/plugins/Example.dll").exists());
                    let observed = f.manager.inspect("fika-headless-1").await.unwrap();
                    assert_eq!(observed.id.as_deref(), Some("owned-id"));
                    assert_eq!(observed.state.as_ref().and_then(|s| s.running), Some(true));
                    assert_eq!(observed.state.as_ref().and_then(|s| s.pid), Some(123));
                    assert_eq!(observed.config.as_ref().and_then(|c| c.env.as_ref()).unwrap(), &["PROFILE_ID=profile"]);
                    assert!(observed.host_config.as_ref().and_then(|h| h.binds.as_ref()).unwrap()
                        .iter().any(|bind| bind.contains(":/opt/tarkov:O,upperdir=")));
                    let policy = crate::headless::exclusions::lifecycle::current_policy(&f.db).unwrap();
                    let inventory = crate::headless::provisioning::load_inventory_from_client(&f.dirs, &spt, &policy).await.unwrap();
                    let pending = crate::headless::provisioning::check_private_client(
                        &f.dirs, &policy, 1, &inventory,
                        crate::headless::provisioning::VerificationMode::Cached).unwrap();
                    assert!(pending.pending >= 4 && pending.conflicting.is_empty(), "expected real incomplete payload: {pending:?}");
                    let snapshot = |root: &std::path::Path| {
                        fn walk(root: &std::path::Path, path: &std::path::Path,
                            out: &mut std::collections::BTreeMap<std::path::PathBuf, (u32, Vec<u8>)>) {
                            use std::os::unix::fs::PermissionsExt;
                            if !path.exists() { return; }
                            for item in std::fs::read_dir(path).unwrap() {
                                let item = item.unwrap(); let p = item.path();
                                let meta = std::fs::symlink_metadata(&p).unwrap();
                                let mode = meta.permissions().mode();
                                let data = if meta.is_file() { std::fs::read(&p).unwrap() } else { Vec::new() };
                                out.insert(p.strip_prefix(root).unwrap().to_owned(), (mode, data));
                                if meta.is_dir() { walk(root, &p, out); }
                            }
                        }
                        let mut out = std::collections::BTreeMap::new();
                        walk(root, root, &mut out); out
                    };
                    let before = snapshot(&f.dirs.headless_overlay(1));
                    let state_before = snapshot(&f.dirs.root.join("headless-policy"));
                    let config_before = std::fs::read(f.dirs.config_path()).unwrap();
                    let profile_before = std::fs::read(&profile).unwrap();
                    let _ = crate::headless::provisioning::take_bulk_reads();
                    let requests_before = http.received_requests().await.unwrap().len();
                    let supervisor = crate::client::supervisor::ClientSupervisor::new(
                        f.manager.clone(), std::sync::Arc::new(f.dirs.clone()), spt,
                        std::sync::Arc::new(parking_lot::RwLock::new(config)), f.dirs.config_path(),
                        f.db.clone(), flag, tokio_util::sync::CancellationToken::new());
                    for _ in 0..3 {
                        supervisor.tick().await.unwrap();
                        assert_eq!(supervisor.state().read().await[0].container_status, crate::client::ContainerStatus::Running);
                        assert_eq!(supervisor.state().read().await[0].profile_id.as_deref(), Some("profile"));
                    }
                    let requests = http.received_requests().await.unwrap();
                    let new_requests = &requests[requests_before..];
                    let count = |url| new_requests.iter().filter(|r| r.url.path() == url).count();
                    let reads = crate::headless::provisioning::take_bulk_reads();
                    assert_eq!((count("/launcher/v2/ping"), count("/fika/headless/get")), (3, 3));
                    assert_eq!(count("/singleplayer/bundles"), 0, "unchanged tick loaded manifest");
                    assert_eq!(reads, [0, 0, 0], "unchanged tick loaded/hashed/copied publication");
                    assert_eq!(snapshot(&f.dirs.headless_overlay(1)), before, "running client overlay changed");
                    assert_eq!(snapshot(&f.dirs.root.join("headless-policy")), state_before, "journal/receipt changed");
                    assert_eq!(std::fs::read(f.dirs.config_path()).unwrap(), config_before);
                    assert_eq!(std::fs::read(&profile).unwrap(), profile_before);
                    assert!(!receipt.exists());
                    let still_pending = crate::headless::provisioning::check_private_client(
                        &f.dirs, &policy, 1, &inventory,
                        crate::headless::provisioning::VerificationMode::Cached).unwrap();
                    assert_eq!(still_pending.pending, pending.pending, "running deferral lost pending work");
                    // The real offline CLI dispatch, not a direct PreparationReport,
                    // must make this pending work reachable to an operator.
                    crate::cli::headless::run(&crate::cli::headless::HeadlessAction::Prepare {
                        client: 1, check: true, full: false,
                    }, &f.dirs, None).await.unwrap();
                    let diagnostic = crate::headless::provisioning::take_bulk_reads();
                    assert_eq!(diagnostic_server.as_ref().unwrap().requests.load(std::sync::atomic::Ordering::SeqCst), 1);
                    assert_eq!(diagnostic[0], 1, "on-demand check must load the actual inventory");
                    assert_eq!(diagnostic[2], 0, "read-only check must not copy payload");
                    println!("diagnostic manifest=1 inventory_calls={} hashed_bytes={} copied_bytes={}",
                        diagnostic[0], diagnostic[1], diagnostic[2]);
                    std::fs::write(f.dirs.root.join("check-replace"), b"after first diagnostic").unwrap();
                    let replaced = crate::cli::headless::run(&crate::cli::headless::HeadlessAction::Prepare {
                        client: 1, check: true, full: false,
                    }, &f.dirs, None).await.unwrap_err();
                    assert!(replaced.to_string().contains("context changed"),
                        "read-only check accepted replacement: {replaced:#}");
                    let refused = crate::cli::headless::run(&crate::cli::headless::HeadlessAction::Prepare {
                        client: 1, check: false, full: false,
                    }, &f.dirs, None).await.unwrap_err();
                    assert!(refused.to_string().contains("fully stopped"), "mutating prepare admitted running: {refused:#}");
                    assert_eq!(snapshot(&f.dirs.headless_overlay(1)), before);
                    assert_eq!(snapshot(&f.dirs.root.join("headless-policy")), state_before);
                    assert_eq!(std::fs::read(f.dirs.config_path()).unwrap(), config_before);
                    assert_eq!(std::fs::read(&profile).unwrap(), profile_before);
                    assert!(!receipt.exists());
                    println!("running pending={} ticks=3 status=3 config=3 manifest={} inventory_calls={} hashed_bytes={} copied_bytes={}",
                        pending.pending, count("/singleplayer/bundles"), reads[0], reads[1], reads[2]);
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
        let install_dir = tmp.path().join("install");
        let overlay_dir = tmp.path().join("overlay/client-1");

        std::fs::create_dir_all(&install_dir).unwrap();

        setup_client_overlay(&install_dir, &overlay_dir, 1, false).unwrap();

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
    fn b1_readiness_render_mapping_aliases() {
        for key in ["Use UPnP", "Use Port Mapping"] {
            for (old, new) in [("true", false), ("false", true)] {
                let input = format!("[Network]\r\n# retained\r\nUDP Port = 1\r\n{key} = {old}\r\nOther = unchanged\r\n");
                let expected = format!("[Network]\r\n# retained\r\nUDP Port = 1\r\n{key} = {new}\r\nOther = unchanged\r\n");
                assert_eq!(
                    render_b1_fika_config(Some(input.as_bytes()), 1, None, new, None).unwrap(),
                    expected.as_bytes()
                );
            }
        }
        for settings in [
            "",
            "Use UPnP = true\nUse Port Mapping = false\n",
            "Use Port Mapping = false\nUse UPnP = true\n",
            "Use UPnP = true\nUse UPnP = false\n",
            "Use Port Mapping = true\nUse Port Mapping = false\n",
        ] {
            let input = format!("UDP Port = 1\n{settings}");
            let error = render_b1_fika_config(Some(input.as_bytes()), 1, None, false, None)
                .unwrap_err()
                .to_string();
            assert!(error.contains("Use UPnP"), "{error}");
            assert!(!error.contains("true") && !error.contains("false"));
        }
    }

    #[test]
    fn b1_readiness_render_requires_requested_keys() {
        let complete = "UDP Port = 1\nUse UPnP = true\nForce IP = \nLast Version = old\n";
        for missing in ["UDP Port", "Use UPnP", "Force IP", "Last Version"] {
            let input = complete
                .lines()
                .filter(|line| !line.starts_with(missing))
                .collect::<Vec<_>>()
                .join("\n");
            let result = render_b1_fika_config(
                Some(input.as_bytes()),
                25565,
                Some("127.0.0.1"),
                false,
                Some("2.4.6".into()),
            );
            assert!(result.is_err(), "missing requested {missing} was accepted");
            assert!(result.unwrap_err().to_string().contains(missing));
        }
    }

    #[test]
    fn b1_readiness_render_allows_absent_unrequested_keys() {
        assert!(render_b1_fika_config(
            Some(b"UDP Port = 1\nUse UPnP = true\n"),
            25565,
            None,
            false,
            None
        )
        .is_ok());
    }

    #[test]
    fn b1_readiness_render_rejects_ambiguous_input() {
        for key in ["UDP Port", "Use UPnP", "Force IP", "Last Version"] {
            let input = format!("UDP Port = 1\nUse UPnP = true\nForce IP = \nLast Version = old\n{key} = duplicate\n");
            assert!(
                render_b1_fika_config(Some(input.as_bytes()), 25565, None, false, None).is_err()
            );
        }
        assert!(render_b1_fika_config(Some(b"\xff"), 25565, None, false, None).is_err());
        assert!(render_b1_fika_config(
            Some(b"UDP Port = 1\nUse UPnP = true\nForce IP = \n"),
            25565,
            Some("bad\nvalue"),
            false,
            None
        )
        .is_err());
    }

    #[test]
    fn b1_boot_render_preserves_unknown_fika_settings() {
        let input = b"[Network]\r\n# operator comment\r\nForce IP = \r\nUDP Port = 25565\r\nUse UPnP = false\r\n[Hidden]\r\nLast Version = old\r\n[Unknown]\r\nKeep = yes\r\n";
        let output = render_b1_fika_config(
            Some(input),
            25567,
            Some("192.0.2.4"),
            true,
            Some("1.2.3".into()),
        )
        .unwrap();
        let rendered = String::from_utf8(output).unwrap();
        assert!(rendered.contains("UDP Port = 25567"));
        assert!(rendered.contains("Force IP = 192.0.2.4"));
        assert!(rendered.contains("Use UPnP = true"));
        assert!(rendered.contains("Last Version = 1.2.3"));
        assert!(rendered.contains("# operator comment\r\n"));
        assert!(rendered.contains("Keep = yes\r\n"));
        assert!(rendered.contains("Use UPnP = true\r\n"));
        assert!(!rendered.contains("UDP Port = 25565"));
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
    fn owned_materializations_overlay_setup_preserves_shared_affinity() {
        // Break caught: ordinary overlay setup changes the shared installation's Game.ini.
        let tmp = tempfile::tempdir().unwrap();
        let dirs = crate::dirs::QumaDirs::from_root(tmp.path().to_owned());
        let shared = dirs.headless_base.join("SPT/user/sptSettings/Game.ini");
        std::fs::create_dir_all(shared.parent().unwrap()).unwrap();
        let original =
            br#"{"SetAffinityToLogicalCores":false,"FieldOfView":61,"Nested":{"keep":7}}"#;
        std::fs::write(&shared, original).unwrap();
        setup_client_overlay(&dirs.headless_base, &dirs.headless_overlay(1), 1, true).unwrap();
        assert_eq!(
            std::fs::read(shared).unwrap(),
            original,
            "overlay setup wrote affinity through shared base"
        );
    }

    #[test]
    fn owned_materializations_private_affinity_maps_both_booleans_and_preserves_sentinels() {
        // Break caught: private JSON writes invert the requested flag or alter other clients/base/settings.
        // Existing helper API accepts a root. Point it at a real private upper;
        // guarded convergence-root routing remains a separate deferred acceptance case.
        for (requested, initial) in [(true, false), (false, true)] {
            let tmp = tempfile::tempdir().unwrap();
            let dirs = crate::dirs::QumaDirs::from_root(tmp.path().to_owned());
            let upper = dirs.headless_upper(1);
            let game = upper.join("SPT/user/sptSettings/Game.ini");
            std::fs::create_dir_all(game.parent().unwrap()).unwrap();
            std::fs::write(&game, format!(r#"{{"SetAffinityToLogicalCores":{initial},"FieldOfView":61,"Nested":{{"keep":7}}}}"#)).unwrap();
            let sentinels = [
                (
                    dirs.headless_base.join("SPT/user/sptSettings/Game.ini"),
                    b"shared base bytes".as_slice(),
                ),
                (
                    dirs.headless_upper(2).join("SPT/user/sptSettings/Game.ini"),
                    b"second client bytes".as_slice(),
                ),
                (
                    upper.join("BepInEx/config/personal.cfg"),
                    b"private config".as_slice(),
                ),
                (
                    upper.join("user/profiles/profile.json"),
                    b"private profile".as_slice(),
                ),
                (
                    dirs.headless_wine_prefix(1).join("user.reg"),
                    b"private Wine".as_slice(),
                ),
            ];
            for (path, bytes) in &sentinels {
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(path, bytes).unwrap();
            }
            write_game_ini_affinity(&upper, requested).unwrap();
            let value: serde_json::Value =
                serde_json::from_slice(&std::fs::read(game).unwrap()).unwrap();
            assert_eq!(value["SetAffinityToLogicalCores"], requested);
            assert_eq!(value["FieldOfView"], 61);
            assert_eq!(value["Nested"], serde_json::json!({"keep":7}));
            for (path, bytes) in sentinels {
                assert_eq!(std::fs::read(path).unwrap(), bytes);
            }
        }
    }

    #[test]
    fn owned_materializations_private_affinity_unchanged_keeps_exact_file() {
        // Break caught: an unchanged setting is unnecessarily rewritten/reformatted.
        use std::os::unix::fs::MetadataExt;
        let tmp = tempfile::tempdir().unwrap();
        let game = tmp.path().join("SPT/user/sptSettings/Game.ini");
        std::fs::create_dir_all(game.parent().unwrap()).unwrap();
        let original = b"{\"SetAffinityToLogicalCores\":true, \"FieldOfView\":61}\n";
        std::fs::write(&game, original).unwrap();
        let before = std::fs::metadata(&game).unwrap();
        write_game_ini_affinity(tmp.path(), true).unwrap();
        let after = std::fs::metadata(&game).unwrap();
        assert_eq!(
            std::fs::read(game).unwrap(),
            original,
            "unchanged private setting rewritten"
        );
        assert_eq!(
            (
                after.dev(),
                after.ino(),
                after.mtime(),
                after.mtime_nsec(),
                after.ctime(),
                after.ctime_nsec()
            ),
            (
                before.dev(),
                before.ino(),
                before.mtime(),
                before.mtime_nsec(),
                before.ctime(),
                before.ctime_nsec()
            )
        );
    }

    #[test]
    fn owned_materializations_private_affinity_malformed_refuses_without_writes() {
        // Break caught: malformed operator JSON is replaced with generated defaults.
        let tmp = tempfile::tempdir().unwrap();
        let game = tmp.path().join("SPT/user/sptSettings/Game.ini");
        std::fs::create_dir_all(game.parent().unwrap()).unwrap();
        let original = b"{operator malformed JSON";
        std::fs::write(&game, original).unwrap();
        assert!(write_game_ini_affinity(tmp.path(), true).is_err());
        assert_eq!(std::fs::read(game).unwrap(), original);
    }

    #[test]
    fn owned_materializations_private_affinity_missing_or_masked_stays_absent() {
        // Break caught: private affinity seeds a missing/masked settings file.
        for masked in [false, true] {
            let tmp = tempfile::tempdir().unwrap();
            let parent = tmp.path().join("SPT/user/sptSettings");
            std::fs::create_dir_all(&parent).unwrap();
            if masked {
                std::fs::write(parent.join(".wh.Game.ini"), b"").unwrap();
            }
            write_game_ini_affinity(tmp.path(), true).unwrap();
            assert!(!parent.join("Game.ini").exists());
            if masked {
                assert_eq!(std::fs::read(parent.join(".wh.Game.ini")).unwrap(), b"");
            }
            assert_eq!(
                std::fs::read_dir(parent).unwrap().count(),
                usize::from(masked)
            );
        }
    }

    #[test]
    fn owned_materializations_private_affinity_alias_refuses_shared_write() {
        // Break caught: the private settings helper follows a symlink into shared base.
        let tmp = tempfile::tempdir().unwrap();
        let dirs = crate::dirs::QumaDirs::from_root(tmp.path().to_owned());
        let shared = dirs.headless_base.join("SPT/user/sptSettings/Game.ini");
        let private = dirs.headless_upper(1).join("SPT/user/sptSettings/Game.ini");
        std::fs::create_dir_all(shared.parent().unwrap()).unwrap();
        std::fs::create_dir_all(private.parent().unwrap()).unwrap();
        let original = br#"{"SetAffinityToLogicalCores":false,"FieldOfView":61}"#;
        std::fs::write(&shared, original).unwrap();
        std::os::unix::fs::symlink(&shared, &private).unwrap();
        let result = write_game_ini_affinity(&dirs.headless_upper(1), true);
        assert!(
            result.is_err(),
            "private affinity followed a shared settings alias"
        );
        assert_eq!(std::fs::read(&shared).unwrap(), original);
        assert_eq!(std::fs::read_link(private).unwrap(), shared);
    }

    #[test]
    fn owned_materializations_fresh_seed_applies_configured_value() {
        // Break caught: absent private settings silently inherit the base affinity.
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().join("base");
        let upper = tmp.path().join("upper");
        let relative = "SPT/user/sptSettings/Game.ini";
        let shared = base.join(relative);
        let private = upper.join(relative);
        std::fs::create_dir_all(shared.parent().unwrap()).unwrap();
        std::fs::create_dir_all(&upper).unwrap();
        let original =
            b"{\"SetAffinityToLogicalCores\":false,\"FieldOfView\":61,\"Nested\":{\"keep\":7}}\n";
        std::fs::write(&shared, original).unwrap();

        apply_private_affinity(&base, &upper, true).unwrap();

        assert!(private.is_file(), "effective base settings were not seeded");
        let value: serde_json::Value =
            serde_json::from_slice(&std::fs::read(private).unwrap()).unwrap();
        assert_eq!(value["SetAffinityToLogicalCores"], true);
        assert_eq!(value["FieldOfView"], 61);
        assert_eq!(value["Nested"], serde_json::json!({"keep":7}));
        assert_eq!(std::fs::read(shared).unwrap(), original);
    }

    #[test]
    fn owned_materializations_fresh_seed_masked_stays_absent() {
        // Break caught: base seeding resurrects an explicitly masked setting.
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().join("base");
        let upper = tmp.path().join("upper");
        let relative = "SPT/user/sptSettings/Game.ini";
        let shared = base.join(relative);
        let private = upper.join(relative);
        std::fs::create_dir_all(shared.parent().unwrap()).unwrap();
        std::fs::create_dir_all(private.parent().unwrap()).unwrap();
        let original = b"{\"SetAffinityToLogicalCores\":false}\n";
        std::fs::write(&shared, original).unwrap();
        let mask = private.with_file_name(".wh.Game.ini");
        std::fs::write(&mask, b"operator mask").unwrap();

        apply_private_affinity(&base, &upper, true).unwrap();

        assert!(!private.exists());
        assert_eq!(std::fs::read(mask).unwrap(), b"operator mask");
        assert_eq!(std::fs::read(shared).unwrap(), original);
    }

    #[test]
    fn owned_materializations_fresh_seed_absent_base_stays_absent() {
        // Break caught: seeding synthesizes settings when neither layer has them.
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().join("base");
        let upper = tmp.path().join("upper");
        std::fs::create_dir_all(&base).unwrap();
        std::fs::create_dir_all(&upper).unwrap();

        apply_private_affinity(&base, &upper, true).unwrap();

        assert!(!upper.join("SPT/user/sptSettings/Game.ini").exists());
        assert!(!base.join("SPT/user/sptSettings/Game.ini").exists());
    }

    #[test]
    fn owned_materializations_fresh_seed_private_existing_delegates() {
        // Break caught: effective-settings seeding overwrites an equal private file.
        use std::os::unix::fs::MetadataExt;
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().join("base");
        let upper = tmp.path().join("upper");
        let relative = "SPT/user/sptSettings/Game.ini";
        let shared = base.join(relative);
        let private = upper.join(relative);
        std::fs::create_dir_all(shared.parent().unwrap()).unwrap();
        std::fs::create_dir_all(private.parent().unwrap()).unwrap();
        std::fs::write(&shared, b"{malformed unused base").unwrap();
        let original = b"{\"SetAffinityToLogicalCores\":true, \"FieldOfView\":61}\n";
        std::fs::write(&private, original).unwrap();
        let before = std::fs::metadata(&private).unwrap();

        apply_private_affinity(&base, &upper, true).unwrap();

        let after = std::fs::metadata(&private).unwrap();
        assert_eq!(std::fs::read(private).unwrap(), original);
        assert_eq!(after.ino(), before.ino());
        assert_eq!(after.modified().unwrap(), before.modified().unwrap());
        assert_eq!(std::fs::read(shared).unwrap(), b"{malformed unused base");
    }

    #[test]
    fn owned_materializations_fresh_seed_malformed_base_refuses() {
        // Break caught: absent private settings bypass malformed effective JSON.
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().join("base");
        let upper = tmp.path().join("upper");
        let relative = "SPT/user/sptSettings/Game.ini";
        let shared = base.join(relative);
        let private = upper.join(relative);
        std::fs::create_dir_all(shared.parent().unwrap()).unwrap();
        std::fs::create_dir_all(&upper).unwrap();
        let original = b"{operator malformed JSON";
        std::fs::write(&shared, original).unwrap();

        assert!(apply_private_affinity(&base, &upper, true).is_err());

        assert_eq!(std::fs::read(shared).unwrap(), original);
        // Seeding precedes parsing: a refused private copy may retain exact base bytes.
        if private.exists() {
            assert_eq!(std::fs::read(private).unwrap(), original);
        }
    }

    #[test]
    fn owned_materializations_fresh_seed_equal_base_keeps_exact_bytes() {
        // Break caught: equal inherited settings are reformatted during copy-up.
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().join("base");
        let upper = tmp.path().join("upper");
        let relative = "SPT/user/sptSettings/Game.ini";
        let shared = base.join(relative);
        let private = upper.join(relative);
        std::fs::create_dir_all(shared.parent().unwrap()).unwrap();
        std::fs::create_dir_all(&upper).unwrap();
        let original = b"{ \"SetAffinityToLogicalCores\" : true, \"FieldOfView\" : 61 }\r\n";
        std::fs::write(&shared, original).unwrap();

        apply_private_affinity(&base, &upper, true).unwrap();

        assert_eq!(std::fs::read(private).unwrap(), original);
        assert_eq!(std::fs::read(shared).unwrap(), original);
    }

    #[test]
    fn write_game_ini_affinity_patches_setting() {
        let tmp = tempfile::tempdir().unwrap();
        let settings_dir = tmp.path().join("SPT/user/sptSettings");
        std::fs::create_dir_all(&settings_dir).unwrap();
        let ini_path = settings_dir.join("Game.ini");
        std::fs::write(
            &ini_path,
            r#"{"SetAffinityToLogicalCores": true, "FieldOfView": 50}"#,
        )
        .unwrap();

        write_game_ini_affinity(tmp.path(), false).unwrap();

        let result: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&ini_path).unwrap()).unwrap();
        assert_eq!(result["SetAffinityToLogicalCores"], false);
        assert_eq!(result["FieldOfView"], 50);
    }

    #[test]
    fn write_game_ini_affinity_missing_file_is_ok() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(write_game_ini_affinity(tmp.path(), true).is_ok());
    }
}
