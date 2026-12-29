//! Bounded journal intent/commit and exact-proof recovery for private preparation.
mod native;
use super::*;
pub(super) use native::{commit_exclusions, preflight_exclusions, project_pending_native};
use std::{collections::BTreeSet, ffi::CString, os::fd::AsRawFd};

#[derive(Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "kebab-case")]
enum Phase {
    Intent,
    Cleanup,
}

#[derive(Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "kebab-case")]
enum Outcome {
    Pending,
    Published,
    Discard,
}

#[derive(Clone, Serialize, Deserialize)]
struct ExpectedAbsent {
    upper: Identity,
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Install {
    path: PathBuf,
    stage: PathBuf,
    new: OwnedMaterialization,
    expected_absent: ExpectedAbsent,
    outcome: Outcome,
}

#[derive(Clone, Serialize, Deserialize)]
struct Replace {
    path: PathBuf,
    stage: PathBuf,
    old: OwnedMaterialization,
    new: OwnedMaterialization,
    outcome: Outcome,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
enum PreparationAction {
    Install(Install),
    Replace(Box<Replace>),
    Native(Box<native::NativeAction>),
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct PreparationBatch {
    version: u32,
    generation: Generation,
    phase: Phase,
    actions: Vec<PreparationAction>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    progress: Option<native::ProgressDirectory>,
}

impl PreparationBatch {
    fn installs(&self) -> impl Iterator<Item = &Install> {
        self.actions.iter().filter_map(|action| match action {
            PreparationAction::Install(install) => Some(install),
            PreparationAction::Replace(_) | PreparationAction::Native(_) => None,
        })
    }

    fn installs_mut(&mut self) -> impl Iterator<Item = &mut Install> {
        self.actions.iter_mut().filter_map(|action| match action {
            PreparationAction::Install(install) => Some(install),
            PreparationAction::Replace(_) | PreparationAction::Native(_) => None,
        })
    }

    fn replacements(&self) -> impl Iterator<Item = &Replace> {
        self.actions.iter().filter_map(|action| match action {
            PreparationAction::Replace(replace) => Some(replace.as_ref()),
            _ => None,
        })
    }

    fn replacements_mut(&mut self) -> impl Iterator<Item = &mut Replace> {
        self.actions.iter_mut().filter_map(|action| match action {
            PreparationAction::Replace(replace) => Some(replace.as_mut()),
            _ => None,
        })
    }

    fn placements(&self) -> impl Iterator<Item = (&PathBuf, &PathBuf, &OwnedMaterialization)> {
        self.actions.iter().filter_map(|action| match action {
            PreparationAction::Install(i) => Some((&i.path, &i.stage, &i.new)),
            PreparationAction::Replace(r) => Some((&r.path, &r.stage, &r.new)),
            PreparationAction::Native(_) => None,
        })
    }
}

pub(super) fn validate_record(j: &Journal, batch: &PreparationBatch) -> Result<()> {
    if j.version != 4
        || j.retiring.is_some()
        || j.generation.as_ref() != Some(&batch.generation)
        || batch.version != 1
        || batch.actions.is_empty()
    {
        bail!("inconsistent private preparation batch generation");
    }
    if batch.progress.is_some() {
        return native::validate_record(j, batch);
    }
    if batch
        .actions
        .iter()
        .any(|a| matches!(a, PreparationAction::Native(_)))
    {
        bail!("native preparation action has no progress namespace");
    }
    let record = j
        .materializations
        .as_ref()
        .context("missing materialization record")?;
    let mut paths = BTreeSet::new();
    let mut stages = BTreeSet::new();
    for install in batch.installs() {
        let text = install.path.to_str().context("non UTF8 batch path")?;
        let stage = install.stage.to_str().context("non UTF8 batch stage")?;
        if relative_path(text)? != install.path
            || !materializable(&install.path)
            || install.stage.components().count() != 1
            || relative_path(stage)? != install.stage
            || !stage.starts_with(".quma-preparation-")
            || !install.new.valid()
            || install.expected_absent.upper != batch.generation.upper
            || !paths.insert(&install.path)
            || !stages.insert(&install.stage)
            || j.entries.contains_key(&install.path)
        {
            bail!("malformed or overlapping private preparation batch");
        }
        let existing = record.files.get(&install.path);
        match (&batch.phase, &install.outcome) {
            (Phase::Intent, Outcome::Pending) | (Phase::Cleanup, Outcome::Discard)
                if existing.is_none() => {}
            (Phase::Cleanup, Outcome::Published) if existing == Some(&install.new) => {}
            _ => bail!("inconsistent private preparation batch ownership"),
        }
    }
    for replace in batch.replacements() {
        let text = replace.path.to_str().context("non UTF8 batch path")?;
        let stage = replace.stage.to_str().context("non UTF8 batch stage")?;
        if relative_path(text)? != replace.path
            || !materializable(&replace.path)
            || replace.stage.components().count() != 1
            || relative_path(stage)? != replace.stage
            || !stage.starts_with(".quma-preparation-")
            || !replace.old.valid()
            || !replace.new.valid()
            || replace.old == replace.new
            || !paths.insert(&replace.path)
            || !stages.insert(&replace.stage)
            || j.entries.contains_key(&replace.path)
        {
            bail!("malformed or overlapping private replacement batch");
        }
        let existing = record.files.get(&replace.path);
        match (&batch.phase, &replace.outcome) {
            (Phase::Intent, Outcome::Pending) if existing == Some(&replace.old) => {}
            (Phase::Cleanup, Outcome::Published) if existing == Some(&replace.new) => {}
            _ => bail!("inconsistent private replacement batch ownership"),
        }
    }
    // Path ordering is component-wise, so every ancestor precedes its first
    // descendant. Similarly prefixed sibling filenames are not containment.
    let mut previous: Option<&PathBuf> = None;
    for path in paths {
        if previous.is_some_and(|parent| path.starts_with(parent)) {
            bail!("malformed or overlapping private preparation batch");
        }
        previous = Some(path);
    }
    Ok(())
}

fn state(dirs: &QumaDirs, client: u32) -> Result<Scope> {
    let root = Scope::open(&dirs.root)?;
    let relative = state_path(client);
    root.validate(&relative)?;
    root.dir.create_dir_all(&relative)?;
    root.dir
        .open_dir("headless-policy")?
        .open(".")?
        .sync_all()?;
    root.sync()?;
    let state = Scope::open(&dirs.root.join(relative))?;
    super::super::private_metadata(&state.dir.dir_metadata()?.into(), false)?;
    Ok(state)
}

fn validate_generation(dirs: &QumaDirs, client: u32, expected: &Generation) -> Result<()> {
    if &generation(dirs, client)? != expected {
        bail!("private preparation batch generation changed");
    }
    refuse_busy(dirs, client)
}

fn absent(upper: &Scope, path: &Path) -> Result<()> {
    upper.validate(path)?;
    if upper.identity(path)?.is_some() || upper.scoped.blocks_lower_layer(path)? {
        bail!(
            "private creation destination is no longer unmasked/absent: {}",
            path.display()
        );
    }
    Ok(())
}

fn sync_parents(upper: &Scope, path: &Path) -> Result<()> {
    for parent in path
        .ancestors()
        .skip(1)
        .filter(|p| !p.as_os_str().is_empty())
    {
        upper.dir.open_dir(parent)?.open(".")?.sync_all()?;
    }
    upper.sync()
}

/// Atomic no-replace movement keeps one link throughout a crash; hard-link then
/// unlink would need a second, explicitly proven two-name recovery outcome.
fn publish(upper: &Scope, install: &Install) -> Result<()> {
    upper.validate(&install.stage)?;
    absent(upper, &install.path)?;
    let parent = install.path.parent().context("missing creation parent")?;
    upper.dir.create_dir_all(parent)?;
    upper.validate(&install.path)?;
    install.new.verify_full(&upper.scoped, &install.stage)?;
    let stage = CString::new(install.stage.as_os_str().as_encoded_bytes())?;
    let destination = CString::new(install.path.as_os_str().as_encoded_bytes())?;
    // SAFETY: both relative names were checked for aliases and confinement, both
    // are NUL-terminated, and the bound upper directory descriptor remains live.
    if unsafe {
        libc::renameat2(
            upper.dir.as_raw_fd(),
            stage.as_ptr(),
            upper.dir.as_raw_fd(),
            destination.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    } != 0
    {
        return Err(std::io::Error::last_os_error())
            .context("cannot publish new private materialization");
    }
    sync_parents(upper, &install.path)?;
    install.new.verify_full(&upper.scoped, &install.path)
}

/// Atomic replacement unlinks only the fully proven old incarnation; the staged
/// inode and its token become the destination without writing through old links.
fn publish_replace(upper: &Scope, replace: &Replace) -> Result<()> {
    upper.validate(&replace.stage)?;
    upper.validate(&replace.path)?;
    replace.new.verify_full(&upper.scoped, &replace.stage)?;
    replace.old.verify_full(&upper.scoped, &replace.path)?;
    let stage = CString::new(replace.stage.as_os_str().as_encoded_bytes())?;
    let destination = CString::new(replace.path.as_os_str().as_encoded_bytes())?;
    // SAFETY: canonical confined names and live bound directory descriptors,
    // exactly as for Install, but flags=0 intentionally replaces the old name.
    if unsafe {
        libc::renameat2(
            upper.dir.as_raw_fd(),
            stage.as_ptr(),
            upper.dir.as_raw_fd(),
            destination.as_ptr(),
            0,
        )
    } != 0
    {
        return Err(std::io::Error::last_os_error())
            .context("cannot replace owned private materialization");
    }
    sync_parents(upper, &replace.path)?;
    replace.new.verify_full(&upper.scoped, &replace.path)
}

pub(super) fn commit_installs(
    dirs: &QumaDirs,
    policy: &PolicySnapshot,
    client: u32,
    guard: &PreparationGuard,
    staged: &[(
        PathBuf,
        PathBuf,
        OwnedMaterialization,
        Option<OwnedMaterialization>,
    )],
    inventory_paths: &[PathBuf],
    confirm_sources: impl Fn() -> Result<()>,
) -> Result<()> {
    if staged.is_empty() {
        return Ok(());
    }
    guard.validate(dirs, client)?;
    // Recheck effective v4 prerequisites before allocating policy state or
    // binding generation proof, even when the loaded journal is still v3.
    let (mut j, planned) = plan_install_activation(dirs, policy, client)?;
    let upper = Scope::open(&dirs.headless_upper(client))?;
    for (path, stage, new, old) in staged {
        if let Some(old) = old {
            old.verify_full(&upper.scoped, path)?;
        } else {
            absent(&upper, path)?;
        }
        new.verify_full(&upper.scoped, stage)?;
    }
    confirm_sources()?;
    let state = state(dirs, client)?;
    if j.generation.is_none() {
        j.generation = Some(proof::initialize_generation(dirs, client)?);
    }
    let bound = j
        .generation
        .clone()
        .context("missing creation generation")?;
    validate_generation(dirs, client, &bound)?;
    let batch = PreparationBatch {
        version: 1,
        generation: bound.clone(),
        phase: Phase::Intent,
        progress: None,
        actions: staged
            .iter()
            .map(|(path, stage, new, old)| {
                if let Some(old) = old {
                    PreparationAction::Replace(Box::new(Replace {
                        path: path.clone(),
                        stage: stage.clone(),
                        old: old.clone(),
                        new: new.clone(),
                        outcome: Outcome::Pending,
                    }))
                } else {
                    PreparationAction::Install(Install {
                        path: path.clone(),
                        stage: stage.clone(),
                        new: new.clone(),
                        expected_absent: ExpectedAbsent {
                            upper: bound.upper.clone(),
                        },
                        outcome: Outcome::Pending,
                    })
                }
            })
            .collect(),
    };
    validate_record(&j, &batch)?;
    j.preparation_batch = Some(batch.clone());
    native::preflight_exclusions(dirs, policy, client, &j, &planned, inventory_paths)?;
    // Save 1: all exact stages and prior absence/ownership proofs are durable
    // before the first destination can acquire its new incarnation.
    upper.sync()?;
    save(&state, &j)?;
    #[cfg(test)]
    crate::headless::exclusions::test_support::creation_intent::after_save(dirs, client)?;
    guard.validate(dirs, client)?;
    validate_generation(dirs, client, &bound)?;
    // Reconfirm the whole changed-source set AFTER durable intent too. A staged
    // snapshot cannot authorize publication after a source confinement/byte race.
    confirm_sources()?;
    for install in batch.installs() {
        absent(&upper, &install.path)?;
        install.new.verify_full(&upper.scoped, &install.stage)?;
    }
    for replace in batch.replacements() {
        replace.old.verify_full(&upper.scoped, &replace.path)?;
        replace.new.verify_full(&upper.scoped, &replace.stage)?;
    }
    for action in &batch.actions {
        guard.validate(dirs, client)?;
        validate_generation(dirs, client, &bound)?;
        match action {
            PreparationAction::Install(install) => publish(&upper, install)?,
            PreparationAction::Replace(replace) => publish_replace(&upper, replace)?,
            PreparationAction::Native(_) => bail!("mixed native placement batch"),
        }
    }
    for (path, _, new) in batch.placements() {
        new.verify_full(&upper.scoped, path)?;
        j.materializations
            .as_mut()
            .context("lost materializations")?
            .files
            .insert(path.clone(), new.clone());
    }
    guard.validate(dirs, client)?;
    validate_generation(dirs, client, &bound)?;
    j.preparation_batch = None;
    // Save 2: all stages have been consumed and directory names synced. Receipt
    // publication is later and cannot strand the creation authority in memory.
    save(&state, &j)
}

/// Recovery never guesses whether an old destination should be replaced. Only
/// the exact new incarnation proves that the recorded publication took place.
fn inspect_replacement(upper: &Scope, replace: &Replace, phase: &Phase) -> Result<()> {
    if !matches!(
        (phase, &replace.outcome),
        (Phase::Intent, Outcome::Pending) | (Phase::Cleanup, Outcome::Published)
    ) {
        bail!("inconsistent private replacement recovery outcome");
    }
    upper.validate(&replace.path)?;
    upper.validate(&replace.stage)?;
    replace.new.verify_full(&upper.scoped, &replace.path)?;
    if upper.identity(&replace.stage)?.is_some() {
        replace.new.verify_full(&upper.scoped, &replace.stage)?;
    }
    Ok(())
}

/// Let whole-policy preflight inspect a pending new incarnation without checking
/// it against the old record. The journal is not projected or saved here.
pub(super) fn verify_pending_replacement(j: &Journal, upper: &Scope, path: &Path) -> Result<bool> {
    let Some(batch) = &j.preparation_batch else {
        return Ok(false);
    };
    let Some(replace) = batch.replacements().find(|replace| replace.path == path) else {
        return Ok(false);
    };
    inspect_replacement(upper, replace, &batch.phase)?;
    Ok(true)
}

fn inspect_materializations(
    dirs: &QumaDirs,
    policy: &PolicySnapshot,
    client: u32,
    inventory_paths: &[PathBuf],
) -> Result<Option<(Journal, PreparationBatch)>> {
    let root = Scope::open(&dirs.root)?;
    if load(&root, client)?.preparation_batch.is_none() {
        return Ok(None);
    }
    // Pending names need exact recorded stage/destination proofs before they can
    // participate in current-inventory preflight. This inspection never saves.
    let (j, _) = plan_inner(dirs, policy, client, true, false, inventory_paths)?;
    let mut batch = j.preparation_batch.clone().context("lost pending batch")?;
    if batch.progress.is_some() {
        // plan_inner has already inspected the entire native receipt namespace,
        // projected exact results, and preflighted current exclusion prerequisites.
        return Ok(Some((j, batch)));
    }
    validate_record(&j, &batch)?;
    validate_generation(dirs, client, &batch.generation)?;
    let upper = Scope::open(&dirs.headless_upper(client))?;
    let phase = batch.phase.clone();
    for install in batch.installs_mut() {
        upper.validate(&install.stage)?;
        upper.validate(&install.path)?;
        let stage = upper.identity(&install.stage)?.is_some();
        let destination = upper.identity(&install.path)?.is_some();
        if stage {
            install.new.verify_full(&upper.scoped, &install.stage)?;
        }
        if destination {
            install.new.verify_full(&upper.scoped, &install.path)?;
        } else {
            absent(&upper, &install.path)?;
        }
        match (&phase, &install.outcome, stage, destination) {
            (Phase::Intent, Outcome::Pending, true, false) => install.outcome = Outcome::Discard,
            (Phase::Intent, Outcome::Pending, false, true) => install.outcome = Outcome::Published,
            (Phase::Cleanup, Outcome::Discard, _, false)
            | (Phase::Cleanup, Outcome::Published, false, true) => {}
            _ => bail!("private preparation batch stage/destination proof conflict"),
        }
    }
    for replace in batch.replacements_mut() {
        inspect_replacement(&upper, replace, &phase)?;
        replace.outcome = Outcome::Published;
    }
    Ok(Some((j, batch)))
}

/// Project only exactly proven pending publications into read-only ownership
/// preflight. Ordinary orphan/missing-record checks still cover every other path.
pub(crate) fn provisioning_recovery_preflight<'a>(
    dirs: &QumaDirs,
    policy: &PolicySnapshot,
    client: u32,
    inventory_paths: impl Iterator<Item = &'a PathBuf>,
) -> Result<(BTreeSet<PathBuf>, BTreeSet<PathBuf>)> {
    let inventory_paths = inventory_paths.cloned().collect::<Vec<_>>();
    let Some((mut j, batch)) = inspect_materializations(dirs, policy, client, &inventory_paths)?
    else {
        return Ok((
            provisioning_preflight(dirs, policy, client, inventory_paths.iter())?,
            BTreeSet::new(),
        ));
    };
    let mut recovery_paths = native::paths(&batch);
    for install in batch.installs() {
        recovery_paths.insert(install.path.clone());
        if install.outcome == Outcome::Published {
            j.materializations
                .as_mut()
                .context("lost materializations")?
                .files
                .insert(install.path.clone(), install.new.clone());
        }
    }
    for replace in batch.replacements() {
        recovery_paths.insert(replace.path.clone());
        j.materializations
            .as_mut()
            .context("lost materializations")?
            .files
            .insert(replace.path.clone(), replace.new.clone());
    }
    let protected = provisioning_paths(dirs, policy, client, inventory_paths.iter(), &j)?;
    Ok((protected, recovery_paths))
}

/// Offline exclusion reconciliation has no whole current inventory. It may
/// finish native progress after policy preflight, but must not bypass the
/// provisioning worker's source/seed checks for a pending owned Install.
pub(super) fn recover_exclusions(
    dirs: &QumaDirs,
    policy: &PolicySnapshot,
    client: u32,
    guard: &PreparationGuard,
) -> Result<()> {
    guard.validate(dirs, client)?;
    let j = load(&Scope::open(&dirs.root)?, client)?;
    match j.preparation_batch.as_ref() {
        Some(batch) if batch.progress.is_some() => {
            recover_materializations(dirs, policy, client, guard)
        }
        Some(_) => bail!("private owned Install incomplete; guarded inventory recovery required"),
        None => Ok(()),
    }
}

pub(crate) fn recover_materializations(
    dirs: &QumaDirs,
    policy: &PolicySnapshot,
    client: u32,
    guard: &PreparationGuard,
) -> Result<()> {
    guard.validate(dirs, client)?;
    // Reinspect after the caller's whole-current-inventory/source preflight;
    // never turn the earlier read-only projection into mutation authority.
    let Some((mut j, mut batch)) = inspect_materializations(dirs, policy, client, &[])? else {
        return Ok(());
    };
    if batch.progress.is_some() {
        return native::recover(dirs, client, guard, j, batch);
    }
    let upper = Scope::open(&dirs.headless_upper(client))?;
    let state = state(dirs, client)?;
    guard.validate(dirs, client)?;
    validate_generation(dirs, client, &batch.generation)?;
    let mut cleanup = batch.installs().any(|i| i.outcome == Outcome::Discard);
    for replace in batch.replacements() {
        cleanup |= upper.identity(&replace.stage)?.is_some();
    }
    if batch.phase == Phase::Intent {
        for install in batch.installs() {
            if install.outcome == Outcome::Published {
                // This is durable creation intent plus its EXACT resulting file,
                // never a matching receipt, presented token, or new adoption.
                j.materializations
                    .as_mut()
                    .context("lost materializations")?
                    .files
                    .insert(install.path.clone(), install.new.clone());
            }
        }
        for replace in batch.replacements() {
            j.materializations
                .as_mut()
                .context("lost materializations")?
                .files
                .insert(replace.path.clone(), replace.new.clone());
        }
        if cleanup {
            // Recovery never replays unused stages, even for the same revision.
            // Bind their cleanup before unlink so interruption during cleanup is
            // distinguishable from unexplained loss during pending publication.
            batch.phase = Phase::Cleanup;
            j.preparation_batch = Some(batch.clone());
            validate_record(&j, &batch)?;
            save(&state, &j)?;
        }
    }
    for install in batch.installs() {
        guard.validate(dirs, client)?;
        validate_generation(dirs, client, &batch.generation)?;
        if install.outcome == Outcome::Discard {
            absent(&upper, &install.path)?;
            if upper.identity(&install.stage)?.is_some() {
                install.new.verify_full(&upper.scoped, &install.stage)?;
                upper.dir.remove_file(&install.stage)?;
            }
        } else {
            install.new.verify_full(&upper.scoped, &install.path)?;
            sync_parents(&upper, &install.path)?;
        }
    }
    for replace in batch.replacements() {
        guard.validate(dirs, client)?;
        validate_generation(dirs, client, &batch.generation)?;
        replace.new.verify_full(&upper.scoped, &replace.path)?;
        if upper.identity(&replace.stage)?.is_some() {
            replace.new.verify_full(&upper.scoped, &replace.stage)?;
            upper.dir.remove_file(&replace.stage)?;
        }
        sync_parents(&upper, &replace.path)?;
    }
    upper.sync()?;
    guard.validate(dirs, client)?;
    validate_generation(dirs, client, &batch.generation)?;
    j.preparation_batch = None;
    // One save for published-only recovery, two including proven unused cleanup;
    // a retry already in Cleanup needs only this completion save.
    save(&state, &j)
}
