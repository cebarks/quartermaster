//! Fika.Headless releases are staged outside server storage, registered by CAS,
//! and applied only at an authorized, stopped/unmounted SPT remount boundary.
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Component, Path, PathBuf},
};

use super::*;
use crate::{
    db::Database,
    forge::client::ForgeClient,
    headless::publication::{SourceState, Stamp},
    server_transition::PreparedUpdate,
};

const RELEASE_API: &str = "https://api.github.com/repos/project-fika/Fika-Headless/releases/latest";
const RELEASE_ROOT: &str = "fika/releases";
const DESTINATION: &str = "BepInEx/plugins/Fika";
const ACTIVE_MARKER: &str = ".fika-headless-version";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct ReleaseReceipt {
    schema: u32,
    tag: String,
    asset_name: String,
    asset_sha256: String,
    files: Vec<ReleaseFile>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct ReleaseFile {
    path: String,
    sha256: String,
    size: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ActivationIntent {
    schema: u32,
    write_id: String,
    predecessor: Stamp,
    previous_candidate_id: Option<String>,
    previous_files: BTreeMap<String, String>,
    target_before: BTreeMap<String, Option<String>>,
    phase: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct LatestCandidate {
    schema: u32,
    write_id: String,
}

#[derive(Debug, Deserialize)]
struct GithubRelease {
    tag_name: String,
    assets: Vec<GithubAsset>,
}

#[derive(Debug, Deserialize)]
struct GithubAsset {
    name: String,
    browser_download_url: String,
}

/// Fetch and seal an immutable candidate without changing active server bytes.
/// Discovery is optional for an SPT-only start. Activation still validates
/// pending and active evidence under the prepared transition before remount.
pub(crate) async fn discover_for_start(dirs: &QumaDirs, forge: &ForgeClient) {
    if let Err(error) = discover(dirs, forge).await {
        tracing::warn!(err = %error, "Fika update discovery unavailable; checking local release state");
    }
}

#[cfg(test)]
fn synthetic_discovery_fixture(dirs: &QumaDirs) -> Result<Option<GithubRelease>> {
    let Some(release) = read_json(&policy(dirs).join("test-release-discovery.json"))? else {
        return Ok(None);
    };
    anyhow::ensure!(
        dirs.root.starts_with(std::env::temp_dir()) && dirs.root != std::env::temp_dir(),
        "release discovery fixture requires a temporary installation"
    );
    let view = read_view(dirs, 1)?.context("discovery fixture has no preserved B1 prefix")?;
    let mounted = view
        .mount
        .as_ref()
        .context("discovery fixture prefix is not mounted")?;
    anyhow::ensure!(
        mounted.argv.is_empty(),
        "discovery fixture requires a synthetic mount"
    );
    mount::verify(dirs, &dirs.headless_base, &view, mounted)?;
    Ok(Some(release))
}

pub(crate) async fn discover(dirs: &QumaDirs, forge: &ForgeClient) -> Result<()> {
    // Replace only metadata transport for an explicitly opted-in synthetic fixture.
    // Candidate validation and all local release/generation verification stay real.
    #[cfg(test)]
    let release: GithubRelease = match synthetic_discovery_fixture(dirs)? {
        Some(release) => release,
        None => forge.get_external_json(RELEASE_API).await?,
    };
    #[cfg(not(test))]
    let release: GithubRelease = forge.get_external_json(RELEASE_API).await?;
    validate_tag(&release.tag_name)?;
    let mut assets = release
        .assets
        .iter()
        .filter(|asset| asset.name.ends_with(".zip"));
    let asset = assets
        .next()
        .context("Fika.Headless release has no ZIP asset")?;
    anyhow::ensure!(
        assets.next().is_none(),
        "Fika.Headless release has ambiguous ZIP assets"
    );
    anyhow::ensure!(
        asset.browser_download_url.starts_with("https://"),
        "Fika release asset must use HTTPS"
    );

    let root = policy(dirs).join(RELEASE_ROOT);
    ensure_private_dir(&root)?;
    let staging = tempfile::tempdir_in(&root)?;
    let archive = staging.path().join("release.zip");
    forge
        .download_file(&asset.browser_download_url, &archive)
        .await?;
    let asset_sha256 = hash_file(&archive)?;
    let extracted = staging.path().join("extracted");
    std::fs::create_dir(&extracted)?;
    crate::spt::mods::extract_mod(&archive, &extracted)
        .context("failed to extract Fika.Headless candidate")?;
    let files = inventory(&extracted)?;
    validate_manifest(&files)?;
    anyhow::ensure!(
        files
            .iter()
            .any(|file| file.path.ends_with("Fika.Headless.dll")),
        "Fika.Headless release has no plugin DLL"
    );
    let receipt = ReleaseReceipt {
        schema: 1,
        tag: release.tag_name,
        asset_name: asset.name.clone(),
        asset_sha256,
        files,
    };
    let id = candidate_id(&receipt);
    let final_dir = root.join(&id);
    if final_dir.exists() {
        verify_candidate(&final_dir, &receipt)?;
        write_json(
            &root.join("latest.json"),
            &LatestCandidate {
                schema: 1,
                write_id: id,
            },
        )?;
        return Ok(());
    }
    let candidate = staging.path().join("candidate");
    std::fs::create_dir(&candidate)?;
    copy_manifest(&extracted, &candidate, &receipt.files)?;
    write_json_sync(&candidate.join("receipt.json"), &receipt)?;
    sync_tree(&candidate)?;
    std::fs::rename(&candidate, &final_dir).context("promote staged Fika candidate")?;
    sync_dir(&root)?;
    write_json(
        &root.join("latest.json"),
        &LatestCandidate {
            schema: 1,
            write_id: id,
        },
    )?;
    Ok(())
}

/// Register a staged candidate against the exact source stamp observed before
/// staging. An intervening writer or candidate wins via compare-and-swap.
pub(crate) fn register_candidate(
    db: &Database,
    before: &SourceState,
    write_id: &str,
) -> Result<()> {
    validate_id(write_id)?;
    if before.activated_fika_id.as_deref() == Some(write_id)
        || before.pending_fika_id.as_deref() == Some(write_id)
    {
        return Ok(());
    }
    anyhow::ensure!(
        db.register_pending_fika(&before.stamp, before.pending_fika_id.as_deref(), write_id)?,
        "Fika candidate predecessor changed; restage against current publication"
    );
    Ok(())
}

/// Activate the registered candidate after stopped inspection and server
/// unmount, before the caller remounts or starts SPT. The caller retains `ready`
/// through the following start so no competing source writer can interleave.
pub(crate) fn activate_release(
    dirs: &QumaDirs,
    db: &Database,
    ready: &PreparedUpdate,
) -> Result<Option<Stamp>> {
    let mut state = db.headless_publication()?;
    if state.pending_fika_id.is_none() {
        if let Some(write_id) = staged_candidate(dirs)? {
            if state.activated_fika_id.as_deref() != Some(write_id.as_str()) {
                register_candidate(db, &state, &write_id)?;
                state = db.headless_publication()?;
            }
        }
    }
    let Some(plan) = prepare_activation(dirs, &state, ready)? else {
        return Ok(None);
    };
    let result = db.seal_fika_activation(&plan.predecessor, &plan.write_id)?;
    if result.is_none() {
        anyhow::ensure!(
            db.headless_publication()?.activated_fika_id.as_deref() == Some(plan.write_id.as_str()),
            "Fika activation replay no longer matches sealed database state"
        );
    }
    finish_cleanup(dirs, &plan.write_id)?;
    Ok(result)
}

/// Shared-daemon variant: take short DB snapshots around unblocked filesystem
/// work so the database mutex is never held during activation I/O.
pub(crate) fn activate_release_shared(
    dirs: &QumaDirs,
    db: &parking_lot::Mutex<Database>,
    ready: &PreparedUpdate,
) -> Result<Option<Stamp>> {
    let mut state = db.lock().headless_publication()?;
    if state.pending_fika_id.is_none() {
        if let Some(write_id) = staged_candidate(dirs)? {
            if state.activated_fika_id.as_deref() != Some(write_id.as_str()) {
                register_candidate(&db.lock(), &state, &write_id)?;
                state = db.lock().headless_publication()?;
            }
        }
    }
    let Some(plan) = prepare_activation(dirs, &state, ready)? else {
        return Ok(None);
    };
    let result = db
        .lock()
        .seal_fika_activation(&plan.predecessor, &plan.write_id)?;
    if result.is_none() {
        anyhow::ensure!(
            db.lock()
                .headless_publication()?
                .activated_fika_id
                .as_deref()
                == Some(plan.write_id.as_str()),
            "Fika activation replay no longer matches sealed database state"
        );
    }
    finish_cleanup(dirs, &plan.write_id)?;
    Ok(result)
}

struct ActivationPlan {
    write_id: String,
    predecessor: Stamp,
}

fn prepare_activation(
    dirs: &QumaDirs,
    state: &SourceState,
    ready: &PreparedUpdate,
) -> Result<Option<ActivationPlan>> {
    let transition = ready.retained_transition();
    transition.validate(dirs)?;
    anyhow::ensure!(
        !dirs.spt_overlay().is_mounted()?,
        "Fika activation requires the stopped server runtime to be unmounted"
    );
    let Some(write_id) = state.pending_fika_id.clone() else {
        if let Some(active_id) = state.activated_fika_id.as_deref() {
            verify_active_release(dirs, active_id)?;
            finish_cleanup(dirs, active_id)?;
        }
        return Ok(None);
    };
    validate_id(&write_id)?;
    let candidate = release_root(dirs).join(&write_id);
    let receipt = read_receipt(&candidate)?;
    anyhow::ensure!(
        candidate_id(&receipt) == write_id,
        "Fika candidate ID does not match receipt"
    );
    verify_candidate(&candidate, &receipt)?;

    let intent_path = candidate.join("activation.json");
    let intent = match read_json::<ActivationIntent>(&intent_path)? {
        Some(intent) => {
            anyhow::ensure!(
                intent.schema == 1 && intent.write_id == write_id && intent.phase == "prepared",
                "Fika activation intent does not match pending candidate"
            );
            anyhow::ensure!(
                intent.predecessor == state.stamp,
                "Fika activation source stamp changed; preserve intent for review"
            );
            anyhow::ensure!(
                intent.previous_candidate_id == state.activated_fika_id,
                "previous Fika candidate changed before activation"
            );
            intent
        }
        None => {
            let previous_id = state.activated_fika_id.clone();
            let previous_files = match previous_id.as_deref() {
                Some(id) => read_receipt(&release_root(dirs).join(id))?
                    .files
                    .into_iter()
                    .map(|file| (file.path, file.sha256))
                    .collect(),
                None => BTreeMap::new(),
            };
            let intent = ActivationIntent {
                schema: 1,
                write_id: write_id.clone(),
                predecessor: state.stamp.clone(),
                previous_candidate_id: previous_id,
                target_before: capture_preconditions(dirs, &receipt, &previous_files)?,
                previous_files,
                phase: "prepared".into(),
            };
            write_json(&intent_path, &intent)?;
            intent
        }
    };

    apply_candidate(dirs, &candidate, &receipt, &intent)?;
    write_active_marker(dirs, &write_id)?;
    transition.validate(dirs)?;
    Ok(Some(ActivationPlan {
        write_id,
        predecessor: intent.predecessor,
    }))
}

fn apply_candidate(
    dirs: &QumaDirs,
    candidate: &Path,
    receipt: &ReleaseReceipt,
    intent: &ActivationIntent,
) -> Result<()> {
    let mod_root = dirs.mod_overlay();
    let backup_root = candidate.join("previous");
    ensure_private_dir(&mod_root)?;
    let new_files = receipt
        .files
        .iter()
        .map(|file| file.path.as_str())
        .collect::<BTreeSet<_>>();
    let mut targets = BTreeMap::new();
    for file in &receipt.files {
        let target = destination_path(&mod_root, &file.path)?;
        let before_hash = intent.target_before.get(&file.path).ok_or_else(|| {
            anyhow::anyhow!("Fika activation intent lacks destination precondition")
        })?;
        let prior_hash = intent.previous_files.get(&file.path).map(String::as_str);
        preflight_file(
            &target,
            file,
            before_hash.as_deref(),
            prior_hash,
            &backup_root_for(candidate, &file.path),
        )?;
        targets.insert(file.path.clone(), target);
    }
    for (old_path, old_hash) in &intent.previous_files {
        if new_files.contains(old_path.as_str()) {
            continue;
        }
        let target = destination_path(&mod_root, old_path)?;
        if target.exists() {
            anyhow::ensure!(
                hash_file(&target)? == *old_hash,
                "owned Fika destination changed; refusing retirement"
            );
        }
    }

    ensure_private_dir(&backup_root)?;
    for (relative, target) in &targets {
        let file = receipt
            .files
            .iter()
            .find(|file| file.path == *relative)
            .expect("receipt target exists");
        let source = candidate.join(relative);
        if target.exists() && hash_file(target)? == file.sha256 {
            continue;
        }
        let old_hash = intent.previous_files.get(relative);
        if target.exists() {
            if let Some(expected) = old_hash {
                backup_exact(target, &backup_root.join(relative), expected)?;
            }
        }
        atomic_install(&source, target, &file.sha256)?;
    }
    for (old_path, old_hash) in &intent.previous_files {
        if new_files.contains(old_path.as_str()) {
            continue;
        }
        let target = destination_path(&mod_root, old_path)?;
        if !target.exists() {
            continue;
        }
        let backup = backup_root.join(old_path);
        backup_exact(&target, &backup, old_hash)?;
        std::fs::remove_file(&target)?;
        sync_dir(target.parent().context("Fika destination parent missing")?)?;
    }
    for file in &receipt.files {
        let target = targets.get(&file.path).expect("preflighted Fika path");
        anyhow::ensure!(
            hash_file(target)? == file.sha256,
            "installed Fika payload failed verification"
        );
    }
    Ok(())
}

fn preflight_file(
    target: &Path,
    file: &ReleaseFile,
    before_hash: Option<&str>,
    prior_hash: Option<&str>,
    backup: &Path,
) -> Result<()> {
    match std::fs::symlink_metadata(target) {
        Ok(metadata) => {
            anyhow::ensure!(
                metadata.is_file() && metadata.nlink() == 1,
                "Fika destination is not a private regular file"
            );
            let actual = hash_file(target)?;
            anyhow::ensure!(
                Some(actual.as_str()) == before_hash
                    || (actual == file.sha256
                        && (before_hash.is_none()
                            || prior_hash == Some(actual.as_str())
                            || backup_matches(backup, before_hash))),
                "Fika destination collides with unowned or edited content"
            );
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            anyhow::ensure!(
                before_hash.is_none() || backup_matches(backup, before_hash),
                "previously-owned Fika destination disappeared before activation"
            );
        }
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

fn capture_preconditions(
    dirs: &QumaDirs,
    receipt: &ReleaseReceipt,
    previous: &BTreeMap<String, String>,
) -> Result<BTreeMap<String, Option<String>>> {
    let mut before = BTreeMap::new();
    let root = dirs.mod_overlay();
    for file in &receipt.files {
        let target = destination_path(&root, &file.path)?;
        let prior = previous.get(&file.path);
        let hash = match std::fs::symlink_metadata(&target) {
            Ok(meta) => {
                anyhow::ensure!(
                    meta.is_file() && meta.nlink() == 1,
                    "Fika destination is not a private regular file"
                );
                let hash = hash_file(&target)?;
                anyhow::ensure!(
                    prior.is_some_and(|expected| expected == &hash),
                    "Fika destination collides with unowned or edited content"
                );
                Some(hash)
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                anyhow::ensure!(
                    prior.is_none(),
                    "previously-owned Fika destination disappeared before activation"
                );
                None
            }
            Err(error) => return Err(error.into()),
        };
        before.insert(file.path.clone(), hash);
    }
    Ok(before)
}

fn backup_root_for(candidate: &Path, relative: &str) -> PathBuf {
    candidate.join("previous").join(relative)
}

fn backup_matches(path: &Path, expected: Option<&str>) -> bool {
    expected
        .is_some_and(|hash| path.is_file() && hash_file(path).is_ok_and(|actual| actual == hash))
}

fn backup_exact(target: &Path, backup: &Path, expected_hash: &str) -> Result<()> {
    if backup.exists() {
        anyhow::ensure!(
            hash_file(backup)? == expected_hash,
            "Fika recovery backup was modified"
        );
        return Ok(());
    }
    anyhow::ensure!(
        hash_file(target)? == expected_hash,
        "Fika destination changed before backup"
    );
    if let Some(parent) = backup.parent() {
        ensure_private_dir(parent)?;
    }
    std::fs::copy(target, backup)?;
    std::fs::File::open(backup)?.sync_all()?;
    sync_dir(backup.parent().context("missing release backup parent")?)
}

fn atomic_install(source: &Path, target: &Path, expected_hash: &str) -> Result<()> {
    if let Some(parent) = target.parent() {
        ensure_private_dir(parent)?;
    }
    let temp = target.with_file_name(format!(".quma-fika-{}.new", &expected_hash[..16]));
    if temp.exists() {
        anyhow::ensure!(
            hash_file(&temp)? == expected_hash,
            "Fika staged replacement was modified"
        );
    } else {
        std::fs::copy(source, &temp)?;
        std::fs::File::open(&temp)?.sync_all()?;
    }
    anyhow::ensure!(
        hash_file(&temp)? == expected_hash,
        "Fika staged replacement failed verification"
    );
    std::fs::rename(&temp, target)?;
    sync_dir(target.parent().context("missing release target parent")?)
}

fn write_active_marker(dirs: &QumaDirs, id: &str) -> Result<()> {
    let path = dirs.mod_overlay().join(ACTIVE_MARKER);
    let temp = dirs.mod_overlay().join(format!("{ACTIVE_MARKER}.{id}.tmp"));
    if path.exists() && std::fs::read_to_string(&path)?.trim() == id {
        return Ok(());
    }
    if temp.exists() {
        anyhow::ensure!(
            std::fs::read_to_string(&temp)?.trim() == id,
            "Fika marker stage conflicts"
        );
    } else {
        write_bytes_sync(&temp, id.as_bytes())?;
    }
    std::fs::rename(temp, path)?;
    sync_dir(&dirs.mod_overlay())
}

fn verify_active_release(dirs: &QumaDirs, id: &str) -> Result<()> {
    let candidate = release_root(dirs).join(id);
    let receipt = read_receipt(&candidate)?;
    anyhow::ensure!(
        candidate_id(&receipt) == id,
        "activated Fika receipt ID mismatch"
    );
    anyhow::ensure!(
        std::fs::read_to_string(dirs.mod_overlay().join(ACTIVE_MARKER))?.trim() == id,
        "activated Fika marker does not match publication state"
    );
    for file in receipt.files {
        let destination = destination_path(&dirs.mod_overlay(), &file.path)?;
        anyhow::ensure!(
            hash_file(&destination)? == file.sha256,
            "activated Fika payload changed"
        );
    }
    Ok(())
}

fn finish_cleanup(dirs: &QumaDirs, id: &str) -> Result<()> {
    let candidate = release_root(dirs).join(id);
    if candidate.exists() {
        let receipt = read_receipt(&candidate)?;
        verify_candidate(&candidate, &receipt)?;
        let backup = candidate.join("previous");
        if backup.exists() {
            std::fs::remove_dir_all(&backup)?;
            sync_dir(&candidate)?;
        }
    }
    Ok(())
}

fn destination_path(root: &Path, archive_path: &str) -> Result<PathBuf> {
    let relative = Path::new(archive_path);
    validate_relative(relative)?;
    anyhow::ensure!(
        relative.starts_with(DESTINATION),
        "Fika release has an unexpected destination"
    );
    anyhow::ensure!(
        relative != Path::new(DESTINATION),
        "Fika release destination is a directory"
    );
    Ok(root.join(relative))
}

fn validate_manifest(files: &[ReleaseFile]) -> Result<()> {
    anyhow::ensure!(!files.is_empty(), "Fika release is empty");
    let mut seen = BTreeSet::new();
    for file in files {
        let path = Path::new(&file.path);
        validate_relative(path)?;
        anyhow::ensure!(
            path.starts_with(DESTINATION),
            "Fika release contains an unexpected destination"
        );
        let key = file.path.to_ascii_lowercase();
        anyhow::ensure!(
            seen.insert(key),
            "Fika release contains aliased destinations"
        );
        anyhow::ensure!(
            file.sha256.len() == 64 && file.sha256.bytes().all(|b| b.is_ascii_hexdigit()),
            "invalid Fika file digest"
        );
    }
    Ok(())
}

fn inventory(root: &Path) -> Result<Vec<ReleaseFile>> {
    let mut files = Vec::new();
    visit_files(root, root, &mut files)?;
    files.sort_by(|a, b| a.path.cmp(&b.path));
    validate_manifest(&files)?;
    Ok(files)
}

fn visit_files(root: &Path, current: &Path, files: &mut Vec<ReleaseFile>) -> Result<()> {
    for entry in std::fs::read_dir(current)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        anyhow::ensure!(
            kind.is_dir() || kind.is_file(),
            "unsupported entry in Fika archive"
        );
        if kind.is_dir() {
            visit_files(root, &entry.path(), files)?;
        } else {
            let path = entry.path();
            let relative = path.strip_prefix(root)?;
            validate_relative(relative)?;
            files.push(ReleaseFile {
                path: relative.to_string_lossy().replace('\\', "/"),
                sha256: hash_file(&path)?,
                size: entry.metadata()?.len(),
            });
        }
    }
    Ok(())
}

fn verify_candidate(path: &Path, receipt: &ReleaseReceipt) -> Result<()> {
    anyhow::ensure!(receipt.schema == 1, "unsupported Fika release receipt");
    validate_manifest(&receipt.files)?;
    let mut actual = Vec::new();
    for file in &receipt.files {
        let member = path.join(&file.path);
        let meta = std::fs::symlink_metadata(&member)?;
        anyhow::ensure!(
            meta.is_file() && meta.nlink() == 1 && meta.len() == file.size,
            "Fika candidate member identity changed"
        );
        actual.push(ReleaseFile {
            path: file.path.clone(),
            sha256: hash_file(&member)?,
            size: meta.len(),
        });
    }
    anyhow::ensure!(
        actual == receipt.files,
        "Fika staged candidate content changed"
    );
    Ok(())
}

fn copy_manifest(source: &Path, destination: &Path, files: &[ReleaseFile]) -> Result<()> {
    for file in files {
        let from = source.join(&file.path);
        let to = destination.join(&file.path);
        if let Some(parent) = to.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::copy(from, to)?;
    }
    Ok(())
}

fn read_receipt(path: &Path) -> Result<ReleaseReceipt> {
    let receipt: ReleaseReceipt =
        serde_json::from_slice(&std::fs::read(path.join("receipt.json"))?)?;
    verify_candidate(path, &receipt)?;
    Ok(receipt)
}

fn release_root(dirs: &QumaDirs) -> PathBuf {
    policy(dirs).join(RELEASE_ROOT)
}

pub(super) fn update_staged(dirs: &QumaDirs) -> Result<bool> {
    use std::io::Read;
    let Some(latest) = read_json::<LatestCandidate>(&release_root(dirs).join("latest.json"))?
    else {
        return Ok(false);
    };
    validate_id(&latest.write_id)?;
    let marker = dirs.mod_overlay().join(ACTIVE_MARKER);
    if !marker.try_exists()? {
        return Ok(true);
    }
    let mut active = String::new();
    super::payload(&marker)?
        .take(128)
        .read_to_string(&mut active)?;
    Ok(active.trim() != latest.write_id)
}

fn staged_candidate(dirs: &QumaDirs) -> Result<Option<String>> {
    let Some(latest) = read_json::<LatestCandidate>(&release_root(dirs).join("latest.json"))?
    else {
        return Ok(None);
    };
    anyhow::ensure!(latest.schema == 1, "unsupported staged Fika pointer");
    validate_id(&latest.write_id)?;
    let candidate = release_root(dirs).join(&latest.write_id);
    let receipt = read_receipt(&candidate)?;
    anyhow::ensure!(
        candidate_id(&receipt) == latest.write_id,
        "staged Fika pointer does not match receipt"
    );
    Ok(Some(latest.write_id))
}

fn candidate_id(receipt: &ReleaseReceipt) -> String {
    hex_digest(&Sha256::digest(
        serde_json::to_vec(receipt).expect("serializable release receipt"),
    ))
}

fn validate_id(id: &str) -> Result<()> {
    anyhow::ensure!(
        !id.is_empty()
            && id.len() <= 128
            && id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')),
        "invalid Fika candidate ID"
    );
    Ok(())
}

fn validate_tag(tag: &str) -> Result<()> {
    anyhow::ensure!(
        !tag.is_empty()
            && tag.len() <= 128
            && tag
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._+-".contains(&b)),
        "invalid Fika release tag"
    );
    Ok(())
}

fn validate_relative(path: &Path) -> Result<()> {
    anyhow::ensure!(!path.as_os_str().is_empty(), "empty Fika archive path");
    anyhow::ensure!(
        path.components()
            .all(|part| matches!(part, Component::Normal(_))),
        "unsafe Fika archive path"
    );
    Ok(())
}

fn hash_file(path: &Path) -> Result<String> {
    let metadata = std::fs::symlink_metadata(path)?;
    anyhow::ensure!(
        metadata.is_file() && metadata.nlink() == 1,
        "Fika payload is not a singly-linked regular file"
    );
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    std::io::copy(&mut file, &mut hasher)?;
    Ok(hex_digest(&hasher.finalize()))
}

fn write_json_sync(path: &Path, value: &impl Serialize) -> Result<()> {
    write_bytes_sync(path, &serde_json::to_vec(value)?)
}

fn write_bytes_sync(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    Ok(())
}

fn sync_tree(root: &Path) -> Result<()> {
    for entry in std::fs::read_dir(root)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            sync_tree(&entry.path())?;
        } else {
            std::fs::File::open(entry.path())?.sync_all()?;
        }
    }
    sync_dir(root)
}

fn hex_digest(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        output.push(HEX[(byte >> 4) as usize] as char);
        output.push(HEX[(byte & 0x0f) as usize] as char);
    }
    output
}

fn sync_dir(path: &Path) -> Result<()> {
    std::fs::File::open(path)?.sync_all()?;
    Ok(())
}

fn ensure_private_dir(path: &Path) -> Result<()> {
    if path.as_os_str().is_empty() {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        ensure_private_dir(parent)?;
    }
    match std::fs::symlink_metadata(path) {
        Ok(meta) => anyhow::ensure!(
            meta.is_dir() && !meta.file_type().is_symlink(),
            "aliased Fika state directory"
        ),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            match std::fs::DirBuilder::new().mode(0o700).create(path) {
                Ok(()) => {
                    if let Some(parent) = path.parent() {
                        sync_dir(parent)?;
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => anyhow::ensure!(
                    std::fs::symlink_metadata(path)?.is_dir(),
                    "unexpected Fika state path"
                ),
                Err(error) => return Err(error.into()),
            }
        }
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

#[cfg(test)]
fn seal_activation(db: &Database, expected: &Stamp, id: &str) -> Result<Stamp> {
    match db.seal_fika_activation(expected, id)? {
        Some(stamp) => Ok(stamp),
        None => Ok(db.headless_publication()?.stamp),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::headless::publication::BootFence;

    #[test]
    fn b1_release_manifest_rejects_escaping_aliased_and_malformed_paths() {
        let good = ReleaseFile {
            path: "BepInEx/plugins/Fika/Fika.Headless.dll".into(),
            sha256: digest(b"x"),
            size: 1,
        };
        // Every one of these must be rejected before any staging copy runs.
        for path in [
            "../escape",
            "BepInEx/plugins/Fika/../../shadow.dll",
            "/etc/passwd",
            "BepInEx/plugins/Other/Other.dll",
        ] {
            let mut file = good.clone();
            file.path = path.into();
            assert!(
                validate_manifest(&[file]).is_err(),
                "{path} must not be an acceptable release path"
            );
        }
        // Case-aliased duplicates would shadow each other once extracted.
        let mut alias = good.clone();
        alias.path = "bepinex/plugins/fika/fika.headless.dll".into();
        assert!(validate_manifest(&[good.clone(), alias]).is_err());
        assert!(validate_manifest(&[]).is_err());
        let mut malformed_digest = good.clone();
        malformed_digest.sha256 = "deadbeef".into();
        assert!(validate_manifest(&[malformed_digest]).is_err());
        assert!(validate_manifest(&[good]).is_ok());
    }

    #[test]
    fn b1_destination_path_stays_under_the_fika_directory() {
        let root = Path::new("/root");
        assert_eq!(
            destination_path(root, "BepInEx/plugins/Fika/Fika.Headless.dll").unwrap(),
            root.join("BepInEx/plugins/Fika/Fika.Headless.dll")
        );
        assert!(destination_path(root, "BepInEx/plugins/Fika").is_err());
        assert!(destination_path(root, "BepInEx/plugins/Fika/../../x").is_err());
        assert!(destination_path(root, "BepInEx/plugins/Other/x.dll").is_err());
    }

    #[test]
    fn b1_release_tag_rejects_shell_and_overlong_values() {
        assert!(validate_tag("v1.2.3_build+4").is_ok());
        assert!(validate_tag("").is_err());
        assert!(validate_tag("bad/tag").is_err());
        assert!(validate_tag("bad tag;rm").is_err());
        assert!(validate_tag(&"x".repeat(129)).is_err());
    }

    #[test]
    fn b1_preflight_refuses_symlinked_destination_without_writing_through() {
        let tmp = tempfile::tempdir().unwrap();
        let outside = tmp.path().join("outside");
        std::fs::write(&outside, b"victim").unwrap();
        let target = tmp.path().join("Fika.Headless.dll");
        std::os::unix::fs::symlink(&outside, &target).unwrap();
        let file = ReleaseFile {
            path: "BepInEx/plugins/Fika/Fika.Headless.dll".into(),
            sha256: digest(b"new"),
            size: 3,
        };
        let error = preflight_file(&target, &file, None, None, &tmp.path().join("backup"))
            .err()
            .expect("a symlinked destination must be refused");
        assert!(
            error.to_string().contains("not a private regular file"),
            "{error}"
        );
        assert_eq!(
            std::fs::read(&outside).unwrap(),
            b"victim",
            "refusal must not write through the link"
        );
    }

    #[test]
    fn b1_fika_authorized_remount_installs_once_and_verifies_replay() {
        let tmp = tempfile::tempdir().unwrap();
        let dirs = QumaDirs::from_root(tmp.path().to_owned());
        let db = Database::open_in_memory().unwrap();
        let ready = crate::server_transition::test_prepared(&dirs);
        let name = "BepInEx/plugins/Fika/Fika.Headless.dll";
        for (tag, contents) in [("v1", b"one"), ("v2", b"two")] {
            let receipt = ReleaseReceipt {
                schema: 1,
                tag: tag.into(),
                asset_name: "release.zip".into(),
                asset_sha256: digest(contents),
                files: vec![ReleaseFile {
                    path: name.into(),
                    sha256: digest(contents),
                    size: 3,
                }],
            };
            let id = candidate_id(&receipt);
            let candidate = release_root(&dirs).join(&id);
            ensure_private_dir(candidate.join(name).parent().unwrap()).unwrap();
            std::fs::write(candidate.join(name), contents).unwrap();
            write_json(&candidate.join("receipt.json"), &receipt).unwrap();
            write_json(
                &release_root(&dirs).join("latest.json"),
                &LatestCandidate {
                    schema: 1,
                    write_id: id.clone(),
                },
            )
            .unwrap();
            let status =
                || serde_json::to_value(super::super::status::SyncStatus::read(&dirs, 1)).unwrap();
            assert_eq!(status()["fika_update_staged"], true);
            let before = db.headless_publication().unwrap().stamp;
            let sealed = activate_release(&dirs, &db, &ready).unwrap().unwrap();
            assert_eq!(status()["fika_update_staged"], false);
            assert_eq!(sealed.revision, before.revision + 1);
            assert_eq!(
                std::fs::read(dirs.mod_overlay().join(name)).unwrap(),
                contents
            );
            assert!(activate_release(&dirs, &db, &ready).unwrap().is_none());
            assert_eq!(db.headless_publication().unwrap().stamp, sealed);
        }
    }

    #[test]
    fn b1_fika_staged_while_running_does_not_advance_publication() {
        let db = Database::open_in_memory().unwrap();
        let before = db.headless_publication().unwrap();
        register_candidate(&db, &before, "candidate-a").unwrap();
        let after = db.headless_publication().unwrap();
        assert_eq!(after.stamp, before.stamp);
        assert_eq!(after.active, before.active);
        assert_eq!(after.pending_fika_id.as_deref(), Some("candidate-a"));
        assert_eq!(after.activated_fika_id, before.activated_fika_id);
    }

    #[test]
    fn b1_fika_candidate_race_and_replay_are_conditional() {
        let db = Database::open_in_memory().unwrap();
        let before = db.headless_publication().unwrap();
        register_candidate(&db, &before, "candidate-a").unwrap();
        assert!(register_candidate(&db, &before, "candidate-b").is_err());
        assert_eq!(
            db.headless_publication()
                .unwrap()
                .pending_fika_id
                .as_deref(),
            Some("candidate-a")
        );
    }

    #[test]
    fn b1_fika_first_start_seals_activation_and_replay_is_noop() {
        let db = Database::open_in_memory().unwrap();
        let before = db.headless_publication().unwrap();
        register_candidate(&db, &before, "candidate-a").unwrap();
        let stamp = seal_activation(&db, &before.stamp, "candidate-a").unwrap();
        let sealed = db.headless_publication().unwrap();
        assert_eq!(stamp.revision, before.stamp.revision + 1);
        assert_eq!(sealed.activated_fika_id.as_deref(), Some("candidate-a"));
        assert!(sealed.pending_fika_id.is_none());
        assert_eq!(sealed.fence, Some(BootFence::Stopped));
        assert_eq!(seal_activation(&db, &stamp, "candidate-a").unwrap(), stamp);
        assert_eq!(db.headless_publication().unwrap(), sealed);
    }

    #[test]
    fn b1_fika_destructive_preflight_rejects_unowned_collision() {
        let temp = tempfile::tempdir().unwrap();
        let dirs = QumaDirs::from_root(temp.path().to_path_buf());
        let destination = dirs
            .mod_overlay()
            .join(format!("{DESTINATION}/Fika.Headless.dll"));
        std::fs::create_dir_all(destination.parent().unwrap()).unwrap();
        std::fs::write(&destination, b"operator file").unwrap();
        let file = ReleaseFile {
            path: format!("{DESTINATION}/Fika.Headless.dll"),
            sha256: digest(b"release"),
            size: 7,
        };
        assert!(
            preflight_file(&destination, &file, None, None, &temp.path().join("backup")).is_err()
        );
        let same_bytes = ReleaseFile {
            sha256: digest(b"operator file"),
            size: 13,
            ..file
        };
        assert!(capture_preconditions(
            &dirs,
            &ReleaseReceipt {
                schema: 1,
                tag: "v1".into(),
                asset_name: "release.zip".into(),
                asset_sha256: digest(b"archive"),
                files: vec![same_bytes],
            },
            &BTreeMap::new()
        )
        .is_err());
        assert_eq!(std::fs::read(destination).unwrap(), b"operator file");
    }

    #[test]
    fn b1_fika_replay_finishes_exact_file_set_without_replacing_foreign_bytes() {
        let temp = tempfile::tempdir().unwrap();
        let dirs = QumaDirs::from_root(temp.path().to_path_buf());
        let candidate = temp.path().join("candidate");
        let source = candidate.join(format!("{DESTINATION}/Fika.Headless.dll"));
        std::fs::create_dir_all(source.parent().unwrap()).unwrap();
        std::fs::write(&source, b"new release").unwrap();
        let file = ReleaseFile {
            path: format!("{DESTINATION}/Fika.Headless.dll"),
            sha256: digest(b"new release"),
            size: 11,
        };
        let intent = ActivationIntent {
            schema: 1,
            write_id: "candidate-a".into(),
            predecessor: Stamp {
                lineage: "lineage".into(),
                revision: 1,
            },
            previous_candidate_id: None,
            previous_files: BTreeMap::new(),
            target_before: BTreeMap::from([(file.path.clone(), None)]),
            phase: "prepared".into(),
        };
        let receipt = ReleaseReceipt {
            schema: 1,
            tag: "v1".into(),
            asset_name: "release.zip".into(),
            asset_sha256: digest(b"archive"),
            files: vec![file.clone()],
        };
        apply_candidate(&dirs, &candidate, &receipt, &intent).unwrap();
        let target = destination_path(&dirs.mod_overlay(), &file.path).unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"new release");
        apply_candidate(&dirs, &candidate, &receipt, &intent).unwrap();
        assert_eq!(std::fs::read(target).unwrap(), b"new release");
    }
}
