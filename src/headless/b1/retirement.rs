use super::*;
use crate::headless::publication::{
    BootFence, PublicationWrite, RetirementWitness, SourceFact, SourceLayer, SourceProvenance,
    WriteIntent,
};
use anyhow::{bail, Context as _, Result};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::CString,
    fs::{self, File},
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::{Path, PathBuf},
};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
struct Unit {
    id: String,
    generation: String,
    certificate: String,
    entries: Vec<Entry>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct MoveRecord {
    source: PathBuf,
    quarantine: PathBuf,
    sha256: String,
    identity: crate::spt::scoped::PublicationIdentity,
    moved: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct RetirementProgress {
    schema: u32,
    operation: String,
    unit: String,
    generation: String,
    certificate: String,
    review_digest: String,
    phase: String,
    files: Vec<MoveRecord>,
}

fn certified_untracked_units(
    generation: &Generation,
    locators: &BTreeMap<PathBuf, String>,
    locator_roles: &BTreeMap<PathBuf, String>,
    tracked_destinations: &BTreeSet<PathBuf>,
) -> Result<Vec<Unit>> {
    let mut grouped: BTreeMap<(String, PathBuf), Vec<Entry>> = BTreeMap::new();
    for entry in &generation.files {
        if !matches!(entry.role.as_str(), "plugin" | "patcher") || entry.layer != 1 {
            continue;
        }
        relative(&entry.source)?;
        if tracked_destinations.contains(&entry.path)
            || locators.get(&entry.source) != Some(&entry.sha256)
            || locator_roles.get(&entry.source) != Some(&entry.role)
        {
            continue;
        }
        grouped
            .entry((entry.role.clone(), entry.source.clone()))
            .or_default()
            .push(entry.clone());
    }

    let mut result = Vec::with_capacity(grouped.len());
    for ((role, source), mut entries) in grouped {
        entries.sort_by(|left, right| left.path.cmp(&right.path));
        let id = digest(&serde_json::to_vec(&(
            "headless-retirement-unit-v1",
            &generation.lineage,
            generation.revision,
            &generation.certificate,
            &role,
            &source,
            &entries,
        ))?);
        result.push(Unit {
            id,
            generation: generation.id.clone(),
            certificate: generation.certificate.clone(),
            entries,
        });
    }
    Ok(result)
}

fn certified_units(dirs: &QumaDirs, generation: &Generation) -> Result<Vec<Unit>> {
    let prior = generation::prior(dirs)?.context("stored prior certification is missing")?;
    anyhow::ensure!(
        prior.stamp.lineage == generation.lineage && prior.stamp.revision == generation.revision,
        "stored certification does not match the desired generation"
    );
    let tracked = prior
        .tracked
        .values()
        .map(|fact| PathBuf::from(&fact.path))
        .collect();
    certified_untracked_units(generation, &prior.locators, &prior.locator_roles, &tracked)
}

fn review_digest(dirs: &QumaDirs, unit: &Unit) -> Result<String> {
    Ok(digest(&serde_json::to_vec(&(
        "quma-headless-retirement-review-v1",
        dirs.root.as_os_str(),
        unit,
    ))?))
}

fn find_unit(dirs: &QumaDirs, unit_id: &str) -> Result<(Generation, Unit, String)> {
    let generation = generation::desired(dirs)?.context("no certified desired generation")?;
    let unit = certified_units(dirs, &generation)?
        .into_iter()
        .find(|unit| unit.id == unit_id)
        .with_context(|| format!("unknown or ineligible retirement unit '{unit_id}'"))?;
    let review = review_digest(dirs, &unit)?;
    Ok((generation, unit, review))
}

/// Lists units from the stored certification only. Managed, bundle, default,
/// newly appeared, and changed-since-certification sources are not candidates.
pub(crate) fn units(dirs: &QumaDirs) -> Result<Vec<String>> {
    let Some(generation) = generation::desired(dirs)? else {
        return Ok(Vec::new());
    };
    Ok(certified_units(dirs, &generation)?
        .into_iter()
        .map(|unit| unit.id)
        .collect())
}

/// Non-mutating review of exact source identities and hashes.
pub(crate) fn preview(dirs: &QumaDirs, db: &Database, unit_id: &str) -> Result<serde_json::Value> {
    let (generation, unit, review) = find_unit(dirs, unit_id)?;
    ensure_source_state(db, &generation)?;
    let mut paths = Vec::with_capacity(unit.entries.len());
    for entry in &unit.entries {
        let (source, fact) = inspect_entry(dirs, entry)?;
        paths.push(serde_json::json!({
            "path": entry.source,
            "role": entry.role,
            "sha256": fact.sha256,
            "size": fact.size,
            "layer": "mod-overlay",
            "identity": fact.provenance,
            "destination": entry.path,
        }));
        let _ = source;
    }
    Ok(serde_json::json!({
        "unit": unit.id,
        "generation": generation.id,
        "certificate": generation.certificate,
        "paths": paths,
        "effects": ["changes the next certified headless publication", "changes the SPT mod source and player distribution"],
        "requirements": ["restore exact certified bytes if drifted", "SPT must be positively stopped and its mod backing unmounted"],
        "review_digest": review,
    }))
}

fn ensure_source_state(db: &Database, generation: &Generation) -> Result<()> {
    let state = db.headless_publication()?;
    anyhow::ensure!(
        state.stamp.lineage == generation.lineage
            && state.stamp.revision == generation.revision
            && state.active.is_none(),
        "desired certification is stale or publication is incomplete"
    );
    Ok(())
}

fn inspect_entry(dirs: &QumaDirs, entry: &Entry) -> Result<(PathBuf, SourceFact)> {
    anyhow::ensure!(
        entry.layer == 1,
        "retirement is allowed only from the mod overlay"
    );
    anyhow::ensure!(
        matches!(entry.role.as_str(), "plugin" | "patcher"),
        "managed and bundle sources cannot be retired by this operation"
    );
    relative(&entry.source)?;
    relative(&entry.path)?;
    let source = source_path(dirs, entry)?;
    let scope = crate::spt::scoped::ScopedDir::open(&dirs.mod_overlay())?;
    let mut file = scope.read_file_no_alias(&entry.source)?;
    let identity = crate::spt::scoped::PublicationIdentity::from_file(&file)?;
    let metadata = file.metadata()?;
    anyhow::ensure!(
        metadata.is_file() && metadata.nlink() == 1,
        "retirement source is not a singly-linked regular file"
    );
    let mut bytes = Vec::new();
    std::io::Read::read_to_end(&mut file, &mut bytes)?;
    anyhow::ensure!(
        bytes.len() as u64 == entry.size && digest(&bytes) == entry.sha256,
        "certified source changed: {}",
        entry.source.display()
    );

    // Refuse a source-layer fallback or an exposed game-base destination.
    for lower in [
        dirs.runtime_upper().join(&entry.source),
        dirs.spt_server.join(&entry.source),
    ] {
        if lower.exists() {
            bail!(
                "retirement would expose a lower source fallback: {}",
                entry.source.display()
            );
        }
    }
    if dirs.headless_base.join(&entry.path).exists() {
        bail!(
            "retirement would expose a lower game fallback: {}",
            entry.path.display()
        );
    }

    let fact = SourceFact {
        path: entry.source.to_string_lossy().into_owned(),
        sha256: Some(entry.sha256.clone()),
        size: Some(entry.size),
        present: true,
        provenance: SourceProvenance::Present {
            layer: SourceLayer::ModOverlay,
            identity: Some(identity),
        },
    };
    Ok((source, fact))
}

fn absent_fact(source: &SourceFact) -> SourceFact {
    SourceFact {
        path: source.path.clone(),
        sha256: None,
        size: None,
        present: false,
        provenance: SourceProvenance::Absent {
            layers: vec![
                SourceLayer::RuntimeUpper,
                SourceLayer::ModOverlay,
                SourceLayer::Installed,
            ],
        },
    }
}

fn verify_mod_overlay_unmounted(dirs: &QumaDirs) -> Result<()> {
    let root = fs::canonicalize(dirs.mod_overlay())?;
    let mountinfo = fs::read_to_string("/proc/self/mountinfo")?;
    for line in mountinfo.lines() {
        let Some(mountpoint) = line.split_whitespace().nth(4) else {
            continue;
        };
        let decoded = mountpoint
            .replace("\\040", " ")
            .replace("\\011", "\t")
            .replace("\\012", "\n")
            .replace("\\134", "\\");
        let mountpoint = Path::new(&decoded);
        if mountpoint == root || mountpoint.starts_with(&root) {
            bail!(
                "mod overlay has a mounted backing at {}",
                mountpoint.display()
            );
        }
    }
    Ok(())
}

fn check_quarantine_filesystem(dirs: &QumaDirs, sources: &[PathBuf]) -> Result<()> {
    let state_dev = dirs.root.metadata()?.dev();
    for source in sources {
        let source_dev = source
            .parent()
            .context("retirement source has no parent")?
            .metadata()?
            .dev();
        anyhow::ensure!(
            source_dev == state_dev,
            "retirement quarantine must share a filesystem with the source"
        );
    }
    Ok(())
}

fn rename_noreplace(source: &Path, destination: &Path) -> Result<()> {
    let source = CString::new(source.as_os_str().as_bytes())?;
    let destination = CString::new(destination.as_os_str().as_bytes())?;
    let result = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            libc::AT_FDCWD,
            source.as_ptr(),
            libc::AT_FDCWD,
            destination.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    if result != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(())
}

fn sync_parent(path: &Path) -> Result<()> {
    File::open(path.parent().context("path has no parent")?)?.sync_all()?;
    Ok(())
}

fn file_identity(path: &Path) -> Result<crate::spt::scoped::PublicationIdentity> {
    let parent = path.parent().context("source has no parent")?;
    let name = path.file_name().context("source has no name")?;
    let file = crate::spt::scoped::ScopedDir::open(parent)?.read_file_no_alias(Path::new(name))?;
    crate::spt::scoped::PublicationIdentity::from_file(&file)
}

/// Applies reviewed untracked file retirement using the existing source intent,
/// source witnesses, write fence, and conditional DB seal protocol.
pub(crate) async fn apply(
    dirs: &QumaDirs,
    config: &Config,
    manager: &ContainerManager,
    db: &Database,
    unit_id: &str,
    confirm: &str,
) -> Result<()> {
    let transition = crate::server_transition::acquire(dirs).await?;
    let guards = crate::headless::exclusions::lifecycle::acquire_all(dirs)?;
    let prepared =
        crate::server_transition::require_stopped_unmounted(transition, config, dirs, manager)
            .await?;
    verify_mod_overlay_unmounted(dirs)?;
    let transition = prepared.transition_guard();

    let (generation, unit, review) = find_unit(dirs, unit_id)?;
    anyhow::ensure!(
        confirm == review,
        "retirement review is stale; run --check again"
    );

    let mut before = Vec::with_capacity(unit.entries.len());
    let mut affected = Vec::with_capacity(unit.entries.len());
    let mut targets = Vec::with_capacity(unit.entries.len());
    for entry in &unit.entries {
        let (source, fact) = inspect_entry(dirs, entry)?;
        targets.push(source);
        affected.push(absent_fact(&fact));
        before.push(fact);
    }
    check_quarantine_filesystem(dirs, &targets)?;

    let operation = token();
    ensure_source_state(db, &generation)?;
    let state = db.headless_publication()?;
    let retirements = before
        .iter()
        .zip(&unit.entries)
        .map(|(fact, entry)| RetirementWitness {
            source_path: fact.path.clone(),
            prior_sha256: fact.sha256.clone().expect("present source has hash"),
            role: entry.role.clone(),
            reason: "operator-confirmed-certified-untracked-source".into(),
        })
        .collect();
    let intent = WriteIntent::new(
        &operation,
        Some(state.stamp.clone()),
        affected,
        Some(BootFence::Stopped),
    )
    .with_before(before)
    .with_retirements(retirements);
    let publication = PublicationWrite::begin(dirs, db, transition, intent)
        .context("begin untracked retirement")?;

    let quarantine_relative = PathBuf::from("headless-policy/retired")
        .join(&unit.id)
        .join(&operation);
    let quarantine = dirs.root.join(quarantine_relative);
    ensure_parent(quarantine.parent().context("quarantine parent missing")?)?;
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&quarantine)
        .context("reserve retirement quarantine")?;
    sync_parent(&quarantine)?;
    anyhow::ensure!(
        fs::metadata(&quarantine)?.dev()
            == targets[0]
                .parent()
                .context("source has no parent")?
                .metadata()?
                .dev(),
        "retirement quarantine must share a filesystem with the source"
    );
    let mut progress = RetirementProgress {
        schema: 1,
        operation: operation.clone(),
        unit: unit.id.clone(),
        generation: generation.id.clone(),
        certificate: generation.certificate.clone(),
        review_digest: review,
        phase: "moving".into(),
        files: targets
            .iter()
            .zip(&unit.entries)
            .enumerate()
            .map(|(n, (source, entry))| {
                Ok(MoveRecord {
                    source: source.clone(),
                    quarantine: quarantine.join(format!("{n:04}-{}", entry.sha256)),
                    sha256: entry.sha256.clone(),
                    identity: crate::spt::scoped::PublicationIdentity::from_file(
                        &crate::spt::scoped::ScopedDir::open(
                            source
                                .parent()
                                .context("missing retirement source parent")?,
                        )?
                        .read_file_no_alias(Path::new(
                            source.file_name().context("source has no name")?,
                        ))?,
                    )?,
                    moved: false,
                })
            })
            .collect::<Result<Vec<_>>>()?,
    };
    let progress_path = quarantine.join("progress.json");
    write_json(&progress_path, &progress)?;

    for index in 0..progress.files.len() {
        let record = &progress.files[index];
        anyhow::ensure!(
            !record.quarantine.exists(),
            "retirement destination already exists"
        );
        anyhow::ensure!(
            sha256(&record.source)? == record.sha256,
            "source drifted after retirement intent"
        );
        let current = file_identity(&record.source)?;
        anyhow::ensure!(
            current == record.identity,
            "source identity changed after retirement intent"
        );
        rename_noreplace(&record.source, &record.quarantine)?;
        anyhow::ensure!(
            sha256(&record.quarantine)? == record.sha256
                && file_identity(&record.quarantine)?.same_object(&record.identity),
            "quarantined source identity or hash mismatch"
        );
        sync_parent(&record.source)?;
        sync_parent(&record.quarantine)?;
        progress.files[index].moved = true;
        write_json(&progress_path, &progress)?;
    }
    progress.phase = "moved".into();
    write_json(&progress_path, &progress)?;

    let stamp = publication
        .seal(db, transition)
        .context("seal untracked retirement")?;
    progress.phase = format!("sealed:{}", stamp.revision);
    write_json(&progress_path, &progress)?;
    drop(guards);
    drop(prepared);
    Ok(())
}

#[cfg(test)]
#[path = "retirement/tests.rs"]
mod tests;
