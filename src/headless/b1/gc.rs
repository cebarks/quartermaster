use super::*;

use std::{
    collections::{BTreeSet, HashSet},
    fs,
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Component, Path, PathBuf},
};

use anyhow::{bail, Context as _, Result};
use bollard::query_parameters::ListContainersOptionsBuilder;
use serde::{Deserialize, Serialize};

const GC_DIR: &str = "headless-policy/gc";

#[derive(Clone, Debug, Serialize, Deserialize)]
struct RetirementIntent {
    schema: u32,
    generation: String,
    trash_name: String,
    root_device: u64,
    root_inode: u64,
    root_mode: u32,
    root_mode_change: Option<u32>,
    entries: Vec<RetireEntry>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct RetireEntry {
    relative: PathBuf,
    directory: bool,
    device: u64,
    inode: u64,
    mode: u32,
    size: u64,
    sha256: Option<String>,
    unlink_authorized: bool,
    mode_change: Option<u32>,
}

/// Collect sealed generations only after a fleet-wide pin census. Unknown records,
/// endpoint errors, mounts, aliases, or receipt mismatches fail closed.
pub(crate) async fn collect(ctx: Context<'_>) -> Result<u64> {
    let transition = crate::server_transition::TransitionGuard::try_acquire(ctx.dirs)?;
    transition.validate(ctx.dirs)?;
    let policies = crate::headless::exclusions::lifecycle::acquire_all(ctx.dirs)?;
    for (index, policy) in policies.iter().enumerate() {
        policy.validate(ctx.dirs, index as u32 + 1)?;
    }

    let mut pins = live_records(ctx.dirs)?;
    if let Some(current) = generation::desired(ctx.dirs)? {
        pins.insert(current.id);
    }
    add_mount_pins(ctx.dirs, &mut pins)?;
    add_endpoint_pins(ctx, &mut pins).await?;

    resume_retirements(ctx.dirs, &pins)?;

    let root = generations(ctx.dirs);
    let entries = match fs::read_dir(&root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(error).with_context(|| format!("enumerating {}", root.display())),
    };
    let mut removed = 0;
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let Some(id) = name.to_str() else {
            bail!("generation directory has a non-UTF-8 name; collection is blocked")
        };
        if id.starts_with('.') {
            bail!(
                "unmatched generation trash entry {}; collection is blocked",
                entry.path().display()
            );
        }
        if id.contains('/') || pins.contains(id) {
            continue;
        }
        let path = entry.path();
        let metadata = fs::symlink_metadata(&path)?;
        if !metadata.is_dir() || metadata.file_type().is_symlink() {
            bail!(
                "unrecognized generation entry {}; collection is blocked",
                path.display()
            );
        }
        let sealed = match generation::reopen(ctx.dirs, id) {
            Ok(generation) => generation,
            Err(error) => {
                tracing::warn!(generation = id, %error, "retaining generation without a valid receipt");
                continue;
            }
        };
        if pins.contains(&sealed.id) {
            continue;
        }
        removed += retire_tree(ctx.dirs, &sealed)?;
    }
    drop(policies);
    drop(transition);
    Ok(removed)
}

fn live_records(dirs: &QumaDirs) -> Result<HashSet<String>> {
    let policy = dirs.root.join("headless-policy");
    let mut pins = HashSet::new();
    let policy_meta = match fs::symlink_metadata(&policy) {
        Ok(meta) => {
            anyhow::ensure!(
                meta.is_dir() && !meta.file_type().is_symlink(),
                "headless policy root is not a real directory"
            );
            meta
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(pins),
        Err(error) => return Err(error.into()),
    };
    let _ = policy_meta;
    let root = match fs::read_dir(&policy) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(pins),
        Err(error) => {
            return Err(error).with_context(|| format!("enumerating {}", policy.display()))
        }
    };
    for entry in root {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            bail!("headless policy contains an unrecognized non-UTF-8 entry")
        };
        if let Some(suffix) = name.strip_prefix("client-") {
            // acquire_all has already locked and validated these exact files.
            if let Some(number) = suffix.strip_suffix(".lock") {
                let index: u32 = number.parse().context("invalid operation lock index")?;
                ensure!(
                    (1..=crate::config::MAX_HEADLESS_CLIENTS).contains(&index)
                        && number == index.to_string()
                        && entry.file_type()?.is_file(),
                    "unrecognized operation lock {name}"
                );
                continue;
            }
            if suffix.is_empty() || !suffix.bytes().all(|byte| byte.is_ascii_digit()) {
                bail!("unrecognized client policy entry {name}; collection is blocked")
            }
            let meta = fs::symlink_metadata(entry.path())?;
            if !meta.is_dir() || meta.file_type().is_symlink() {
                bail!("client policy entry {name} is not a real directory")
            }
            // Client folders include archived, offline, and currently unconfigured clients.
            let index: u32 = suffix.parse().context("invalid client policy index")?;
            match read_view(dirs, index)? {
                Some(view) => {
                    // Start IDs identify attempts; their generation is the durable selection.
                    ensure!(
                        view.start_id.is_none() || view.selected.is_some(),
                        "unresolved Start with no selection"
                    );
                    for selection in view.selected.iter().chain(&view.pending) {
                        pins.insert(selection.id.clone());
                    }
                    if let Some(mount) = view.mount {
                        pins.insert(mount.generation);
                    }
                }
                None => {
                    // An extant instance directory without a record is ambiguous, not free.
                    bail!("client policy {name} has no readable view record; collection is blocked")
                }
            }
        }
    }
    Ok(pins)
}

fn add_mount_pins(dirs: &QumaDirs, pins: &mut HashSet<String>) -> Result<()> {
    let mountinfo = fs::read_to_string("/proc/self/mountinfo")
        .context("cannot enumerate the host mount namespace; generation collection is blocked")?;
    let generations = generations(dirs);
    for line in mountinfo.lines() {
        let Some((_, after)) = line.split_once(" - ") else {
            continue;
        };
        let filesystem = after.split_whitespace().next().unwrap_or_default();
        if !filesystem.starts_with("fuse") {
            continue;
        }
        // Mountinfo escapes spaces, tabs and backslashes using octal sequences.
        let before = line.split(" - ").next().unwrap_or_default();
        let mountpoint = before.split_whitespace().nth(4).unwrap_or_default();
        let decoded = mountpoint
            .replace("\\040", " ")
            .replace("\\011", "\t")
            .replace("\\134", "\\");
        let mount_path = Path::new(&decoded);
        if let Some(index) = (1..=crate::config::MAX_HEADLESS_CLIENTS)
            .find(|index| mount_path == dirs.headless_runtime(*index))
        {
            let view =
                read_view(dirs, index)?.context("FUSE client mount has no durable view record")?;
            let mount = view
                .mount
                .as_ref()
                .context("FUSE client mount has no durable helper receipt")?;
            anyhow::ensure!(
                mount.target == mount_path,
                "FUSE mount target differs from its recorded target"
            );
            pins.insert(mount.generation.clone());
        } else if mount_path.starts_with(&generations) {
            if let Some(Component::Normal(id)) =
                mount_path.strip_prefix(&generations)?.components().next()
            {
                pins.insert(id.to_string_lossy().into_owned());
            }
        }
    }
    Ok(())
}

async fn add_endpoint_pins(ctx: Context<'_>, pins: &mut HashSet<String>) -> Result<()> {
    let containers = ctx
        .manager
        .docker()
        .list_containers(Some(
            ListContainersOptionsBuilder::default().all(true).build(),
        ))
        .await
        .context("cannot enumerate the container endpoint; generation collection is blocked")?;
    let generations = generations(ctx.dirs);
    for container in containers {
        let Some(id) = container.id.as_deref() else {
            bail!("container endpoint returned an object without an ID")
        };
        let inspected = ctx.manager.inspect(id).await.with_context(|| {
            format!("cannot inspect container {id}; generation collection is blocked")
        })?;
        for mount in inspected.mounts.unwrap_or_default() {
            let Some(source) = mount.source else { continue };
            let source = PathBuf::from(source);
            if source.starts_with(&generations) {
                if let Ok(relative) = source.strip_prefix(&generations) {
                    if let Some(Component::Normal(generation)) = relative.components().next() {
                        pins.insert(generation.to_string_lossy().into_owned());
                    }
                }
            }
        }
    }
    Ok(())
}

fn retire_tree(dirs: &QumaDirs, generation: &Generation) -> Result<u64> {
    let tree = tree(dirs, &generation.id);
    let generation_root = tree
        .parent()
        .context("generation tree has no parent")?
        .to_path_buf();
    let generation_root_name = generation_root
        .file_name()
        .and_then(|name| name.to_str())
        .context("invalid generation root name")?;
    anyhow::ensure!(
        generation_root_name == generation.id,
        "generation path does not match receipt ID"
    );

    let mut expected: BTreeSet<PathBuf> = BTreeSet::new();
    for file in &generation.files {
        validate_relative(&file.path)?;
        anyhow::ensure!(
            expected.insert(file.path.clone()),
            "duplicate path in sealed generation"
        );
    }
    let actual_files = inventory_tree(&tree)?;
    let listed_files: BTreeSet<_> = actual_files
        .iter()
        .filter(|entry| !entry.directory)
        .map(|entry| entry.relative.clone())
        .collect();
    anyhow::ensure!(
        listed_files == expected,
        "generation tree membership differs from receipt"
    );

    let root_meta = fs::symlink_metadata(&generation_root)?;
    anyhow::ensure!(
        root_meta.is_dir() && !root_meta.file_type().is_symlink(),
        "generation root is not a real directory"
    );
    let actual = inventory_directory(&generation_root)?;
    let expected_members = inventory_generation(&generation_root, generation, &actual)?;
    anyhow::ensure!(
        expected_members,
        "generation root contains unrecognized members"
    );
    let trash = generation_root.with_file_name(format!(".gc-{}-{}", generation.id, token()));
    let intent_path = dirs
        .root
        .join(GC_DIR)
        .join(format!("{}.json", generation.id));
    fs::create_dir_all(intent_path.parent().expect("GC intent parent"))?;
    let intent = RetirementIntent {
        schema: 1,
        generation: generation.id.clone(),
        trash_name: trash
            .file_name()
            .context("missing generation trash name")?
            .to_string_lossy()
            .into_owned(),
        root_device: root_meta.dev(),
        root_inode: root_meta.ino(),
        root_mode: root_meta.mode(),
        root_mode_change: None,
        entries: actual,
    };
    write_json(&intent_path, &intent)?;
    sync_parent(&intent_path)?;

    rename_noreplace(&generation_root, &trash)?;
    sync_parent(&generation_root)?;
    sync_parent(&trash)?;
    finish_retirement(&trash, &intent, &intent_path)?;
    Ok(1)
}

fn inventory_tree(root: &Path) -> Result<Vec<RetireEntry>> {
    let mut result = Vec::new();
    let metadata = fs::symlink_metadata(root).context("generation tree is missing")?;
    anyhow::ensure!(
        metadata.is_dir() && !metadata.file_type().is_symlink(),
        "generation tree is not a real directory"
    );
    walk_tree(root, root, &mut result)?;
    result.sort_by(|left, right| left.relative.cmp(&right.relative));
    Ok(result)
}

fn walk_tree(root: &Path, current: &Path, result: &mut Vec<RetireEntry>) -> Result<()> {
    for item in fs::read_dir(current)? {
        let item = item?;
        let path = item.path();
        let relative = path.strip_prefix(root)?.to_path_buf();
        validate_relative(&relative)?;
        let metadata = fs::symlink_metadata(&path)?;
        anyhow::ensure!(
            !metadata.file_type().is_symlink(),
            "symlink in sealed generation tree: {}",
            path.display()
        );
        let directory = metadata.is_dir();
        anyhow::ensure!(
            directory || metadata.is_file(),
            "special file in sealed generation tree: {}",
            path.display()
        );
        result.push(RetireEntry {
            relative,
            directory,
            device: metadata.dev(),
            inode: metadata.ino(),
            mode: metadata.mode(),
            size: metadata.len(),
            sha256: if directory {
                None
            } else {
                Some(sha256(&path)?)
            },
            unlink_authorized: false,
            mode_change: None,
        });
        if directory {
            walk_tree(root, &path, result)?;
        }
    }
    Ok(())
}

fn inventory_directory(root: &Path) -> Result<Vec<RetireEntry>> {
    let metadata = fs::symlink_metadata(root)?;
    anyhow::ensure!(
        metadata.is_dir() && !metadata.file_type().is_symlink(),
        "generation root is not a real directory"
    );
    let mut result = Vec::new();
    walk_tree(root, root, &mut result)?;
    result.sort_by(|left, right| left.relative.cmp(&right.relative));
    Ok(result)
}

fn inventory_generation(
    root: &Path,
    generation: &Generation,
    actual: &[RetireEntry],
) -> Result<bool> {
    let tree_entries = inventory_tree(&root.join("tree"))?;
    let mut expected = BTreeSet::from([PathBuf::from("manifest.json"), PathBuf::from("tree")]);
    for entry in tree_entries {
        if !entry.relative.as_os_str().is_empty() {
            expected.insert(PathBuf::from("tree").join(entry.relative));
        }
    }
    let actual_paths: BTreeSet<_> = actual.iter().map(|entry| entry.relative.clone()).collect();
    if expected != actual_paths {
        return Ok(false);
    }
    let listed: BTreeSet<_> = generation
        .files
        .iter()
        .map(|entry| PathBuf::from("tree").join(&entry.path))
        .collect();
    let actual_files: BTreeSet<_> = actual
        .iter()
        .filter(|entry| !entry.directory && entry.relative != Path::new("manifest.json"))
        .map(|entry| entry.relative.clone())
        .collect();
    Ok(listed == actual_files)
}

fn verify_trash(trash: &Path, intent: &RetirementIntent) -> Result<()> {
    let meta = fs::symlink_metadata(trash)?;
    anyhow::ensure!(
        meta.is_dir()
            && !meta.file_type().is_symlink()
            && meta.dev() == intent.root_device
            && meta.ino() == intent.root_inode,
        "trash root identity changed"
    );
    anyhow::ensure!(
        meta.mode() == intent.root_mode || intent.root_mode_change == Some(meta.mode()),
        "trash root mode changed unexpectedly"
    );
    let actual = inventory_directory(trash)?;
    let actual_by_path: std::collections::BTreeMap<_, _> = actual
        .iter()
        .map(|entry| (&entry.relative, entry))
        .collect();
    for expected in &intent.entries {
        match actual_by_path.get(&expected.relative) {
            Some(actual) => {
                verify_identity(
                    &std::fs::symlink_metadata(trash.join(&expected.relative))?,
                    expected,
                    true,
                )?;
                if let Some(hash) = &expected.sha256 {
                    anyhow::ensure!(
                        actual.sha256.as_ref() == Some(hash),
                        "trash file digest changed: {}",
                        expected.relative.display()
                    );
                }
            }
            None => anyhow::ensure!(
                expected.unlink_authorized,
                "unrecorded missing trash member {}",
                expected.relative.display()
            ),
        }
    }
    anyhow::ensure!(
        actual.len() <= intent.entries.len(),
        "trash contains unknown members"
    );
    Ok(())
}

fn finish_retirement(trash: &Path, intent: &RetirementIntent, intent_path: &Path) -> Result<()> {
    verify_trash(trash, intent)?;
    let mut state = intent.entries.clone();
    let mut progress_intent = intent.clone();
    let root_writable = intent.root_mode | 0o700;
    if state.iter().any(|entry| entry.directory) && intent.root_mode & 0o300 != 0o300 {
        // Persist the transition before touching permissions, after the exact root moved to trash.
        progress_intent.root_mode_change = Some(root_writable);
        write_intent_progress(intent_path, &progress_intent, &state)?;
        let meta = fs::symlink_metadata(trash)?;
        anyhow::ensure!(
            meta.dev() == intent.root_device
                && meta.ino() == intent.root_inode
                && (meta.mode() == intent.root_mode || meta.mode() == root_writable),
            "trash root changed before permission transition"
        );
        if meta.mode() != root_writable {
            fs::set_permissions(trash, fs::Permissions::from_mode(root_writable & 0o7777))?;
            fs::File::open(trash)?.sync_all()?;
            sync_parent(trash)?;
        }
    }
    // Make every sealed directory owner-writable before unlinking children.
    for index in 0..state.len() {
        if !state[index].directory {
            continue;
        }
        let path = trash.join(&state[index].relative);
        let writable_mode = state[index].mode | 0o700;
        state[index].mode_change = Some(writable_mode);
        write_intent_progress(intent_path, &progress_intent, &state)?;
        match fs::symlink_metadata(&path) {
            Ok(metadata) => {
                verify_identity(&metadata, &state[index], true)?;
                if metadata.mode() == state[index].mode {
                    fs::set_permissions(&path, fs::Permissions::from_mode(writable_mode & 0o7777))?;
                    fs::File::open(&path)?.sync_all()?;
                    sync_parent(&path)?;
                } else {
                    anyhow::ensure!(
                        metadata.mode() == writable_mode,
                        "trash directory mode changed unexpectedly"
                    );
                }
            }
            Err(error)
                if error.kind() == std::io::ErrorKind::NotFound
                    && state[index].unlink_authorized =>
            {
                continue
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => bail!(
                "unrecorded missing trash directory {}",
                state[index].relative.display()
            ),
            Err(error) => return Err(error.into()),
        }
    }
    let mut order: Vec<usize> = (0..state.len()).collect();
    order.sort_by_key(|index| {
        (
            state[*index].directory,
            std::cmp::Reverse(state[*index].relative.components().count()),
        )
    });
    for index in order {
        let path = trash.join(&state[index].relative);
        state[index].unlink_authorized = true;
        write_intent_progress(intent_path, &progress_intent, &state)?;
        match fs::symlink_metadata(&path) {
            Ok(metadata) => {
                verify_identity(&metadata, &state[index], true)?;
                if let Some(expected) = &state[index].sha256 {
                    anyhow::ensure!(
                        sha256(&path)? == *expected,
                        "trash file digest changed: {}",
                        state[index].relative.display()
                    );
                    fs::remove_file(&path)?;
                } else {
                    fs::remove_dir(&path)?;
                }
                sync_parent(&path)?;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
            Err(error) => return Err(error.into()),
        }
    }
    let root_meta = fs::symlink_metadata(trash)?;
    anyhow::ensure!(
        root_meta.dev() == intent.root_device
            && root_meta.ino() == intent.root_inode
            && root_meta.is_dir(),
        "trash root identity changed"
    );
    fs::remove_dir(trash)?;
    sync_parent(trash)?;
    fs::remove_file(intent_path)?;
    sync_parent(intent_path)?;
    Ok(())
}

fn verify_identity(
    metadata: &fs::Metadata,
    entry: &RetireEntry,
    allow_mode_change: bool,
) -> Result<()> {
    anyhow::ensure!(
        metadata.dev() == entry.device
            && metadata.ino() == entry.inode
            && metadata.is_dir() == entry.directory
            && !metadata.file_type().is_symlink(),
        "refusing substituted trash member {}",
        entry.relative.display()
    );
    let mode_matches = metadata.mode() == entry.mode
        || (allow_mode_change && entry.mode_change == Some(metadata.mode()));
    anyhow::ensure!(
        mode_matches,
        "trash member mode changed unexpectedly: {}",
        entry.relative.display()
    );
    if !entry.directory {
        anyhow::ensure!(
            metadata.len() == entry.size,
            "trash file size changed: {}",
            entry.relative.display()
        );
    }
    Ok(())
}

fn write_intent_progress(
    path: &Path,
    original: &RetirementIntent,
    entries: &[RetireEntry],
) -> Result<()> {
    let progress = RetirementIntent {
        schema: original.schema,
        generation: original.generation.clone(),
        trash_name: original.trash_name.clone(),
        root_device: original.root_device,
        root_inode: original.root_inode,
        root_mode: original.root_mode,
        root_mode_change: original.root_mode_change,
        entries: entries.to_vec(),
    };
    write_json(path, &progress)?;
    sync_parent(path)
}

fn resume_retirements(dirs: &QumaDirs, pins: &HashSet<String>) -> Result<()> {
    let root = dirs.root.join(GC_DIR);
    let entries = match fs::read_dir(&root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    for entry in entries {
        let entry = entry?;
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            bail!("non-UTF-8 GC intent name")
        };
        if !name.ends_with(".json") {
            bail!("unknown GC state entry {name}")
        }
        let intent: RetirementIntent =
            read_json(&entry.path())?.context("GC intent disappeared")?;
        anyhow::ensure!(
            intent.schema == 1
                && valid_token(&intent.generation)
                && name == format!("{}.json", intent.generation),
            "invalid GC intent identity"
        );
        anyhow::ensure!(
            !pins.contains(&intent.generation),
            "generation has a live pin but an interrupted retirement intent exists"
        );
        anyhow::ensure!(
            intent
                .trash_name
                .starts_with(&format!(".gc-{}-", intent.generation)),
            "invalid GC trash name"
        );
        let generations_root = generations(dirs);
        let trash = generations_root.join(&intent.trash_name);
        let original = generations_root.join(&intent.generation);
        match (
            fs::symlink_metadata(&trash),
            fs::symlink_metadata(&original),
        ) {
            (Ok(_), Err(error)) if error.kind() == std::io::ErrorKind::NotFound => (),
            (Err(trash_error), Ok(original_meta))
                if trash_error.kind() == std::io::ErrorKind::NotFound =>
            {
                anyhow::ensure!(
                    original_meta.is_dir()
                        && original_meta.dev() == intent.root_device
                        && original_meta.ino() == intent.root_inode,
                    "pre-rename generation identity changed"
                );
                verify_original_inventory(&original, &intent)?;
                rename_noreplace(&original, &trash)?;
                sync_parent(&original)?;
                sync_parent(&trash)?;
            }
            (Err(trash_error), Err(original_error))
                if trash_error.kind() == std::io::ErrorKind::NotFound
                    && original_error.kind() == std::io::ErrorKind::NotFound
                    && intent.entries.iter().all(|entry| entry.unlink_authorized) =>
            {
                fs::remove_file(entry.path())?;
                sync_parent(&entry.path())?;
                continue;
            }
            _ => bail!("interrupted GC has ambiguous original/trash paths"),
        }
        finish_retirement(&trash, &intent, &entry.path())?;
    }
    Ok(())
}

fn verify_original_inventory(root: &Path, intent: &RetirementIntent) -> Result<()> {
    let meta = fs::symlink_metadata(root)?;
    anyhow::ensure!(
        meta.is_dir() && !meta.file_type().is_symlink() && meta.mode() == intent.root_mode,
        "original generation root metadata changed"
    );
    anyhow::ensure!(
        meta.dev() == intent.root_device && meta.ino() == intent.root_inode,
        "original generation root identity changed"
    );
    let actual = inventory_directory(root)?;
    anyhow::ensure!(
        actual.len() == intent.entries.len(),
        "original generation member count changed"
    );
    for (actual, expected) in actual.iter().zip(&intent.entries) {
        anyhow::ensure!(
            actual.relative == expected.relative
                && actual.directory == expected.directory
                && actual.device == expected.device
                && actual.inode == expected.inode
                && actual.mode == expected.mode
                && actual.size == expected.size
                && actual.sha256 == expected.sha256,
            "original generation member changed: {}",
            expected.relative.display()
        );
    }
    Ok(())
}

fn rename_noreplace(source: &Path, target: &Path) -> Result<()> {
    let source = std::ffi::CString::new(source.as_os_str().as_encoded_bytes())?;
    let target = std::ffi::CString::new(target.as_os_str().as_encoded_bytes())?;
    let result = unsafe {
        libc::renameat2(
            libc::AT_FDCWD,
            source.as_ptr(),
            libc::AT_FDCWD,
            target.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    if result != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(())
}

fn validate_relative(path: &Path) -> Result<()> {
    anyhow::ensure!(!path.as_os_str().is_empty(), "empty generation member path");
    for component in path.components() {
        anyhow::ensure!(
            matches!(component, Component::Normal(_)),
            "unsafe generation member path {}",
            path.display()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn fleet_census_recognizes_its_own_held_locks() {
        let tmp = tempfile::tempdir().unwrap();
        let dirs = QumaDirs::from_root(tmp.path().to_owned());
        let _guards = crate::headless::exclusions::lifecycle::acquire_all(&dirs).unwrap();
        assert!(live_records(&dirs).unwrap().is_empty());
        fs::write(policy(&dirs).join("client-999.lock"), b"foreign").unwrap();
        assert!(live_records(&dirs).is_err());
    }

    #[test]
    fn last_reference_retires_sealed_payload_not_default_sources() {
        let tmp = tempfile::tempdir().unwrap();
        let d = QumaDirs::from_root(tmp.path().to_owned());
        let file = Entry {
            path: "plugins/mod.dll".into(),
            source: "plugins/mod.dll".into(),
            sha256: digest(b"mod"),
            size: 3,
            layer: 1,
            role: "plugin".into(),
        };
        let default = Entry {
            path: "config/mod.cfg".into(),
            role: "default".into(),
            ..file.clone()
        };
        let g = Generation {
            id: token(),
            key: token(),
            certificate: token(),
            revision: 1,
            lineage: token(),
            files: vec![file],
            defaults: vec![default],
            launch_eligible: true,
            eft_version: "1".into(),
            layout: "nested".into(),
        };
        let root = tree(&d, &g.id);
        fs::create_dir_all(root.join("plugins")).unwrap();
        fs::write(root.join("plugins/mod.dll"), b"mod").unwrap();
        write_test_manifest(&root, &g);
        for dir in [root.clone(), root.join("plugins")] {
            fs::set_permissions(dir, fs::Permissions::from_mode(0o555)).unwrap();
        }
        let mut v = View::new(3);
        v.pending = Some(g.selection());
        save_view(&d, &v).unwrap();
        assert!(live_records(&d).unwrap().contains(&g.id));
        v.pending = None;
        save_view(&d, &v).unwrap();
        assert!(!live_records(&d).unwrap().contains(&g.id));
        assert_eq!(retire_tree(&d, &g).unwrap(), 1);
        assert!(!root.exists());
    }

    fn write_test_manifest(root: &Path, generation: &Generation) {
        write_json(
            &root.parent().unwrap().join("manifest.json"),
            &serde_json::json!({
                "version": 1,
                "id": generation.id,
                "key": generation.key,
                "lineage": generation.lineage,
                "revision": generation.revision,
                "certificate": generation.certificate,
                "layout": generation.layout,
                "eft_version": generation.eft_version,
                "launch_eligible": generation.launch_eligible,
                "files": generation.files,
                "defaults": generation.defaults,
            }),
        )
        .unwrap();
    }

    #[test]
    fn unknown_generation_member_blocks_retirement_before_rename() {
        let tmp = tempfile::tempdir().unwrap();
        let d = QumaDirs::from_root(tmp.path().to_owned());
        let file = Entry {
            path: "plugins/mod.dll".into(),
            source: "plugins/mod.dll".into(),
            sha256: digest(b"mod"),
            size: 3,
            layer: 1,
            role: "plugin".into(),
        };
        let g = Generation {
            id: token(),
            key: token(),
            certificate: token(),
            revision: 1,
            lineage: token(),
            files: vec![file],
            defaults: vec![],
            launch_eligible: true,
            eft_version: "1".into(),
            layout: "nested".into(),
        };
        let root = tree(&d, &g.id);
        fs::create_dir_all(root.join("plugins")).unwrap();
        fs::write(root.join("plugins/mod.dll"), b"mod").unwrap();
        write_test_manifest(&root, &g);
        fs::write(root.join("untracked.bin"), b"foreign evidence").unwrap();

        assert!(retire_tree(&d, &g).is_err());
        assert_eq!(
            fs::read(root.join("untracked.bin")).unwrap(),
            b"foreign evidence"
        );
        assert!(root.exists());
        assert!(!d.root.join(GC_DIR).join(format!("{}.json", g.id)).exists());
    }
}

fn sync_parent(path: &Path) -> Result<()> {
    let parent = path.parent().context("path has no parent for sync")?;
    fs::File::open(parent)?
        .sync_all()
        .with_context(|| format!("syncing directory {}", parent.display()))
}
