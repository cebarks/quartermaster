//! Durable source publication intents, readiness certification, and recovery.
use crate::{
    db::Database,
    dirs::QumaDirs,
    headless::provisioning::inventory::{self, Boot, Facts, Observation, Source},
    server_transition::{PreparedUpdate, TransitionGuard},
};
use anyhow::{bail, Context, Result};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use sha2::{Digest as ShaDigest, Sha256};
use std::io::Read;
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
};

pub(crate) type Digest = [u8; 32];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Stamp {
    pub lineage: String,
    pub revision: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum BootFence {
    Previous(Boot),
    Stopped,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SourceState {
    pub stamp: Stamp,
    pub active: Option<String>,
    pub fence: Option<BootFence>,
    pub pending_fika_id: Option<String>,
    pub activated_fika_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SourceFact {
    pub path: String,
    pub sha256: Option<String>,
    pub size: Option<u64>,
    pub present: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct WriteIntent {
    pub id: String,
    pub predecessor: Option<Stamp>,
    pub affected: Vec<SourceFact>,
    pub boot_requirement: Option<BootFence>,
    pub target_id: String,
    pub target_kind: String,
}

impl WriteIntent {
    pub(crate) fn new(
        id: impl Into<String>,
        predecessor: Option<Stamp>,
        affected: Vec<SourceFact>,
        boot_requirement: Option<BootFence>,
    ) -> Self {
        let id = id.into();
        Self {
            target_id: id.clone(),
            id,
            predecessor,
            affected,
            boot_requirement,
            target_kind: "source".into(),
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct PublicationWrite {
    id: String,
    stage_path: PathBuf,
    final_path: PathBuf,
    dirs: QumaDirs,
}

impl PublicationWrite {
    pub(crate) fn begin(
        dirs: &QumaDirs,
        db: &Database,
        transition: &TransitionGuard,
        intent: WriteIntent,
    ) -> Result<Self> {
        transition.validate(dirs)?;
        validate_id(&intent.id)?;
        let paths = publication_paths(dirs, &intent.id);
        fs::create_dir_all(&paths.root).context("create publication intent directory")?;
        let stage_path = paths.stage;
        let final_path = paths.final_path;
        fs::create_dir(&stage_path).with_context(|| {
            format!("create isolated publication stage {}", stage_path.display())
        })?;
        sync_dir(&paths.root)?;
        db.begin_publication_intent(&intent, &stage_path, &final_path)?;
        write_intent_receipt(&stage_path, &intent)?;
        Ok(Self {
            id: intent.id,
            stage_path,
            final_path,
            dirs: dirs.clone(),
        })
    }

    pub(crate) fn id(&self) -> &str {
        &self.id
    }

    pub(crate) fn seal(self, db: &Database, transition: &TransitionGuard) -> Result<Stamp> {
        transition.validate(&self.dirs)?;
        if self.stage_path.exists() {
            sync_tree(&self.stage_path)?;
            if self.final_path.exists() {
                bail!("publication final object already exists");
            }
            fs::rename(&self.stage_path, &self.final_path)
                .context("promote publication stage without replacement")?;
            if let Some(parent) = self.final_path.parent() {
                sync_dir(parent)?;
            }
        }
        let intent = db
            .publication_intent(&self.id)?
            .context("publication intent disappeared before seal")?;
        verify_intent_evidence(&self.dirs, &intent)?;
        db.seal_publication_intent(&self.id)
            .context("seal publication intent")
    }
}

fn validate_id(id: &str) -> Result<()> {
    anyhow::ensure!(
        !id.is_empty()
            && id.len() <= 128
            && id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'),
        "invalid publication write ID"
    );
    Ok(())
}

struct PublicationPaths {
    root: PathBuf,
    stage: PathBuf,
    final_path: PathBuf,
}

fn publication_paths(dirs: &QumaDirs, id: &str) -> PublicationPaths {
    let root = dirs.staging_dir().join("headless-publication");
    PublicationPaths {
        stage: root.join(format!("{id}.stage")),
        final_path: root.join(format!("{id}.sealed")),
        root,
    }
}

fn write_intent_receipt(stage: &Path, intent: &WriteIntent) -> Result<()> {
    let path = stage.join("intent.json");
    let bytes = serde_json::to_vec(intent)?;
    let mut file = fs::File::create(&path)?;
    use std::io::Write;
    file.write_all(&bytes)?;
    file.sync_all()?;
    sync_dir(stage)
}

fn sync_tree(root: &Path) -> Result<()> {
    if !root.exists() {
        return Ok(());
    }
    for entry in fs::read_dir(root)? {
        let path = entry?.path();
        if path.is_dir() {
            sync_tree(&path)?;
        } else {
            fs::File::open(&path)?.sync_all()?;
        }
    }
    sync_dir(root)
}

fn sync_dir(path: &Path) -> Result<()> {
    fs::File::open(path)
        .with_context(|| format!("open {} for durability", path.display()))?
        .sync_all()
        .with_context(|| format!("sync {}", path.display()))
}

pub(crate) async fn capture(
    src: &Source<'_>,
    transition: &TransitionGuard,
) -> Result<CertifiedInput> {
    transition.validate(src.dirs)?;
    let (state, facts) = {
        let db = src.db.lock();
        (db.headless_publication()?, Facts::load(&db)?)
    };
    let observation = inventory::observe(src, facts).await?;
    transition.validate(src.dirs)?;
    let after = {
        let db = src.db.lock();
        db.headless_publication()?
    };
    anyhow::ensure!(
        state.stamp == after.stamp,
        "source changed during certification"
    );
    compare_prior_locators(
        &observation.facts.previous,
        &observed_locators(&observation),
        &observation.facts.sealed_removals,
    )?;
    let digest = digest_observation(&state.stamp, &observation)?;
    Ok(CertifiedInput {
        stamp: state.stamp,
        observation,
        digest,
    })
}

pub(crate) struct CertifiedInput {
    pub stamp: Stamp,
    pub observation: Observation,
    pub digest: Digest,
}

impl CertifiedInput {
    pub(crate) async fn capture(
        src: &Source<'_>,
        transition: &TransitionGuard,
    ) -> Result<CertifiedInput> {
        capture(src, transition).await
    }

    pub(crate) async fn revalidate(
        &self,
        src: &Source<'_>,
        transition: &TransitionGuard,
    ) -> Result<()> {
        transition.validate(src.dirs)?;
        let (state, facts) = {
            let db = src.db.lock();
            (db.headless_publication()?, Facts::load(&db)?)
        };
        anyhow::ensure!(
            state.stamp == self.stamp,
            "source stamp changed during revalidation"
        );
        let observation = inventory::observe(src, facts).await?;
        compare_prior_locators(
            &self.observation.facts.previous,
            &observed_locators(&observation),
            &self.observation.facts.sealed_removals,
        )?;
        let digest = digest_observation(&state.stamp, &observation)?;
        anyhow::ensure!(digest == self.digest, "certified source evidence changed");
        transition.validate(src.dirs)?;
        Ok(())
    }
}

/// Pure locator comparison used by capture and later generation certification.
pub(crate) fn compare_prior_locators(
    prior: &BTreeMap<PathBuf, String>,
    current: &BTreeMap<PathBuf, String>,
    sealed_removals: &BTreeMap<PathBuf, String>,
) -> Result<()> {
    for (path, digest) in prior {
        if current.get(path) != Some(digest) && sealed_removals.get(path) != Some(digest) {
            bail!(
                "previously certified source changed or disappeared without replacement/removal evidence: {}",
                path.display()
            );
        }
    }
    Ok(())
}

fn observed_locators(observation: &Observation) -> BTreeMap<PathBuf, String> {
    observation
        .witnesses
        .iter()
        .map(|w| (w.source.clone(), w.sha256.clone()))
        .collect()
}

fn digest_observation(stamp: &Stamp, observation: &Observation) -> Result<Digest> {
    let mut hasher = Sha256::new();
    frame(&mut hasher, b"quma-b1-source-certification-v1");
    frame(&mut hasher, stamp.lineage.as_bytes());
    frame(&mut hasher, &stamp.revision.to_le_bytes());
    frame(&mut hasher, observation.boot.id.as_bytes());
    frame(&mut hasher, observation.boot.started_at.as_bytes());
    for (path, hash) in observed_locators(observation) {
        frame(&mut hasher, path.to_string_lossy().as_bytes());
        frame(&mut hasher, hash.as_bytes());
    }
    for (path, file) in &observation.inventory.files {
        frame(&mut hasher, path.to_string_lossy().as_bytes());
        frame(&mut hasher, file.digest.as_bytes());
        frame(&mut hasher, &file.size.to_le_bytes());
    }
    for declaration in &observation.declarations {
        frame(&mut hasher, declaration.mod_path.as_bytes());
        frame(&mut hasher, declaration.key.as_bytes());
        frame(&mut hasher, &declaration.crc32.to_le_bytes());
        frame(&mut hasher, &declaration.size.to_le_bytes());
        frame(&mut hasher, declaration.sha256.as_bytes());
    }
    for (path, role) in &observation.roles {
        frame(&mut hasher, path.to_string_lossy().as_bytes());
        frame(&mut hasher, format!("{role:?}").as_bytes());
    }
    frame(
        &mut hasher,
        &[
            observation.complete as u8,
            observation.launch_eligible as u8,
        ],
    );
    Ok(hasher.finalize().into())
}

fn frame(hasher: &mut Sha256, bytes: &[u8]) {
    hasher.update((bytes.len() as u64).to_le_bytes());
    hasher.update(bytes);
}

pub(crate) fn verify_publication(
    dirs: &QumaDirs,
    db: &Mutex<Database>,
    transition: &TransitionGuard,
    id: &str,
) -> Result<Stamp> {
    transition.validate(dirs)?;
    validate_id(id)?;
    let intent = db
        .lock()
        .publication_intent(id)?
        .context("publication write is unresolved; restored evidence is unavailable")?;
    let stage = PathBuf::from(&intent.stage_path);
    let final_path = PathBuf::from(&intent.final_path);
    anyhow::ensure!(
        final_path.exists() && !stage.exists(),
        "publication evidence is unresolved; verify cannot recover files"
    );
    verify_intent_evidence(dirs, &intent)?;
    let db = db.lock();
    Ok(db.seal_publication_intent(id)?)
}

pub(crate) fn recover_write(
    dirs: &QumaDirs,
    db: &Mutex<Database>,
    ready: &PreparedUpdate,
    id: &str,
) -> Result<Stamp> {
    ready.validate(dirs)?;
    let transition = ready.retained_transition();
    transition.validate(dirs)?;
    let intent = db
        .lock()
        .publication_intent(id)?
        .context("publication write not found")?;
    let stage = PathBuf::from(&intent.stage_path);
    let final_path = PathBuf::from(&intent.final_path);
    if stage.exists() && !final_path.exists() {
        sync_tree(&stage)?;
        fs::rename(&stage, &final_path)?;
        if let Some(parent) = final_path.parent() {
            sync_dir(parent)?;
        }
    }
    anyhow::ensure!(
        final_path.exists(),
        "publication recovery evidence is partial or unresolved"
    );
    verify_intent_evidence(dirs, &intent)?;
    transition.validate(dirs)?;
    Ok(db.lock().seal_publication_intent(id)?)
}

fn verify_intent_evidence(
    dirs: &QumaDirs,
    intent: &crate::db::headless_publication::PublicationIntentRecord,
) -> Result<()> {
    let final_path = Path::new(&intent.final_path);
    let receipt = final_path.join("intent.json");
    let mut bytes = Vec::new();
    fs::File::open(&receipt)
        .with_context(|| format!("missing publication receipt {}", receipt.display()))?
        .read_to_end(&mut bytes)?;
    let recorded: WriteIntent =
        serde_json::from_slice(&bytes).context("invalid publication intent receipt")?;
    anyhow::ensure!(recorded.id == intent.id, "publication receipt ID mismatch");
    let affected: Vec<SourceFact> =
        serde_json::from_str(&intent.affected_facts).context("invalid publication source facts")?;
    for fact in affected {
        let relative = crate::spt::scoped::relative_path(&fact.path)?;
        let path = dirs.resolve_mod_file(relative.to_str().context("non-UTF8 source fact")?);
        if fact.present {
            let data = fs::read(&path)
                .with_context(|| format!("publication source is unavailable: {}", fact.path))?;
            let digest = format!("{:x}", Sha256::digest(&data));
            anyhow::ensure!(
                fact.sha256.as_deref() == Some(digest.as_str()),
                "publication source digest changed: {}",
                fact.path
            );
            anyhow::ensure!(
                fact.size == Some(data.len() as u64),
                "publication source size changed: {}",
                fact.path
            );
        } else {
            anyhow::ensure!(
                !path.exists(),
                "publication source unexpectedly exists: {}",
                fact.path
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
