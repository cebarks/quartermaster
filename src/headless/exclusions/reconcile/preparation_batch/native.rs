//! Native exclusion progress belongs to the preparation journal, not an ownership
//! store. A receipt witnesses only the exact result of its one recorded action.
use super::*;
use cap_std::fs::{DirBuilder, DirBuilderExt};

const RECEIPT_LIMIT: u64 = 4096;

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct ProgressDirectory {
    path: PathBuf,
    identity: Identity,
    nonce: String,
}

#[derive(Clone, Serialize, Deserialize, PartialEq)]
struct ObjectFact {
    identity: Identity,
    mode: u32,
    uid: u32,
    nlink: u64,
    rdev: u64,
    ctime: i64,
    ctime_nsec: i64,
    size: u64,
    // None means a positively identified native whiteout, not unreadable data.
    hash: Option<String>,
}

#[derive(Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "state", rename_all = "kebab-case")]
enum NativeObject {
    Absent,
    Present(ObjectFact),
}

#[derive(Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "kebab-case")]
enum NativeKind {
    Hide,
    Restore,
    RecoverHidden,
}

#[derive(Clone, Serialize, Deserialize)]
struct Completion {
    result: NativeObject,
    receipt: ObjectFact,
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct NativeAction {
    path: PathBuf,
    #[serde(rename = "operation")]
    kind: NativeKind,
    before: NativeObject,
    lower: NativeObject,
    old_entry: Option<Entry>,
    source_hash: String,
    source_size: u64,
    // Populated in the full journal only at the completion/cleanup save.
    completion: Option<Completion>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Receipt {
    version: u32,
    index: usize,
    nonce: String,
    result: NativeObject,
}

fn native_actions(list: &[PreparationAction]) -> impl Iterator<Item = &NativeAction> {
    list.iter().filter_map(|a| match a {
        PreparationAction::Native(a) => Some(a.as_ref()),
        PreparationAction::Install(_) | PreparationAction::Replace(_) => None,
    })
}

fn actions(batch: &PreparationBatch) -> impl Iterator<Item = &NativeAction> {
    native_actions(&batch.actions)
}

pub(super) fn paths(batch: &PreparationBatch) -> BTreeSet<PathBuf> {
    actions(batch).map(|a| a.path.clone()).collect()
}

fn metadata_fact(m: &cap_std::fs::Metadata, digest: Option<String>) -> ObjectFact {
    ObjectFact {
        identity: Identity {
            dev: m.dev(),
            ino: m.ino(),
        },
        mode: m.mode(),
        uid: m.uid(),
        nlink: m.nlink(),
        rdev: m.rdev(),
        ctime: m.ctime(),
        ctime_nsec: m.ctime_nsec(),
        size: m.len(),
        hash: digest,
    }
}

fn file_fact(scope: &Scope, path: &Path) -> Result<ObjectFact> {
    scope.validate(path)?;
    let m = scope.dir.symlink_metadata(path)?;
    super::super::super::private_metadata(&m.clone().into(), false)?;
    if m.nlink() != 1 || (!m.is_file() && !scope.scoped.is_native_whiteout(path)?) {
        bail!("unsafe native proof object: {}", path.display());
    }
    let bytes = scope.data(path)?;
    let fact = metadata_fact(&m, bytes.as_deref().map(hash));
    let after = scope.dir.symlink_metadata(path)?;
    if m.dev() != after.dev()
        || m.ino() != after.ino()
        || m.mode() != after.mode()
        || m.uid() != after.uid()
        || m.nlink() != after.nlink()
        || m.rdev() != after.rdev()
        || m.ctime() != after.ctime()
        || m.ctime_nsec() != after.ctime_nsec()
        || m.len() != after.len()
    {
        bail!("native proof object changed during inspection");
    }
    Ok(fact)
}

fn object(scope: &Scope, path: &Path) -> Result<NativeObject> {
    scope.validate(path)?;
    if scope.identity(path)?.is_none() {
        if scope.scoped.blocks_lower_layer(path)? {
            bail!(
                "unproven native ancestor/alternate mask: {}",
                path.display()
            );
        }
        return Ok(NativeObject::Absent);
    }
    Ok(NativeObject::Present(file_fact(scope, path)?))
}

fn verify_object(scope: &Scope, path: &Path, expected: &NativeObject) -> Result<()> {
    if &object(scope, path)? != expected {
        bail!("native action incarnation changed: {}", path.display());
    }
    Ok(())
}

fn valid_object(value: &NativeObject) -> bool {
    match value {
        NativeObject::Absent => true,
        NativeObject::Present(f) => {
            f.nlink == 1
                && f.mode & 0o022 == 0
                && (f.hash.is_some() && f.mode & libc::S_IFMT == libc::S_IFREG
                    || f.hash.is_none()
                        && f.size == 0
                        && (f.mode & libc::S_IFMT == libc::S_IFREG
                            || f.mode & libc::S_IFMT == libc::S_IFCHR && f.rdev == 0))
        }
    }
}

fn result_valid(a: &NativeAction, result: &NativeObject) -> bool {
    if !valid_object(result) {
        return false;
    }
    match (&a.kind, result) {
        (NativeKind::Hide | NativeKind::RecoverHidden, NativeObject::Absent) => true,
        (NativeKind::Hide | NativeKind::RecoverHidden, NativeObject::Present(f)) => {
            f.hash.is_none()
        }
        (NativeKind::Restore, NativeObject::Present(f)) => {
            f.hash.as_ref() == Some(&a.source_hash) && f.size == a.source_size
        }
        _ => false,
    }
}

fn completed_entry(a: &NativeAction, result: &NativeObject) -> Result<Entry> {
    if !result_valid(a, result) {
        bail!("native completion does not match recorded action");
    }
    let mask = match result {
        NativeObject::Present(f) if f.hash.is_none() => Some(f.identity.clone()),
        _ => None,
    };
    if a.kind == NativeKind::Hide {
        Ok(Entry {
            phase: "hidden".into(),
            original_hash: Some(a.source_hash.clone()),
            mask,
            restored_hash: None,
            previous_hash: None,
        })
    } else {
        let mut e = a
            .old_entry
            .clone()
            .context("native action lost exclusion authority")?;
        e.phase = if a.kind == NativeKind::Restore {
            "included"
        } else {
            "hidden"
        }
        .into();
        e.mask = mask;
        if a.kind == NativeKind::Restore {
            e.previous_hash = match &a.before {
                NativeObject::Present(f) => f.hash.clone(),
                NativeObject::Absent => match &a.lower {
                    NativeObject::Present(f) => f.hash.clone(),
                    NativeObject::Absent => None,
                },
            };
            e.restored_hash = Some(a.source_hash.clone());
        }
        Ok(e)
    }
}

pub(super) fn validate_record(j: &Journal, batch: &PreparationBatch) -> Result<()> {
    let progress = batch
        .progress
        .as_ref()
        .context("missing native progress directory")?;
    let name = progress
        .path
        .to_str()
        .context("non UTF8 progress directory")?;
    if relative_path(name)? != progress.path
        || progress.path.components().count() != 1
        || !name.starts_with("preparation-")
        || !proof::valid(&progress.nonce)
    {
        bail!("malformed native progress namespace");
    }
    validate_actions(j, &batch.phase, &batch.actions)
}

fn validate_actions(j: &Journal, phase: &Phase, list: &[PreparationAction]) -> Result<()> {
    if list.is_empty()
        || list
            .iter()
            .any(|a| !matches!(a, PreparationAction::Native(_)))
    {
        bail!("empty or mixed native preparation batch");
    }
    let owned = &j
        .materializations
        .as_ref()
        .context("missing materializations")?
        .files;
    let mut paths = BTreeSet::new();
    let mut temporary_paths = BTreeSet::new();
    for a in native_actions(list) {
        let text = a.path.to_str().context("non UTF8 native path")?;
        if relative_path(text)? != a.path
            || !crate::ops::is_client_file(text)
            || !paths.insert(a.path.clone())
            || !valid_object(&a.before)
            || !valid_object(&a.lower)
            || a.source_hash.is_empty()
        {
            bail!("malformed or competing native preparation authority");
        }
        if a.kind == NativeKind::Restore && a.old_entry.is_none() {
            bail!("native restoration lacks existing exclusion history");
        }
        if a.kind == NativeKind::RecoverHidden {
            let NativeObject::Present(f) = &a.before else {
                bail!("existing native recovery lacks exact mask proof");
            };
            if f.hash.is_some()
                || a.old_entry.as_ref().and_then(|e| e.mask.as_ref()) != Some(&f.identity)
            {
                bail!("existing native recovery lacks exact mask proof");
            }
        }
        if a.kind == NativeKind::Restore {
            temporary_paths.insert(restore_temp(&a.path));
        }
        let expected = match (phase, &a.completion) {
            (Phase::Intent, None) => a.old_entry.clone(),
            (Phase::Cleanup, Some(c))
                if valid_object(&NativeObject::Present(c.receipt.clone()))
                    && c.receipt.hash.is_some()
                    && c.receipt.size <= RECEIPT_LIMIT =>
            {
                Some(completed_entry(a, &c.result)?)
            }
            (Phase::Cleanup, None) => a.old_entry.clone(),
            _ => bail!("inconsistent native progress phase"),
        };
        if j.entries.get(&a.path) != expected.as_ref() {
            bail!("native progress disagrees with exclusion history");
        }
    }
    let mut union = paths
        .iter()
        .chain(owned.keys())
        .chain(temporary_paths.iter())
        .cloned()
        .collect::<Vec<_>>();
    if namespace_conflict(&mut union).is_some() {
        bail!("overlapping native preparation paths or competing ownership");
    }
    Ok(())
}

fn namespace_conflict(paths: &mut [PathBuf]) -> Option<(&Path, &Path)> {
    paths.sort();
    paths
        .windows(2)
        .find(|pair| pair[1].starts_with(&pair[0]))
        .map(|pair| (pair[0].as_path(), pair[1].as_path()))
}

fn preflight_namespace(
    dirs: &QumaDirs,
    client: u32,
    j: &Journal,
    policy: &PolicySnapshot,
    planned: &[Action],
    inventory_paths: &[PathBuf],
) -> Result<()> {
    if inventory_paths.is_empty() {
        return Ok(());
    }
    let upper = Scope::open(&dirs.headless_upper(client))?;
    let upper_path = dirs.headless_upper(client).canonicalize()?;
    let mut destinations = BTreeSet::new();
    for path in inventory_paths {
        upper.validate(path)?;
        destinations.insert(upper_path.join(path));
    }
    // Exact inventory/authority matches are normal cached or protected paths.
    // Distinct names still compete component-wise, including historical paths.
    destinations.extend(
        policy
            .files
            .keys()
            .chain(j.entries.keys())
            .map(|p| upper_path.join(p)),
    );
    if let Some(owned) = &j.materializations {
        destinations.extend(owned.files.keys().map(|p| upper_path.join(p)));
    }
    let mut temporaries = planned
        .iter()
        .filter(|a| a.kind == "restore-current")
        .map(|a| upper_path.join(restore_temp(&a.path)))
        .collect::<BTreeSet<_>>();
    if let Some(batch) = &j.preparation_batch {
        for (path, stage, _) in batch.placements() {
            destinations.insert(upper_path.join(path));
            destinations.insert(upper_path.join(stage));
        }
        for action in actions(batch) {
            destinations.insert(upper_path.join(&action.path));
            if action.kind == NativeKind::Restore {
                temporaries.insert(upper_path.join(restore_temp(&action.path)));
            }
        }
    }
    // Reserve the whole canonical state subtree: journal, quarantine and all
    // current/future progress/receipt names stay outside the payload namespace.
    destinations.insert(dirs.root.canonicalize()?.join(state_path(client)));
    let mut union = destinations
        .into_iter()
        .chain(temporaries.iter().cloned())
        .collect::<Vec<_>>();
    if let Some((a, b)) = namespace_conflict(&mut union) {
        if temporaries.contains(a) || temporaries.contains(b) {
            bail!("restoration temporary path conflict");
        }
        let error = anyhow::anyhow!("overlapping native preparation paths or competing ownership");
        if let Some(path) = inventory_paths.iter().find(|p| {
            let destination = upper_path.join(p);
            destination.as_path() == a || destination.as_path() == b
        }) {
            return Err(error).with_context(|| MaterializationConflict(path.clone()));
        }
        return Err(error);
    }
    Ok(())
}

fn create_progress(state: &Scope, state_abs: &Path) -> Result<ProgressDirectory> {
    let nonce = proof::new_token()?;
    let path = PathBuf::from(format!("preparation-{}", &nonce[3..]));
    state.validate(&path)?;
    let mut builder = DirBuilder::new();
    builder.mode(0o700);
    // Never open/stamp a name that another actor or an earlier attempt created.
    state.dir.create_dir_with(&path, &builder)?;
    let directory = Scope::open(&state_abs.join(&path))?;
    let identity = state
        .identity(&path)?
        .context("new progress directory disappeared")?;
    let m = directory.dir.dir_metadata()?;
    if !m.is_dir() || m.dev() != identity.dev || m.ino() != identity.ino {
        bail!("new progress namespace changed");
    }
    proof::create_batch_token(&directory, &nonce)?;
    state.sync()?;
    Ok(ProgressDirectory {
        path,
        identity,
        nonce,
    })
}

fn open_progress(
    state: &Scope,
    state_abs: &Path,
    progress: &ProgressDirectory,
    cleanup: bool,
) -> Result<Option<Scope>> {
    state.scoped.verify_identity()?;
    state.validate(&progress.path)?;
    let Some(named) = state.identity(&progress.path)? else {
        if cleanup {
            return Ok(None);
        }
        bail!("pending native progress directory disappeared");
    };
    if named != progress.identity {
        bail!("native progress directory identity changed");
    }
    let scope = Scope::open(&state_abs.join(&progress.path))?;
    let m = scope.dir.dir_metadata()?;
    if !m.is_dir()
        || m.dev() != named.dev
        || m.ino() != named.ino
        || proof::read_batch_token(&scope)? != progress.nonce
        || state.identity(&progress.path)?.as_ref() != Some(&named)
    {
        bail!("native progress directory birth/namespace proof changed");
    }
    Ok(Some(scope))
}

fn receipt_name(index: usize) -> PathBuf {
    PathBuf::from(format!("{index}.json"))
}

fn read_receipt(directory: &Scope, name: &Path) -> Result<(ObjectFact, Vec<u8>)> {
    directory.validate(name)?;
    let mut options = OpenOptions::new();
    options
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    let mut file = directory.dir.open_with(name, &options)?;
    let metadata = file.metadata()?;
    super::super::super::private_metadata(&metadata.clone().into(), true)?;
    if !metadata.is_file() || metadata.nlink() != 1 || metadata.len() > RECEIPT_LIMIT {
        bail!("unsafe or oversized native completion receipt");
    }
    let mut bytes = Vec::new();
    Read::take(&mut file, RECEIPT_LIMIT + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > RECEIPT_LIMIT || bytes.len() as u64 != metadata.len() {
        bail!("native completion receipt size changed");
    }
    let digest = Some(hash(&bytes));
    let fact = metadata_fact(&metadata, digest.clone());
    if metadata_fact(&file.metadata()?, digest.clone()) != fact
        || metadata_fact(&directory.dir.symlink_metadata(name)?, digest) != fact
    {
        bail!("native completion receipt incarnation changed");
    }
    directory.scoped.verify_identity()?;
    Ok((fact, bytes))
}

fn inspect_receipts(directory: &Scope, batch: &mut PreparationBatch) -> Result<()> {
    let progress = batch.progress.as_ref().context("missing native progress")?;
    let allowed = (0..batch.actions.len())
        .map(receipt_name)
        .collect::<BTreeSet<_>>();
    for entry in directory.dir.entries()? {
        let name = PathBuf::from(entry?.file_name());
        if !allowed.contains(&name) {
            // Includes partial .next files: a reserved spelling is not proof.
            bail!(
                "unproven extra native progress metadata: {}",
                name.display()
            );
        }
    }
    for (index, action) in batch.actions.iter_mut().enumerate() {
        let PreparationAction::Native(a) = action else {
            bail!("mixed native batch");
        };
        let name = receipt_name(index);
        if directory.identity(&name)?.is_none() {
            if batch.phase == Phase::Intent && a.completion.is_some() {
                bail!("durable native completion receipt disappeared");
            }
            continue;
        }
        let (fact, bytes) = read_receipt(directory, &name)?;
        if a.completion.as_ref().is_some_and(|c| c.receipt != fact)
            || (batch.phase == Phase::Cleanup && a.completion.is_none())
        {
            bail!("native completion/cleanup receipt changed");
        }
        let receipt: Receipt = serde_json::from_slice(&bytes)?;
        if receipt.version != 1
            || receipt.index != index
            || receipt.nonce != progress.nonce
            || !result_valid(a, &receipt.result)
            || a.completion
                .as_ref()
                .is_some_and(|c| c.result != receipt.result)
        {
            bail!("native completion receipt binding changed");
        }
        a.completion = Some(Completion {
            result: receipt.result,
            receipt: fact,
        });
    }
    directory.scoped.verify_identity()
}

fn temporary_absent(upper: &Scope, lower: &Scope, a: &NativeAction) -> Result<()> {
    if a.kind == NativeKind::Restore {
        let path = restore_temp(&a.path);
        for scope in [upper, lower] {
            if object(scope, &path)? != NativeObject::Absent {
                bail!("unproven restoration temporary remains");
            }
        }
    }
    Ok(())
}

fn inspect_objects(dirs: &QumaDirs, client: u32, batch: &PreparationBatch) -> Result<()> {
    validate_generation(dirs, client, &batch.generation)?;
    let upper = Scope::open(&dirs.headless_upper(client))?;
    let lower = Scope::open(&dirs.headless_base)?;
    for a in actions(batch) {
        temporary_absent(&upper, &lower, a)?;
        verify_object(&lower, &a.path, &a.lower)?;
        // Missing receipt is *only* an unperformed action if the entire exact
        // prior incarnation remains. A newly observed mask is never adopted.
        let expected = a.completion.as_ref().map_or(&a.before, |c| &c.result);
        verify_object(&upper, &a.path, expected)?;
    }
    Ok(())
}

/// Read-only projection used inside the parent's whole-policy/ownership preflight.
/// It does not replay, mount, save, repair proof, or infer completion from absence.
pub(in crate::headless::exclusions::reconcile) fn project_pending_native(
    dirs: &QumaDirs,
    client: u32,
    j: &mut Journal,
) -> Result<()> {
    let Some(mut batch) = j.preparation_batch.clone().filter(|b| b.progress.is_some()) else {
        return Ok(());
    };
    let state_abs = dirs.root.join(state_path(client));
    let state = Scope::open(&state_abs)?;
    let progress = batch.progress.as_ref().context("missing native progress")?;
    if let Some(directory) =
        open_progress(&state, &state_abs, progress, batch.phase == Phase::Cleanup)?
    {
        inspect_receipts(&directory, &mut batch)?;
    }
    inspect_objects(dirs, client, &batch)?;
    for a in actions(&batch) {
        if let Some(c) = &a.completion {
            j.entries
                .insert(a.path.clone(), completed_entry(a, &c.result)?);
        }
    }
    j.preparation_batch = Some(batch);
    Ok(())
}

fn persist_receipt(
    directory: &Scope,
    progress: &ProgressDirectory,
    index: usize,
    result: NativeObject,
) -> Result<Completion> {
    let receipt = Receipt {
        version: 1,
        index,
        nonce: progress.nonce.clone(),
        result: result.clone(),
    };
    let bytes = serde_json::to_vec(&receipt)?;
    if bytes.len() as u64 > RECEIPT_LIMIT {
        bail!("native completion exceeds bounded receipt size");
    }
    let temporary = PathBuf::from(format!("{index}.next"));
    let name = receipt_name(index);
    directory.write_new(&temporary, &bytes)?;
    let source = CString::new(temporary.as_os_str().as_encoded_bytes())?;
    let target = CString::new(name.as_os_str().as_encoded_bytes())?;
    // SAFETY: fixed index names in the still-bound private directory. No replace
    // avoids consuming unknown metadata even if the name appeared after preflight.
    if unsafe {
        libc::renameat2(
            directory.dir.as_raw_fd(),
            source.as_ptr(),
            directory.dir.as_raw_fd(),
            target.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    } != 0
    {
        return Err(std::io::Error::last_os_error())
            .context("cannot publish native completion receipt");
    }
    directory.sync()?;
    let (fact, actual) = read_receipt(directory, &name)?;
    if actual != bytes {
        bail!("native completion receipt changed during publication");
    }
    Ok(Completion {
        result,
        receipt: fact,
    })
}

fn confirm_sources(dirs: &QumaDirs, policy: &PolicySnapshot, planned: &[Action]) -> Result<()> {
    for a in planned
        .iter()
        .filter(|a| matches!(a.kind, "hide" | "restore-current"))
    {
        if let Some(p) = policy.files.get(&a.path) {
            if Some(published(dirs, &a.path, p)?) != a.bytes {
                bail!("native batch published source changed");
            }
        }
    }
    Ok(())
}

fn capture_actions(
    upper: &Scope,
    lower: &Scope,
    j: &Journal,
    changed: &[&Action],
) -> Result<Vec<PreparationAction>> {
    let mut list = Vec::new();
    for a in changed {
        let kind = match a.kind {
            "hide" => NativeKind::Hide,
            "restore-current" => NativeKind::Restore,
            "recover-hidden" => NativeKind::RecoverHidden,
            _ => bail!("v4 interrupted restoration has no exact durable native completion proof"),
        };
        let before = object(upper, &a.path)?;
        let original = a.bytes.as_ref().or(a.upper.as_ref());
        let old_entry = j.entries.get(&a.path).cloned();
        let source_hash = original
            .map(|b| hash(b))
            .or_else(|| old_entry.as_ref().and_then(|e| e.original_hash.clone()))
            .context("native action lacks verified source history")?;
        let action = NativeAction {
            path: a.path.clone(),
            kind,
            before,
            lower: object(lower, &a.path)?,
            old_entry,
            source_hash,
            source_size: original.map_or(0, |b| b.len() as u64),
            completion: None,
        };
        temporary_absent(upper, lower, &action)?;
        list.push(PreparationAction::Native(Box::new(action)));
    }
    validate_actions(j, &Phase::Intent, &list)?;
    Ok(list)
}

/// The initial union includes prospective Install/seed destinations before any
/// recovery cleanup or publication. Native v4 prerequisites also run before an
/// unrelated owned Install batch can consume its first stage.
pub(in crate::headless::exclusions::reconcile) fn preflight_exclusions(
    dirs: &QumaDirs,
    policy: &PolicySnapshot,
    client: u32,
    j: &Journal,
    planned: &[Action],
    inventory_paths: &[PathBuf],
) -> Result<()> {
    let changed = planned
        .iter()
        .filter(|a| {
            matches!(
                a.kind,
                "hide" | "restore-current" | "recover-hidden" | "recover-included"
            )
        })
        .collect::<Vec<_>>();
    if j.version == 4 && !changed.is_empty() {
        capture_actions(
            &Scope::open(&dirs.headless_upper(client))?,
            &Scope::open(&dirs.headless_base)?,
            j,
            &changed,
        )?;
        confirm_sources(dirs, policy, planned)?;
    }
    preflight_namespace(dirs, client, j, policy, planned, inventory_paths)
}

pub(in crate::headless::exclusions::reconcile) fn commit_exclusions(
    dirs: &QumaDirs,
    policy: &PolicySnapshot,
    client: u32,
    guard: &PreparationGuard,
    mut j: Journal,
    planned: &[Action],
) -> Result<()> {
    let changed = planned
        .iter()
        .filter(|a| {
            matches!(
                a.kind,
                "hide" | "restore-current" | "recover-hidden" | "recover-included"
            )
        })
        .collect::<Vec<_>>();
    if changed.is_empty() {
        return Ok(());
    }
    guard.validate(dirs, client)?;
    let bound = j
        .generation
        .clone()
        .context("native batch requires bound generation")?;
    validate_generation(dirs, client, &bound)?;
    let upper = Scope::open(&dirs.headless_upper(client))?;
    let lower = Scope::open(&dirs.headless_base)?;
    let state_abs = dirs.root.join(state_path(client));
    let state = state(dirs, client)?;
    let mut batch = PreparationBatch {
        version: 1,
        generation: bound,
        phase: Phase::Intent,
        actions: capture_actions(&upper, &lower, &j, &changed)?,
        progress: None,
    };
    confirm_sources(dirs, policy, planned)?;
    for a in &changed {
        if a.kind == "hide" {
            if let Some(bytes) = &a.upper {
                let backup = Path::new("quarantine").join(&a.path).join(hash(bytes));
                state.backup(&backup, bytes)?;
                if state.data(&backup)?.as_ref() != Some(bytes) {
                    bail!("quarantine verification failed");
                }
            }
        }
    }
    guard.validate(dirs, client)?;
    inspect_objects(dirs, client, &batch)?;
    batch.progress = Some(create_progress(&state, &state_abs)?);
    super::validate_record(&j, &batch)?;
    j.preparation_batch = Some(batch.clone());
    save(&state, &j)?; // Full save 1: union intent and exact directory birth.
    guard.validate(dirs, client)?;
    inspect_objects(dirs, client, &batch)?;
    confirm_sources(dirs, policy, planned)?;
    let progress = batch
        .progress
        .as_ref()
        .context("lost native progress")?
        .clone();
    let directory =
        open_progress(&state, &state_abs, &progress, false)?.context("lost native progress")?;
    for (index, (action, planned)) in batch.actions.iter_mut().zip(changed).enumerate() {
        let PreparationAction::Native(a) = action else {
            bail!("mixed native batch");
        };
        guard.validate(dirs, client)?;
        validate_generation(
            dirs,
            client,
            &j.generation.clone().context("lost native generation")?,
        )?;
        open_progress(&state, &state_abs, &progress, false)?.context("lost native progress")?;
        verify_object(&upper, &a.path, &a.before)?;
        verify_object(&lower, &a.path, &a.lower)?;
        if a.kind == NativeKind::RecoverHidden {
            let mut verify = Mounted::new(dirs, client, &state_abs)?;
            if Scope::open(&verify.path)?.data(&a.path)?.is_some() {
                bail!("existing mask visibility conflict");
            }
            verify.unmount()?;
        } else {
            apply_native_action(dirs, client, &state_abs, planned, true)?;
        }
        sync_parents(&upper, &a.path)?;
        let result = object(&upper, &a.path)?;
        if !result_valid(a, &result) {
            bail!("native action result proof conflict");
        }
        // No completion is authoritative until this small receipt and its name
        // are durable. Failure here preserves an unproven result and refuses retry.
        a.completion = Some(persist_receipt(&directory, &progress, index, result)?);
    }
    finish(dirs, client, guard, j, batch)
}

fn verify_completed_visibility(
    dirs: &QumaDirs,
    client: u32,
    batch: &PreparationBatch,
) -> Result<()> {
    let completed = actions(batch)
        .filter(|a| a.completion.is_some())
        .collect::<Vec<_>>();
    if completed.is_empty() {
        return Ok(());
    }
    let mut verify = Mounted::new(dirs, client, &dirs.root.join(state_path(client)))?;
    let view = Scope::open(&verify.path)?;
    for a in completed {
        let bytes = view.data(&a.path)?;
        if a.kind == NativeKind::Restore {
            if bytes
                .as_ref()
                .is_none_or(|b| hash(b) != a.source_hash || b.len() as u64 != a.source_size)
            {
                bail!("recovered native restoration visibility conflict");
            }
        } else if bytes.is_some() {
            bail!("recovered native mask visibility conflict");
        }
    }
    drop(view);
    verify.unmount()
}

fn cleanup_progress(dirs: &QumaDirs, client: u32, batch: &PreparationBatch) -> Result<()> {
    let state_abs = dirs.root.join(state_path(client));
    let state = Scope::open(&state_abs)?;
    let progress = batch
        .progress
        .as_ref()
        .context("lost native cleanup proof")?;
    let Some(directory) = open_progress(&state, &state_abs, progress, true)? else {
        return Ok(());
    };
    // Validate every remaining file and all actual objects before deleting any.
    let mut checked = batch.clone();
    inspect_receipts(&directory, &mut checked)?;
    inspect_objects(dirs, client, &checked)?;
    for (index, a) in actions(&checked).enumerate() {
        let name = receipt_name(index);
        if directory.identity(&name)?.is_some() {
            let c = a
                .completion
                .as_ref()
                .context("unproven native cleanup file")?;
            if read_receipt(&directory, &name)?.0 != c.receipt {
                bail!("native cleanup file changed");
            }
            directory.dir.remove_file(&name)?;
        }
    }
    directory.sync()?;
    open_progress(&state, &state_abs, progress, true)?
        .context("native cleanup namespace disappeared")?;
    if directory.dir.entries()?.next().is_some() {
        bail!("native cleanup has unexpected metadata");
    }
    // Never recursive: unknown extras or changed names survive and block cleanup.
    state.dir.remove_dir(&progress.path)?;
    state.sync()
}

fn finish(
    dirs: &QumaDirs,
    client: u32,
    guard: &PreparationGuard,
    mut j: Journal,
    mut batch: PreparationBatch,
) -> Result<()> {
    guard.validate(dirs, client)?;
    let state_abs = dirs.root.join(state_path(client));
    let state = Scope::open(&state_abs)?;
    let progress = batch
        .progress
        .as_ref()
        .context("lost native completion namespace")?;
    if let Some(directory) =
        open_progress(&state, &state_abs, progress, batch.phase == Phase::Cleanup)?
    {
        inspect_receipts(&directory, &mut batch)?;
    }
    inspect_objects(dirs, client, &batch)?;
    if batch.phase == Phase::Intent {
        for a in actions(&batch) {
            if let Some(c) = &a.completion {
                j.entries
                    .insert(a.path.clone(), completed_entry(a, &c.result)?);
            }
        }
        batch.phase = Phase::Cleanup;
        j.preparation_batch = Some(batch.clone());
        super::validate_record(&j, &batch)?;
        save(&state, &j)?; // Full save 2: outcomes + exact metadata cleanup authority.
    }
    guard.validate(dirs, client)?;
    validate_generation(dirs, client, &batch.generation)?;
    cleanup_progress(dirs, client, &batch)?;
    guard.validate(dirs, client)?;
    validate_generation(dirs, client, &batch.generation)?;
    j.preparation_batch = None;
    save(&state, &j) // Full save 3: durably completed confined cleanup.
}

pub(super) fn recover(
    dirs: &QumaDirs,
    client: u32,
    guard: &PreparationGuard,
    j: Journal,
    batch: PreparationBatch,
) -> Result<()> {
    guard.validate(dirs, client)?;
    // Parent planning already preflighted current policy and every owned object;
    // all exact receipts/old objects have been inspected, not replayed.
    let mut batch = batch;
    let state_abs = dirs.root.join(state_path(client));
    let state = Scope::open(&state_abs)?;
    let progress = batch
        .progress
        .as_ref()
        .context("lost native recovery namespace")?;
    if let Some(directory) =
        open_progress(&state, &state_abs, progress, batch.phase == Phase::Cleanup)?
    {
        inspect_receipts(&directory, &mut batch)?;
    }
    inspect_objects(dirs, client, &batch)?;
    verify_completed_visibility(dirs, client, &batch)?;
    finish(dirs, client, guard, j, batch)
}
