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
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::Arc,
};

use crate::spt::scoped::{PublicationIdentity, ScopedDir};

pub(crate) type Digest = [u8; 32];

#[cfg(test)]
thread_local! {
    static BEFORE_FENCE_CLEARANCE: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) fn set_before_fence_clearance(action: impl FnOnce() + 'static) {
    BEFORE_FENCE_CLEARANCE.with(|slot| *slot.borrow_mut() = Some(Box::new(action)));
}

#[cfg(test)]
fn before_fence_clearance() {
    BEFORE_FENCE_CLEARANCE.with(|slot| {
        if let Some(action) = slot.borrow_mut().take() {
            action();
        }
    });
}

#[cfg(not(test))]
fn before_fence_clearance() {}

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
    pub active_kind: Option<String>,
    pub fence: Option<BootFence>,
    pub pending_fika_id: Option<String>,
    pub activated_fika_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum SourceLayer {
    Disabled,
    RuntimeUpper,
    ModOverlay,
    Installed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum SourceProvenance {
    Present {
        layer: SourceLayer,
        identity: Option<PublicationIdentity>,
    },
    Absent {
        layers: Vec<SourceLayer>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SourceFact {
    pub path: String,
    pub sha256: Option<String>,
    pub size: Option<u64>,
    pub present: bool,
    pub provenance: SourceProvenance,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct MetadataFile {
    pub path: String,
    pub hash: Option<String>,
    pub size: Option<i64>,
    pub source: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct MetadataOwner {
    pub kind: String,
    pub id: Option<i64>,
    pub forge_id: Option<i64>,
    pub forge_version_id: Option<i64>,
    pub parent_mod_id: Option<i64>,
    #[serde(default)]
    pub parent_forge_id: Option<i64>,
    pub name: String,
    pub slug: Option<String>,
    pub version: String,
    pub disabled: bool,
    pub source: Option<String>,
    pub source_url: Option<String>,
    pub guid: Option<String>,
    pub group_id: Option<i64>,
    pub mod_version_constraint: Option<String>,
    pub files: Vec<MetadataFile>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum MetadataState {
    Unchecked,
    Unrelated,
    Absent(MetadataOwner),
    Present(MetadataOwner),
    /// An exact canonical owner set used by multi-owner publications such as
    /// full-backup restore. The set is authoritative, not a best-effort list.
    Owners(Vec<MetadataOwner>),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PendingUpdateIntent {
    pub owner_id: i64,
    pub version_id: i64,
    pub version: String,
    pub new_file_paths: String,
    pub old_file_paths: String,
    pub item_type: String,
    pub forge_addon_id: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct MetadataEvidence {
    pub before: MetadataState,
    pub after: MetadataState,
}

impl MetadataEvidence {
    pub(crate) fn unchecked() -> Self {
        Self {
            before: MetadataState::Unchecked,
            after: MetadataState::Unchecked,
        }
    }

    pub(crate) fn new(before: MetadataState, after: MetadataState) -> Self {
        Self { before, after }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct RetirementWitness {
    pub source_path: String,
    pub prior_sha256: String,
    pub role: String,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct InstallStage {
    name: String,
    identity: PublicationIdentity,
}

impl InstallStage {
    pub(crate) fn capture(dirs: &QumaDirs, staging: &Path) -> Result<Self> {
        let name = staging
            .strip_prefix(dirs.staging_dir())?
            .to_str()
            .context("install stage name is not UTF-8")?
            .to_owned();
        let scope = install_stage_scope(dirs, &name)?;
        let staging_root = dirs.staging_dir();
        ScopedDir::open(&staging_root)?.sync_all()?;
        ScopedDir::open(
            staging_root
                .parent()
                .context("staging root has no parent")?,
        )?
        .sync_all()?;
        ScopedDir::open(&dirs.root)?.sync_all()?;
        Ok(Self {
            name,
            identity: scope.identity()?,
        })
    }

    pub(crate) fn verify(&self, dirs: &QumaDirs) -> Result<()> {
        let scope = install_stage_scope(dirs, &self.name)?;
        anyhow::ensure!(
            scope.identity()?.same_object(&self.identity),
            "recorded install stage identity changed; preserve evidence and do not adopt its replacement"
        );
        Ok(())
    }

    fn validate_name(&self) -> Result<()> {
        validate_install_stage_name(&self.name)
    }
}

fn validate_install_stage_name(name: &str) -> Result<()> {
    anyhow::ensure!(
        !name.is_empty()
            && name != "."
            && name != ".."
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b)),
        "unsafe install stage reference; preserve evidence without following the reference"
    );
    Ok(())
}

fn install_stage_scope(dirs: &QumaDirs, name: &str) -> Result<ScopedDir> {
    validate_install_stage_name(name)?;
    let staging = dirs.staging_dir();
    let relative = staging.strip_prefix(&dirs.root)?;
    let root = ScopedDir::open(&dirs.root)?;
    root.require_unaliased_directories(relative)?;
    let mut ancestor = dirs.root.clone();
    check_install_directory(&ancestor, 0o022)?;
    for component in relative.components() {
        ancestor.push(component.as_os_str());
        check_install_directory(&ancestor, 0o022)?;
    }
    let parent = root.child(relative)?;
    parent.require_unaliased_directories(Path::new(name))?;
    let stage = parent.child(Path::new(name))?;
    check_install_directory(&staging.join(name), 0o077)?;
    stage.verify_identity()?;
    Ok(stage)
}

fn check_install_directory(path: &Path, forbidden_mode: u32) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    let metadata = std::fs::symlink_metadata(path)?;
    // SAFETY: geteuid has no arguments or memory preconditions.
    anyhow::ensure!(
        metadata.is_dir()
            && !metadata.file_type().is_symlink()
            && metadata.uid() == unsafe { libc::geteuid() }
            && metadata.mode() & forbidden_mode == 0,
        "unsupported install staging directory ownership/permissions; preserve evidence and review the local directory permissions"
    );
    Ok(())
}

/// Shared install errors can reach HTTP task results, including full chains.
/// Paths are available only through the explicit local-operator diagnostic.
pub(crate) struct InstallRecoveryRequired {
    id: String,
    operator_message: String,
    _cause: anyhow::Error,
}

impl InstallRecoveryRequired {
    pub(crate) fn operator_message(&self) -> &str {
        &self.operator_message
    }

    #[cfg(test)]
    pub(crate) fn original_error(&self) -> &anyhow::Error {
        &self._cause
    }
}

impl std::fmt::Display for InstallRecoveryRequired {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "publication {} is unresolved; preserve evidence, stop the server, and run quma headless verify-publication {} locally for recovery guidance; do not retry or clear the intent",
            self.id, self.id
        )
    }
}

impl std::fmt::Debug for InstallRecoveryRequired {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(self, f)
    }
}

// Deliberately no source(): alternate anyhow formatting is also sent to HTTP clients.
impl std::error::Error for InstallRecoveryRequired {}

fn recovery_required(
    dirs: &QumaDirs,
    id: &str,
    install_stage: Option<&InstallStage>,
    cause: anyhow::Error,
) -> InstallRecoveryRequired {
    let paths = publication_paths(dirs, id);
    let staging = match install_stage {
        Some(stage) => format!("recorded install stage {}", dirs.staging_dir().join(&stage.name).display()),
        None => "legacy/unrecorded install stage: no authenticated location is available; do not guess or adopt another staging directory".into(),
    };
    InstallRecoveryRequired {
        id: id.to_owned(),
        operator_message: format!(
            "publication {id} evidence is missing, mismatched, or ambiguous; preserve the intent and all files. Receipt evidence: {} or {}; {staging}; destination layer: {}. Stop the server and keep writers stopped. Review the authenticated receipt and restore one complete recorded file AND metadata state (old or new), including required absences; do not clear the intent or infer missing evidence. Then run quma headless verify-publication {id}. Verification never repairs or moves files automatically.",
            paths.stage.join("intent.json").display(),
            paths.final_path.join("intent.json").display(),
            dirs.mod_overlay().display(),
        ),
        _cause: cause,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct WriteIntent {
    pub id: String,
    pub predecessor: Option<Stamp>,
    pub before: Vec<SourceFact>,
    pub affected: Vec<SourceFact>,
    pub metadata: MetadataEvidence,
    pub retirements: Vec<RetirementWitness>,
    pub boot_requirement: Option<BootFence>,
    pub target_id: String,
    pub target_kind: String,
    #[serde(default)]
    pub pending_update: Option<PendingUpdateIntent>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub install_stage: Option<InstallStage>,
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
            before: Vec::new(),
            affected,
            metadata: MetadataEvidence::unchecked(),
            retirements: Vec::new(),
            boot_requirement,
            target_kind: "source".into(),
            pending_update: None,
            install_stage: None,
        }
    }

    pub(crate) fn with_before(mut self, before: Vec<SourceFact>) -> Self {
        self.before = before;
        self
    }

    pub(crate) fn with_retirements(mut self, retirements: Vec<RetirementWitness>) -> Self {
        self.retirements = retirements;
        self
    }

    pub(crate) fn with_metadata(mut self, metadata: MetadataEvidence) -> Self {
        self.metadata = metadata;
        self
    }

    pub(crate) fn with_pending_update(mut self, pending: PendingUpdateIntent) -> Self {
        self.pending_update = Some(pending);
        self
    }
}

#[derive(Debug, Clone)]
pub(crate) struct PublicationWrite {
    id: String,
    stage_path: PathBuf,
    final_path: PathBuf,
    dirs: QumaDirs,
    install_stage: Option<InstallStage>,
}

impl PublicationWrite {
    pub(crate) fn begin(
        dirs: &QumaDirs,
        db: &Database,
        transition: &TransitionGuard,
        mut intent: WriteIntent,
    ) -> Result<Self> {
        transition.validate(dirs)?;
        validate_write_id(&intent.id)?;
        anyhow::ensure!(
            !intent.affected.is_empty(),
            "publication intent must contain affected source evidence"
        );
        if !intent.before.is_empty() {
            validate_fact_set(&intent.before, true)?;
        }
        validate_fact_set(&intent.affected, false)?;
        if let Some(stage) = &intent.install_stage {
            stage.verify(dirs)?;
        }
        for witness in &intent.retirements {
            let matching = intent.before.iter().find(|fact| {
                fact.present
                    && fact.path == witness.source_path
                    && fact.sha256.as_deref() == Some(witness.prior_sha256.as_str())
            });
            anyhow::ensure!(
                matching.is_some(),
                "retirement witness is not bound to old evidence"
            );
        }
        let current = db.headless_publication()?;
        if intent.predecessor.is_none() {
            intent.predecessor = Some(current.stamp);
        }
        if intent.boot_requirement.is_none() {
            intent.boot_requirement = current.fence;
        }
        let paths = publication_paths(dirs, &intent.id);
        let root_scope = ScopedDir::open(&dirs.root)?;
        root_scope.ensure_private_dir(Path::new("headless-policy"))?;
        let policy_scope = root_scope.child(Path::new("headless-policy"))?;
        policy_scope.ensure_private_dir(Path::new("publication"))?;
        let publication_root = policy_scope.child(Path::new("publication"))?;
        let stage_name = paths
            .stage
            .file_name()
            .context("publication stage has no name")?;
        publication_root
            .create_dir(Path::new(stage_name))
            .with_context(|| {
                format!(
                    "create isolated publication stage {}",
                    paths.stage.display()
                )
            })?;
        let stage_path = paths.stage;
        let final_path = paths.final_path;
        verify_source_facts(dirs, &intent.before)?;
        write_intent_receipt(&stage_path, &intent)?;
        let stage_scope = ScopedDir::open(&paths.root)?.child(Path::new(
            stage_path
                .file_name()
                .context("publication stage has no name")?,
        ))?;
        let stage_identity = serde_json::to_string(&stage_scope.identity()?)?;
        let mut receipt = stage_scope.read_file(Path::new("intent.json"))?;
        let receipt_identity = PublicationIdentity::from_file(&receipt)?;
        let mut receipt_bytes = Vec::new();
        receipt.read_to_end(&mut receipt_bytes)?;
        let receipt_sha256 = format!("{:x}", Sha256::digest(&receipt_bytes));
        sync_dir(&paths.root)?;
        db.begin_publication_intent(
            &intent,
            &stage_path,
            &final_path,
            &stage_identity,
            &serde_json::to_string(&receipt_identity)?,
            &receipt_sha256,
        )?;
        Ok(Self {
            id: intent.id,
            stage_path,
            final_path,
            dirs: dirs.clone(),
            install_stage: intent.install_stage,
        })
    }

    pub(crate) fn id(&self) -> &str {
        &self.id
    }

    pub(crate) fn install_failure(&self, cause: anyhow::Error) -> anyhow::Error {
        recovery_required(&self.dirs, &self.id, self.install_stage.as_ref(), cause).into()
    }

    pub(crate) fn seal(self, db: &Database, transition: &TransitionGuard) -> Result<Stamp> {
        transition.validate(&self.dirs)?;
        let intent = db
            .publication_intent(&self.id)?
            .context("publication intent disappeared before seal")?;
        let state = db.headless_publication()?;
        anyhow::ensure!(
            state.active.as_deref() == Some(intent.target_id.as_str())
                && state.active_kind.as_deref() == Some(intent.target_kind.as_str()),
            "publication active state does not match its durable intent"
        );
        db.validate_publication_metadata(&intent.metadata_after)?;
        if publication_object_exists(&self.dirs, &self.stage_path)? {
            if publication_object_exists(&self.dirs, &self.final_path)? {
                bail!("publication stage and final objects both exist; preserve both for recovery");
            }
            verify_intent_evidence_at(&self.dirs, &intent, &self.stage_path)?;
            sync_tree(&self.stage_path)?;
            rename_noreplace(&self.stage_path, &self.final_path)
                .context("promote publication stage without replacement")?;
            if let Some(parent) = self.final_path.parent() {
                sync_dir(parent)?;
            }
        }
        let final_facts = verify_intent_evidence(&self.dirs, &intent)?;
        db.seal_publication_intent(
            &intent,
            &serde_json::to_string(&final_facts)?,
            &intent.retirements,
            &serde_json::from_str(&intent.metadata_after)?,
        )
        .context("seal publication intent")
    }
}

pub(crate) fn validate_write_id(id: &str) -> Result<()> {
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
    let root = dirs.headless_policy_publication_dir();
    PublicationPaths {
        stage: root.join(format!("{id}.stage")),
        final_path: root.join(format!("{id}.sealed")),
        root,
    }
}

fn publication_object_exists(dirs: &QumaDirs, object: &Path) -> Result<bool> {
    let root = dirs.headless_policy_publication_dir();
    let scope = ScopedDir::open(&root)?;
    let name = object
        .file_name()
        .context("publication object has no name")?;
    Ok(scope
        .entry_type(Path::new(name))?
        .is_some_and(|kind| kind.is_dir()))
}

fn write_intent_receipt(stage: &Path, intent: &WriteIntent) -> Result<()> {
    let bytes = serde_json::to_vec(intent)?;
    let scope = ScopedDir::open(stage)?;
    let mut file = scope.create_new_file(Path::new("intent.json"))?;
    use std::io::Write;
    file.write_all(&bytes)?;
    file.sync_all()?;
    scope.sync_all()
}

fn sync_tree(root: &Path) -> Result<()> {
    ScopedDir::open(root)?.sync_tree()
}

fn sync_dir(path: &Path) -> Result<()> {
    ScopedDir::open(path)
        .with_context(|| format!("open {} for durability", path.display()))?
        .sync_all()
        .with_context(|| format!("sync {}", path.display()))
}

fn rename_noreplace(from: &Path, to: &Path) -> Result<()> {
    let parent = from.parent().context("publication stage has no parent")?;
    anyhow::ensure!(
        to.parent() == Some(parent),
        "publication objects have different parents"
    );
    let scope = ScopedDir::open(parent)?;
    let from = Path::new(from.file_name().context("publication stage has no name")?);
    let to = Path::new(to.file_name().context("publication final has no name")?);
    scope.rename_noreplace(from, to)
}

pub(crate) async fn capture(
    src: &Source<'_>,
    transition: &Arc<TransitionGuard>,
) -> Result<CertifiedInput> {
    capture_with_prior(src, transition, None).await
}

pub(crate) async fn capture_with_prior(
    src: &Source<'_>,
    transition: &Arc<TransitionGuard>,
    prior: Option<&PriorCertification>,
) -> Result<CertifiedInput> {
    transition.validate(src.dirs)?;
    let (state, facts) = certification_snapshot(src.db, prior)?;
    let observation = inventory::observe_retained(src, facts, Some(Arc::clone(transition))).await?;
    assess_observation(&state, &observation)?;
    transition.validate(src.dirs)?;
    let (after, after_facts) = certification_snapshot(src.db, prior)?;
    anyhow::ensure!(
        same_certification_state(&state, &after) && observation.facts.same_metadata(&after_facts),
        "source state or metadata changed or became dirty during certification"
    );
    compare_prior_observation(&observation)?;
    let digest = digest_observation(&state, &observation)?;
    if let Some(fence) = &state.fence {
        transition.validate(src.dirs)?;
        before_fence_clearance();
        let cleared = src.db.lock().clear_boot_fence(&state.stamp, fence)?;
        anyhow::ensure!(cleared, "boot fence changed before conditional clearance");
    }
    Ok(CertifiedInput {
        stamp: state.stamp,
        observation,
        digest,
        prior: prior.cloned(),
        fence_evidence: state.fence,
    })
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PriorCertification {
    pub stamp: Stamp,
    pub locators: BTreeMap<PathBuf, String>,
    pub locator_roles: BTreeMap<PathBuf, String>,
    #[serde(with = "owner_key_map")]
    pub owners: BTreeMap<inventory::OwnerKey, inventory::OwnerFact>,
    #[serde(with = "owner_key_map")]
    pub owner_metadata: BTreeMap<inventory::OwnerKey, inventory::OwnerMetadata>,
    pub tracked: BTreeMap<PathBuf, inventory::TrackedFact>,
}

mod owner_key_map {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    use std::collections::BTreeMap;

    pub(super) fn serialize<K, V, S>(map: &BTreeMap<K, V>, serializer: S) -> Result<S::Ok, S::Error>
    where
        K: Serialize + Ord,
        V: Serialize,
        S: Serializer,
    {
        map.iter().collect::<Vec<_>>().serialize(serializer)
    }

    pub(super) fn deserialize<'de, K, V, D>(deserializer: D) -> Result<BTreeMap<K, V>, D::Error>
    where
        K: Deserialize<'de> + Ord,
        V: Deserialize<'de>,
        D: Deserializer<'de>,
    {
        let entries = Vec::<(K, V)>::deserialize(deserializer)?;
        let mut map = BTreeMap::new();
        for (key, value) in entries {
            if map.insert(key, value).is_some() {
                return Err(serde::de::Error::custom(
                    "duplicate owner key in prior certification",
                ));
            }
        }
        Ok(map)
    }
}

impl PriorCertification {
    pub(crate) fn from_certified(certified: &CertifiedInput) -> Self {
        Self {
            stamp: certified.stamp.clone(),
            locators: observed_locators(&certified.observation),
            locator_roles: observed_locator_roles(&certified.observation),
            owners: certified.observation.facts.owners.clone(),
            owner_metadata: certified.observation.facts.owner_metadata.clone(),
            tracked: certified
                .observation
                .facts
                .tracked
                .iter()
                .map(|item| (PathBuf::from(&item.path), item.clone()))
                .collect(),
        }
    }
}

pub(crate) fn diagnostic_snapshot(
    db: &Mutex<Database>,
    prior: Option<&PriorCertification>,
) -> Result<(SourceState, Facts, Option<String>)> {
    read_certification_snapshot(db, prior)
}

fn certification_snapshot(
    db: &Mutex<Database>,
    prior: Option<&PriorCertification>,
) -> Result<(SourceState, Facts)> {
    let (state, facts, dirty) = read_certification_snapshot(db, prior)?;
    anyhow::ensure!(dirty.is_none(), "{}", dirty.unwrap_or_default());
    Ok((state, facts))
}

fn read_certification_snapshot(
    db: &Mutex<Database>,
    prior: Option<&PriorCertification>,
) -> Result<(SourceState, Facts, Option<String>)> {
    let db = db.lock();
    let (state, mut facts, retirements, dirty) = db.read_snapshot(|| {
        let state = db.headless_publication()?;
        let dirty = db.certification_dirty_reason()?;
        let facts = inventory::load_in_snapshot(&db).map_err(|error| {
            rusqlite::Error::ToSqlConversionFailure(Box::new(std::io::Error::other(
                error.to_string(),
            )))
        })?;
        let retirements = match prior {
            Some(prior) => db.headless_retirements_since(
                &prior.stamp.lineage,
                prior.stamp.revision,
                state.stamp.revision,
            )?,
            None => Vec::new(),
        };
        Ok((state, facts, retirements, dirty))
    })?;
    if let Some(prior) = prior {
        anyhow::ensure!(
            prior.stamp.lineage == state.stamp.lineage,
            "prior certification lineage changed"
        );
        anyhow::ensure!(
            prior.stamp.revision <= state.stamp.revision,
            "source database revision rolled back below prior certification"
        );
        facts.previous = prior.locators.clone();
        facts.previous_roles = prior.locator_roles.clone();
        facts.history_interval = Some((
            state.stamp.lineage.clone(),
            prior.stamp.revision,
            state.stamp.revision,
        ));
        facts.prior_owner_metadata = prior.owner_metadata.clone();
        facts.prior_owners = prior.owners.clone();
        facts.prior_tracked = prior.tracked.clone();
        facts.retirement_evidence = retirements;
        let active_claims: BTreeSet<_> = facts
            .tracked
            .iter()
            .filter(|item| !item.pending && facts.enabled(item))
            .map(|item| PathBuf::from(&item.path))
            .collect();
        facts.sealed_removals = facts
            .retirement_evidence
            .iter()
            .filter_map(|item| {
                let path = PathBuf::from(&item.path);
                let prior_hash = prior.locators.get(&path)?;
                let prior_role = prior.locator_roles.get(&path)?;
                (item.sha256 == *prior_hash
                    && item.role == *prior_role
                    && !active_claims.contains(&path))
                .then_some((path, item.sha256.clone()))
            })
            .collect();
    }
    Ok((state, facts, dirty.map(str::to_owned)))
}

fn same_certification_state(before: &SourceState, after: &SourceState) -> bool {
    before.stamp == after.stamp
        && before.active == after.active
        && before.active_kind == after.active_kind
        && before.fence == after.fence
        && before.activated_fika_id == after.activated_fika_id
}

fn compare_prior_observation(observation: &Observation) -> Result<()> {
    let current = observed_locators(observation);
    let expected_roles = &observation.facts.previous_roles;
    let interval = observation.facts.history_interval.as_ref();
    let retired_bytes: BTreeSet<_> = observation
        .facts
        .retirement_evidence
        .iter()
        .filter_map(|proof| {
            interval.and_then(|(lineage, after, through)| {
                (proof.lineage == *lineage
                    && proof.sealed_revision > *after
                    && proof.sealed_revision <= *through)
                    .then(|| (PathBuf::from(&proof.path), proof.sha256.clone()))
            })
        })
        .collect();
    let valid_retirements: BTreeSet<_> = observation
        .facts
        .retirement_evidence
        .iter()
        .filter_map(|proof| {
            interval.and_then(|(lineage, after, through)| {
                (proof.lineage == *lineage
                    && proof.sealed_revision > *after
                    && proof.sealed_revision <= *through
                    && !proof.reason.is_empty())
                .then(|| {
                    (
                        PathBuf::from(&proof.path),
                        proof.sha256.clone(),
                        proof.role.clone(),
                    )
                })
            })
        })
        .collect();
    let changed_registrations: BTreeSet<_> = observation
        .facts
        .tracked
        .iter()
        .filter(|item| !item.pending)
        .filter(|item| {
            let path = PathBuf::from(&item.path);
            observation.facts.prior_owner_metadata.get(&item.owner)
                != observation.facts.owner_metadata.get(&item.owner)
                || observation.facts.prior_tracked.get(&path) != Some(item)
        })
        .map(|item| PathBuf::from(&item.path))
        .collect();
    let declared_replacements: BTreeSet<_> = observation
        .declarations
        .iter()
        .map(|declaration| (declaration.source.clone(), declaration.sha256.clone()))
        .collect();
    for (path, old_hash) in &observation.facts.previous {
        let retirement = expected_roles.get(path).is_some_and(|role| {
            valid_retirements.contains(&(path.clone(), old_hash.clone(), role.clone()))
        });
        match current.get(path) {
            None if retirement => {}
            None => bail!("previously certified source disappeared without an interval-bound retirement proof: {}", path.display()),
            Some(hash) if hash == old_hash && retired_bytes.contains(&(path.clone(), old_hash.clone())) => bail!("retired source reappeared with its prior bytes: {}", path.display()),
            Some(hash) if hash == old_hash => {}
            Some(hash)
                if changed_registrations.contains(path)
                    || declared_replacements.contains(&(path.clone(), hash.clone())) => {}
            Some(_) => bail!("previously certified source changed without a verified replacement proof: {}", path.display()),
        }
    }
    Ok(())
}

pub(crate) fn next_write_id(prefix: &str) -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos());
    format!("{prefix}-{}-{nanos}", std::process::id())
}

pub(crate) fn source_fact_from_file_at_layer(
    dirs: &QumaDirs,
    layer: SourceLayer,
    relative: &str,
) -> Result<SourceFact> {
    let root = layer_root(dirs, &layer);
    let relative_path = crate::spt::scoped::relative_path(relative)?;
    verify_effective_layer(dirs, &layer, &relative_path)?;
    source_fact_from_root_file(&root, relative, layer)
}

pub(crate) fn source_fact_from_root_file(
    root: &Path,
    relative: &str,
    layer: SourceLayer,
) -> Result<SourceFact> {
    let relative = crate::spt::scoped::relative_path(relative)?;
    let scope =
        ScopedDir::open(root).with_context(|| format!("open source layer {}", root.display()))?;
    let identity = scope
        .overlay_file_metadata(&relative)?
        .context("source fact is absent or masked")?;
    let mut file = scope.read_file_no_alias(&relative)?;
    let before = PublicationIdentity::from_file(&file)?;
    anyhow::ensure!(
        before == identity,
        "source fact changed while it was opened"
    );
    let mut data = Vec::new();
    file.read_to_end(&mut data)?;
    anyhow::ensure!(
        PublicationIdentity::from_file(&file)? == identity,
        "source fact changed while it was read"
    );
    Ok(SourceFact {
        path: relative.to_string_lossy().into_owned(),
        sha256: Some(format!("{:x}", Sha256::digest(&data))),
        size: Some(data.len() as u64),
        present: true,
        provenance: SourceProvenance::Present {
            layer,
            identity: Some(identity),
        },
    })
}

pub(crate) fn source_fact_from_staged_file(
    root: &Path,
    relative: &str,
    layer: SourceLayer,
) -> Result<SourceFact> {
    let mut fact = source_fact_from_root_file(root, relative, layer)?;
    if let SourceProvenance::Present { identity, .. } = &mut fact.provenance {
        *identity = None;
    }
    Ok(fact)
}

pub(crate) fn source_fact_from_bytes_at_layer(
    relative: &str,
    layer: SourceLayer,
    data: &[u8],
) -> SourceFact {
    SourceFact {
        path: relative.to_owned(),
        sha256: Some(format!("{:x}", Sha256::digest(data))),
        size: Some(data.len() as u64),
        present: true,
        provenance: SourceProvenance::Present {
            layer,
            identity: None,
        },
    }
}

pub(crate) fn source_fact_absent(relative: &str) -> SourceFact {
    SourceFact {
        path: relative.to_owned(),
        sha256: None,
        size: None,
        present: false,
        provenance: SourceProvenance::Absent {
            layers: vec![
                SourceLayer::Disabled,
                SourceLayer::RuntimeUpper,
                SourceLayer::ModOverlay,
                SourceLayer::Installed,
            ],
        },
    }
}

pub(crate) fn retarget_source_facts(facts: &[SourceFact], layer: SourceLayer) -> Vec<SourceFact> {
    facts
        .iter()
        .cloned()
        .map(|mut fact| {
            if fact.present {
                fact.provenance = SourceProvenance::Present {
                    layer: layer.clone(),
                    identity: None,
                };
            }
            fact
        })
        .collect()
}

fn layer_root(dirs: &QumaDirs, layer: &SourceLayer) -> PathBuf {
    match layer {
        SourceLayer::Disabled => dirs.disabled_dir(),
        SourceLayer::RuntimeUpper => dirs.runtime_upper(),
        SourceLayer::ModOverlay => dirs.mod_overlay(),
        SourceLayer::Installed => dirs.spt_server.clone(),
    }
}

fn higher_layers(layer: &SourceLayer) -> Vec<SourceLayer> {
    match layer {
        SourceLayer::RuntimeUpper | SourceLayer::Disabled => Vec::new(),
        SourceLayer::ModOverlay => vec![SourceLayer::RuntimeUpper],
        SourceLayer::Installed => vec![SourceLayer::RuntimeUpper, SourceLayer::ModOverlay],
    }
}

fn is_not_found(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<std::io::Error>()
        .is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound)
}

fn verify_effective_layer(dirs: &QumaDirs, layer: &SourceLayer, relative: &Path) -> Result<()> {
    for higher in higher_layers(layer) {
        let root = layer_root(dirs, &higher);
        let scope = match ScopedDir::open(&root) {
            Ok(scope) => scope,
            Err(error) if is_not_found(&error) => continue,
            Err(error) => return Err(error),
        };
        match scope.overlay_file_metadata(relative) {
            Ok(Some(_)) => bail!("publication source is obscured by a higher layer"),
            Ok(None) => {
                if scope.blocks_lower_layer(relative)? {
                    bail!("publication source is masked by a higher layer");
                }
            }
            Err(error) if is_not_found(&error) => {
                if scope.blocks_lower_layer(relative)? {
                    bail!("publication source is masked by a higher layer");
                }
            }
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

pub(crate) struct CertifiedInput {
    pub stamp: Stamp,
    pub observation: Observation,
    pub digest: Digest,
    pub prior: Option<PriorCertification>,
    pub fence_evidence: Option<BootFence>,
}

impl CertifiedInput {
    pub(crate) async fn capture(
        src: &Source<'_>,
        transition: &Arc<TransitionGuard>,
    ) -> Result<CertifiedInput> {
        capture(src, transition).await
    }

    pub(crate) async fn revalidate(
        &self,
        src: &Source<'_>,
        transition: &Arc<TransitionGuard>,
    ) -> Result<()> {
        transition.validate(src.dirs)?;
        let (state, facts) = certification_snapshot(src.db, self.prior.as_ref())?;
        anyhow::ensure!(
            state.stamp == self.stamp,
            "source stamp changed during revalidation"
        );
        let observation =
            inventory::observe_retained(src, facts, Some(Arc::clone(transition))).await?;
        assess_observation(&state, &observation)?;
        if let Some(fence) = &self.fence_evidence {
            anyhow::ensure!(
                state.fence.is_none(),
                "a new boot fence blocks revalidation"
            );
            assess_fence(fence, &observation.boot)?;
        }
        compare_prior_observation(&observation)?;
        let digest_state = SourceState {
            fence: self.fence_evidence.clone(),
            ..state.clone()
        };
        let digest = digest_observation(&digest_state, &observation)?;
        anyhow::ensure!(digest == self.digest, "certified source evidence changed");
        transition.validate(src.dirs)?;
        let (after, after_facts) = certification_snapshot(src.db, self.prior.as_ref())?;
        anyhow::ensure!(
            same_certification_state(&state, &after)
                && observation.facts.same_metadata(&after_facts),
            "source state or metadata changed during revalidation"
        );
        if let Some(fence) = &state.fence {
            let cleared = src.db.lock().clear_boot_fence(&state.stamp, fence)?;
            anyhow::ensure!(cleared, "boot fence changed before conditional clearance");
        }
        Ok(())
    }
}

pub(crate) fn diagnostic_verdict(
    src: &Source<'_>,
    before: &SourceState,
    observation: &Observation,
) -> Result<crate::headless::provisioning::PublicationDiagnosis> {
    diagnostic_verdict_with_prior(src, before, observation, None)
}

pub(crate) fn diagnostic_verdict_with_prior(
    src: &Source<'_>,
    before: &SourceState,
    observation: &Observation,
    prior: Option<&PriorCertification>,
) -> Result<crate::headless::provisioning::PublicationDiagnosis> {
    let mut diagnosis = crate::headless::provisioning::PublicationDiagnosis::from(observation);
    let (after_state, after_facts, dirty) = diagnostic_snapshot(src.db, prior)?;
    if let Some(reason) = dirty {
        diagnosis.unavailable.push(reason);
    }
    if !same_certification_state(before, &after_state)
        || !observation.facts.same_metadata(&after_facts)
    {
        diagnosis
            .unavailable
            .push("source changed during full check".into());
    }
    for verdict in [
        assess_observation(before, observation),
        compare_prior_observation(observation),
    ] {
        if let Err(error) = verdict {
            diagnosis.unavailable.push(error.to_string());
        }
    }
    if !diagnosis.unavailable.is_empty() {
        diagnosis.complete = false;
        diagnosis.launch_eligible = false;
    }
    diagnosis.unavailable.sort();
    diagnosis.unavailable.dedup();
    Ok(diagnosis)
}

fn assess_observation(state: &SourceState, observation: &Observation) -> Result<()> {
    anyhow::ensure!(state.active.is_none(), "source publication is still active");
    anyhow::ensure!(
        observation.complete,
        "source observation is incomplete: missing={}, unavailable={}",
        observation.missing_keys.join(", "),
        observation.unavailable.join(", ")
    );
    if let Some(fence) = &state.fence {
        assess_fence(fence, &observation.boot)?;
    }
    Ok(())
}

fn assess_fence(fence: &BootFence, boot: &Boot) -> Result<()> {
    match fence {
        BootFence::Previous(previous) => anyhow::ensure!(
            boot != previous,
            "source boot fence has not been satisfied by a distinct server boot"
        ),
        BootFence::Stopped => anyhow::ensure!(
            !boot.id.is_empty() && !boot.started_at.is_empty(),
            "stopped source fence requires a verified ready server boot"
        ),
    }
    Ok(())
}

/// Pure locator comparison used by capture and later generation certification.
pub(crate) fn compare_prior_locators(
    prior: &BTreeMap<PathBuf, String>,
    current: &BTreeMap<PathBuf, String>,
    sealed_removals: &BTreeMap<PathBuf, String>,
) -> Result<()> {
    compare_prior_locators_with_replacements(prior, current, sealed_removals, &BTreeMap::new())
}

fn compare_prior_locators_with_replacements(
    prior: &BTreeMap<PathBuf, String>,
    current: &BTreeMap<PathBuf, String>,
    sealed_removals: &BTreeMap<PathBuf, String>,
    replacements: &BTreeMap<PathBuf, String>,
) -> Result<()> {
    for (path, digest) in prior {
        match (current.get(path), sealed_removals.get(path), replacements.get(path)) {
            (Some(current_hash), Some(retired_hash), _) if current_hash == retired_hash => {
                bail!("retired source reappeared with its prior bytes: {}", path.display());
            }
            (Some(current_hash), _, Some(replacement_hash)) if current_hash == replacement_hash && current_hash != digest => {}
            (Some(current_hash), _, _) if current_hash == digest => {}
            (None, Some(retired_hash), _) if retired_hash == digest => {}
            _ => bail!(
                "previously certified source changed or disappeared without replacement/removal evidence: {}",
                path.display()
            ),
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

fn observed_locator_roles(observation: &Observation) -> BTreeMap<PathBuf, String> {
    let mut roles = BTreeMap::new();
    for witness in &observation.witnesses {
        let role = if observation
            .declarations
            .iter()
            .any(|declaration| declaration.source == witness.source)
        {
            "bundle"
        } else {
            inventory::locator_role(&witness.source)
        };
        roles.insert(witness.source.clone(), role.to_owned());
    }
    roles
}

pub(crate) fn digest_observation(state: &SourceState, observation: &Observation) -> Result<Digest> {
    let mut h = Sha256::new();
    frame(&mut h, b"quma-b1-source-certification-v2");
    frame(&mut h, state.stamp.lineage.as_bytes());
    frame(&mut h, &state.stamp.revision.to_le_bytes());
    frame(
        &mut h,
        state.activated_fika_id.as_deref().unwrap_or("").as_bytes(),
    );
    // A staged candidate does not replace the currently active Fika bytes.
    frame_fence(&mut h, state.fence.as_ref());
    frame(&mut h, observation.layout.as_bytes());
    frame(&mut h, observation.spt_version.as_bytes());
    frame(&mut h, observation.eft_version.as_bytes());
    frame(&mut h, observation.boot.id.as_bytes());
    frame(&mut h, observation.boot.started_at.as_bytes());
    for (name, value) in &observation.loaded {
        frame(&mut h, b"loaded-mod");
        frame(&mut h, name.as_bytes());
        frame_json(&mut h, value);
    }
    for (key, owner) in &observation.facts.owners {
        frame(&mut h, b"owner");
        frame_owner_key(&mut h, *key);
        frame_option_i64(
            &mut h,
            owner.parent.map(|p| match p {
                inventory::OwnerKey::Mod(id) | inventory::OwnerKey::Addon(id) => id,
            }),
        );
        frame(
            &mut h,
            &[owner.parent.map_or(0, |p| match p {
                inventory::OwnerKey::Mod(_) => 1,
                inventory::OwnerKey::Addon(_) => 2,
            })],
        );
        frame(&mut h, &[owner.enabled as u8, owner.excluded as u8]);
        frame_option_i64(&mut h, owner.group);
    }
    for (key, metadata) in &observation.facts.owner_metadata {
        frame(&mut h, b"owner-metadata");
        frame_owner_key(&mut h, *key);
        frame_option_i64(&mut h, metadata.forge_id);
        frame_option_i64(&mut h, metadata.forge_version_id);
        frame(&mut h, metadata.name.as_bytes());
        frame_option_str(&mut h, metadata.slug.as_deref());
        frame(&mut h, metadata.version.as_bytes());
        frame(&mut h, metadata.installed_at.as_bytes());
        frame_option_str(&mut h, metadata.updated_at.as_deref());
        frame_option_str(&mut h, metadata.source.as_deref());
        frame_option_str(&mut h, metadata.source_url.as_deref());
        frame_option_str(&mut h, metadata.guid.as_deref());
        frame_option_str(&mut h, metadata.mod_version_constraint.as_deref());
    }
    for (id, (name, slug, tier, excluded)) in &observation.facts.groups {
        frame(&mut h, b"group");
        frame(&mut h, &id.to_le_bytes());
        frame(&mut h, name.as_bytes());
        frame(&mut h, slug.as_bytes());
        frame(&mut h, tier.as_bytes());
        frame(&mut h, &[*excluded as u8]);
    }
    for tracked in &observation.facts.tracked {
        frame(&mut h, b"tracked-file");
        frame(&mut h, &tracked.id.to_le_bytes());
        frame(&mut h, tracked.path.as_bytes());
        frame_owner_key(&mut h, tracked.owner);
        frame_option_str(&mut h, tracked.hash.as_deref());
        frame_option_i64(&mut h, tracked.size);
        frame(&mut h, &[tracked.pending as u8]);
        frame(&mut h, tracked.source.as_bytes());
    }
    for dependency in &observation.facts.dependencies {
        frame(&mut h, b"dependency");
        frame(&mut h, &dependency.0.to_le_bytes());
        frame_option_i64(&mut h, dependency.1);
        frame_option_i64(&mut h, dependency.2);
        frame_option_str(&mut h, dependency.3.as_deref());
        frame_option_str(&mut h, dependency.4.as_deref());
    }
    if let Some((lineage, after, through)) = &observation.facts.history_interval {
        frame(&mut h, b"history-interval");
        frame(&mut h, lineage.as_bytes());
        frame(&mut h, &after.to_le_bytes());
        frame(&mut h, &through.to_le_bytes());
    }
    for (key, fact) in &observation.facts.prior_owners {
        frame(&mut h, b"prior-owner-policy");
        frame_owner_key(&mut h, *key);
        if let Some(parent) = fact.parent {
            frame(&mut h, &[1]);
            frame_owner_key(&mut h, parent);
        } else {
            frame(&mut h, &[0]);
        }
        frame(&mut h, &[fact.enabled as u8, fact.excluded as u8]);
        frame_option_i64(&mut h, fact.group);
    }
    for (key, owner) in &observation.facts.prior_owner_metadata {
        frame(&mut h, b"prior-owner-metadata");
        frame_owner_key(&mut h, *key);
        frame(&mut h, owner.name.as_bytes());
        frame_option_str(&mut h, owner.slug.as_deref());
        frame(&mut h, owner.version.as_bytes());
        frame_option_i64(&mut h, owner.forge_id);
        frame_option_i64(&mut h, owner.forge_version_id);
        frame(&mut h, owner.installed_at.as_bytes());
        frame_option_str(&mut h, owner.updated_at.as_deref());
        frame_option_str(&mut h, owner.source.as_deref());
        frame_option_str(&mut h, owner.source_url.as_deref());
        frame_option_str(&mut h, owner.guid.as_deref());
        frame_option_str(&mut h, owner.mod_version_constraint.as_deref());
    }
    for (path, tracked) in &observation.facts.prior_tracked {
        frame(&mut h, b"prior-tracked-locator");
        frame_path(&mut h, path)?;
        frame(&mut h, &tracked.id.to_le_bytes());
        frame_owner_key(&mut h, tracked.owner);
        frame_option_str(&mut h, tracked.hash.as_deref());
        frame_option_i64(&mut h, tracked.size);
        frame(&mut h, &[tracked.pending as u8]);
        frame(&mut h, tracked.source.as_bytes());
    }
    for (path, hash) in &observation.facts.previous {
        frame(&mut h, b"prior-locator");
        frame_path(&mut h, path)?;
        frame(&mut h, hash.as_bytes());
        frame(
            &mut h,
            observation
                .facts
                .previous_roles
                .get(path)
                .map_or("", String::as_str)
                .as_bytes(),
        );
    }
    for retirement in &observation.facts.retirement_evidence {
        frame(&mut h, b"retirement");
        frame(&mut h, retirement.lineage.as_bytes());
        frame(&mut h, retirement.path.as_bytes());
        frame(&mut h, retirement.sha256.as_bytes());
        frame(&mut h, &retirement.sealed_revision.to_le_bytes());
        frame(&mut h, retirement.role.as_bytes());
        frame(&mut h, retirement.reason.as_bytes());
    }
    for (slot, identity) in &observation.root_identities {
        frame(&mut h, b"layer-root");
        frame(&mut h, &(*slot as u64).to_le_bytes());
        match identity {
            Some(identity) => {
                frame(&mut h, &[1]);
                identity.update_sha256(&mut h);
            }
            None => frame(&mut h, &[0]),
        }
    }
    for declaration in &observation.declarations {
        frame(&mut h, b"bundle-declaration");
        frame(&mut h, declaration.mod_path.as_bytes());
        frame(&mut h, declaration.key.as_bytes());
        frame(&mut h, &declaration.crc32.to_le_bytes());
        frame(&mut h, &declaration.size.to_le_bytes());
        frame(&mut h, declaration.sha256.as_bytes());
        frame_path(&mut h, &declaration.source)?;
        frame(&mut h, &declaration.layer.to_le_bytes());
        for contributor in &declaration.contributors {
            frame_path(&mut h, contributor)?;
        }
    }
    for (path, availability) in &observation.availability {
        frame(&mut h, b"availability");
        frame_path(&mut h, path)?;
        frame(
            &mut h,
            &[match availability {
                inventory::Availability::Include => 1,
                inventory::Availability::Exclude => 2,
                inventory::Availability::Unavailable => 3,
                inventory::Availability::Removed => 4,
            }],
        );
    }
    for (path, role) in &observation.roles {
        frame(&mut h, b"role");
        frame_path(&mut h, path)?;
        frame(
            &mut h,
            &[match role {
                inventory::Role::Plugin => 1,
                inventory::Role::Patcher => 2,
                inventory::Role::Managed => 3,
                inventory::Role::Bundle => 4,
                inventory::Role::Default => 5,
            }],
        );
    }
    for (path, file) in &observation.inventory.files {
        frame(&mut h, b"projected-file");
        frame_path(&mut h, path)?;
        frame(&mut h, file.digest.as_bytes());
        frame(&mut h, &file.size.to_le_bytes());
        frame_option_u32(&mut h, file.crc);
        frame_path(&mut h, &file.source)?;
    }
    for (path, file) in &observation.defaults {
        frame(&mut h, b"default");
        frame_path(&mut h, path)?;
        frame(&mut h, file.digest.as_bytes());
        frame(&mut h, &file.size.to_le_bytes());
        frame_option_u32(&mut h, file.crc);
        frame_path(&mut h, &file.source)?;
    }
    for witness in &observation.witnesses {
        frame(&mut h, b"source-witness");
        frame_path(&mut h, &witness.source)?;
        frame(&mut h, &witness.layer.to_le_bytes());
        witness.identity.update_sha256(&mut h);
        frame(&mut h, witness.sha256.as_bytes());
    }
    for (response_index, response) in observation.responses.iter().enumerate() {
        frame(&mut h, b"live-manifest");
        frame(&mut h, &(response_index as u64).to_le_bytes());
        for entry in response {
            frame(&mut h, entry.mod_path.as_bytes());
            frame(&mut h, entry.file_name.as_bytes());
            frame(&mut h, &entry.crc.to_le_bytes());
            frame(&mut h, &entry.size.to_le_bytes());
        }
    }
    for key in &observation.missing_keys {
        frame(&mut h, b"missing-bundle");
        frame(&mut h, key.as_bytes());
    }
    for reason in &observation.unavailable {
        frame(&mut h, b"unavailable-reason");
        frame(&mut h, reason.as_bytes());
    }
    frame(
        &mut h,
        &[
            observation.complete as u8,
            observation.launch_eligible as u8,
        ],
    );
    Ok(h.finalize().into())
}

fn frame_path(hasher: &mut Sha256, path: &Path) -> Result<()> {
    frame(
        hasher,
        path.to_str()
            .context("certification path is not UTF-8")?
            .as_bytes(),
    );
    Ok(())
}

fn frame_option_i64(hasher: &mut Sha256, value: Option<i64>) {
    match value {
        Some(value) => {
            frame(hasher, &[1]);
            frame(hasher, &value.to_le_bytes());
        }
        None => frame(hasher, &[0]),
    }
}

fn frame_option_u32(hasher: &mut Sha256, value: Option<u32>) {
    match value {
        Some(value) => {
            frame(hasher, &[1]);
            frame(hasher, &value.to_le_bytes());
        }
        None => frame(hasher, &[0]),
    }
}

fn frame_option_str(hasher: &mut Sha256, value: Option<&str>) {
    match value {
        Some(value) => {
            frame(hasher, &[1]);
            frame(hasher, value.as_bytes());
        }
        None => frame(hasher, &[0]),
    }
}

fn frame_owner_key(hasher: &mut Sha256, owner: inventory::OwnerKey) {
    let (kind, id) = match owner {
        inventory::OwnerKey::Mod(id) => (1, id),
        inventory::OwnerKey::Addon(id) => (2, id),
    };
    frame(hasher, &[kind]);
    frame(hasher, &id.to_le_bytes());
}

fn frame_fence(hasher: &mut Sha256, fence: Option<&BootFence>) {
    match fence {
        None => frame(hasher, &[0]),
        Some(BootFence::Stopped) => frame(hasher, &[1]),
        Some(BootFence::Previous(boot)) => {
            frame(hasher, &[2]);
            frame(hasher, boot.id.as_bytes());
            frame(hasher, boot.started_at.as_bytes());
        }
    }
}

fn frame_json(hasher: &mut Sha256, value: &serde_json::Value) {
    use serde_json::Value;
    match value {
        Value::Null => frame(hasher, &[0]),
        Value::Bool(value) => frame(hasher, &[1, *value as u8]),
        Value::Number(value) => {
            frame(hasher, &[2]);
            frame(hasher, value.to_string().as_bytes());
        }
        Value::String(value) => {
            frame(hasher, &[3]);
            frame(hasher, value.as_bytes());
        }
        Value::Array(values) => {
            frame(hasher, &[4]);
            frame(hasher, &(values.len() as u64).to_le_bytes());
            for value in values {
                frame_json(hasher, value);
            }
        }
        Value::Object(values) => {
            frame(hasher, &[5]);
            let mut entries: Vec<_> = values.iter().collect();
            entries.sort_by(|a, b| a.0.cmp(b.0));
            frame(hasher, &(entries.len() as u64).to_le_bytes());
            for (key, value) in entries {
                frame(hasher, key.as_bytes());
                frame_json(hasher, value);
            }
        }
    }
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
    validate_write_id(id)?;
    let intent = db
        .lock()
        .publication_intent(id)?
        .context("publication write is unresolved; restored evidence is unavailable")?;
    validate_intent_paths(dirs, &intent)?;
    let object = existing_publication_evidence_object(dirs, &intent)?;
    let (recorded, before, affected) = verified_intent_receipt(dirs, &intent, &object)?;
    let (old_ok, new_ok) = {
        let db_guard = db.lock();
        let state = db_guard.headless_publication()?;
        anyhow::ensure!(
            state.active.as_deref() == Some(intent.target_id.as_str())
                && state.active_kind.as_deref() == Some(intent.target_kind.as_str()),
            "publication active state does not match its durable intent"
        );
        (
            db_guard
                .validate_publication_metadata(&intent.metadata_before)
                .is_ok(),
            db_guard
                .validate_publication_metadata(&intent.metadata_after)
                .is_ok(),
        )
    };
    let old_ok = old_ok
        && !before.is_empty()
        && verify_source_facts(dirs, &before).is_ok()
        && verify_union_absences(dirs, &affected, &before).is_ok();
    let new_ok = new_ok
        && verify_source_facts(dirs, &affected).is_ok()
        && verify_union_absences(dirs, &before, &affected).is_ok();
    if !(old_ok ^ new_ok) {
        let refusal = recovery_required(
            dirs,
            id,
            recorded.install_stage.as_ref(),
            anyhow::anyhow!("publication evidence is missing, mismatched, or ambiguous"),
        );
        // This resolver is used only by startup and the local verification command.
        bail!("{}", refusal.operator_message());
    }
    let (facts, retirements, metadata) = if new_ok {
        (
            affected,
            intent.retirements.clone(),
            serde_json::from_str(&intent.metadata_after)?,
        )
    } else {
        let old_state: MetadataState = serde_json::from_str(&intent.metadata_before)?;
        (before, "[]".to_owned(), old_state)
    };
    transition.validate(dirs)?;
    let db = db.lock();
    let current = db
        .publication_intent(id)?
        .context("publication intent disappeared during verification")?;
    anyhow::ensure!(
        same_publication_intent(&current, &intent),
        "publication authority changed during verification"
    );
    Ok(db.seal_publication_intent(
        &intent,
        &serde_json::to_string(&facts)?,
        &retirements,
        &metadata,
    )?)
}

fn existing_publication_evidence_object(
    dirs: &QumaDirs,
    intent: &crate::db::headless_publication::PublicationIntentRecord,
) -> Result<PathBuf> {
    let stage = PathBuf::from(&intent.stage_path);
    let final_path = PathBuf::from(&intent.final_path);
    let has_stage = publication_object_exists(dirs, &stage)?;
    let has_final = publication_object_exists(dirs, &final_path)?;
    anyhow::ensure!(
        has_stage ^ has_final,
        "publication stage/final evidence is missing or ambiguous"
    );
    Ok(if has_stage { stage } else { final_path })
}

pub(crate) fn same_publication_intent(
    left: &crate::db::headless_publication::PublicationIntentRecord,
    right: &crate::db::headless_publication::PublicationIntentRecord,
) -> bool {
    left.id == right.id
        && left.lineage == right.lineage
        && left.predecessor_revision == right.predecessor_revision
        && left.predecessor_active_id == right.predecessor_active_id
        && left.predecessor_active_kind == right.predecessor_active_kind
        && left.target_id == right.target_id
        && left.target_kind == right.target_kind
        && left.before_facts == right.before_facts
        && left.affected_facts == right.affected_facts
        && left.metadata_before == right.metadata_before
        && left.metadata_after == right.metadata_after
        && left.boot_requirement == right.boot_requirement
        && left.stage_path == right.stage_path
        && left.final_path == right.final_path
        && left.stage_identity == right.stage_identity
        && left.receipt_identity == right.receipt_identity
        && left.receipt_sha256 == right.receipt_sha256
        && left.final_facts == right.final_facts
        && left.retirements == right.retirements
        && left.phase == right.phase
}

pub(crate) fn verify_pending_source_state(
    dirs: &QumaDirs,
    intent: &crate::db::headless_publication::PublicationIntentRecord,
    forward: bool,
) -> Result<()> {
    let before: Vec<SourceFact> = serde_json::from_str(&intent.before_facts)?;
    let affected: Vec<SourceFact> = serde_json::from_str(&intent.affected_facts)?;
    if forward {
        verify_source_facts(dirs, &affected)?;
        verify_union_absences(dirs, &before, &affected)?;
    } else {
        anyhow::ensure!(
            !before.is_empty(),
            "pending publication has no predecessor facts"
        );
        verify_source_facts(dirs, &before)?;
        verify_union_absences(dirs, &affected, &before)?;
    }
    Ok(())
}

pub(crate) fn verify_pending_update_authority(
    dirs: &QumaDirs,
    db: &Database,
    pending: &crate::db::mods::PendingUpdate,
    current_metadata: &str,
    target_files: &[crate::spt::mods::ExtractedFile],
) -> Result<(
    MetadataOwner,
    crate::db::headless_publication::PublicationIntentRecord,
)> {
    let id = pending
        .publication_id
        .as_deref()
        .context("pending update has no publication authority")?;
    let state = db.headless_publication()?;
    anyhow::ensure!(
        state.active.as_deref() == Some(id),
        "pending update does not reference the active publication"
    );
    let intent = db
        .publication_intent(id)?
        .context("pending update publication intent is missing")?;
    anyhow::ensure!(
        intent.phase == "active" && intent.target_id == id && intent.target_kind == "source",
        "pending update publication authority does not match its marker"
    );
    validate_intent_paths(dirs, &intent)?;
    let object = existing_publication_evidence_object(dirs, &intent)?;
    let (recorded, before, affected) = verified_intent_receipt(dirs, &intent, &object)?;
    let marker_authority = recorded
        .pending_update
        .as_ref()
        .context("publication receipt does not record this pending update")?;
    anyhow::ensure!(
        marker_authority.owner_id == pending.mod_db_id
            && marker_authority.version_id == pending.version_id
            && marker_authority.version == pending.version_str
            && marker_authority.new_file_paths == pending.new_file_paths
            && marker_authority.old_file_paths == pending.old_file_paths
            && marker_authority.item_type == pending.item_type
            && marker_authority.forge_addon_id == pending.forge_addon_id,
        "pending marker does not match the durable publication receipt"
    );
    let before_owner: MetadataOwner = serde_json::from_str(&intent.metadata_before)
        .ok()
        .or_else(|| {
            serde_json::from_str::<MetadataState>(&intent.metadata_before)
                .ok()
                .and_then(|state| match state {
                    MetadataState::Present(owner) => Some(owner),
                    _ => None,
                })
        })
        .context("pending publication has invalid predecessor metadata")?;
    let after_owner = match serde_json::from_str::<MetadataState>(&intent.metadata_after)? {
        MetadataState::Present(owner) => owner,
        _ => anyhow::bail!("pending publication has no exact target owner metadata"),
    };
    let actual_before = serde_json::to_string(&MetadataState::Present(serde_json::from_str::<
        MetadataOwner,
    >(current_metadata)?))?;
    anyhow::ensure!(
        intent.metadata_before == actual_before,
        "pending publication predecessor metadata differs from the current owner"
    );
    anyhow::ensure!(
        after_owner.kind == pending.item_type
            && after_owner.id == Some(pending.mod_db_id)
            && after_owner.forge_version_id == Some(pending.version_id)
            && after_owner.version == pending.version_str
            && after_owner.parent_mod_id == before_owner.parent_mod_id
            && after_owner.forge_id == before_owner.forge_id
            && after_owner.name == before_owner.name
            && after_owner.slug == before_owner.slug
            && after_owner.disabled == before_owner.disabled,
        "pending publication target metadata does not match its marker and predecessor"
    );
    if pending.item_type == "addon" {
        anyhow::ensure!(
            pending.forge_addon_id == after_owner.forge_id,
            "pending addon identity differs from publication target"
        );
    }
    let mut expected_files: Vec<_> = target_files
        .iter()
        .map(|file| MetadataFile {
            path: file.path.clone(),
            hash: Some(file.hash.clone()),
            size: Some(file.size as i64),
            source: "archive".into(),
        })
        .collect();
    expected_files.sort_by(|a, b| a.path.cmp(&b.path));
    anyhow::ensure!(
        after_owner.files == expected_files,
        "pending target files differ from publication metadata"
    );
    let mut target_paths: Vec<_> = target_files.iter().map(|file| file.path.as_str()).collect();
    let mut affected_paths: Vec<_> = affected
        .iter()
        .filter(|fact| fact.present)
        .map(|fact| fact.path.as_str())
        .collect();
    target_paths.sort_unstable();
    affected_paths.sort_unstable();
    anyhow::ensure!(
        target_paths == affected_paths,
        "pending target path set differs from publication facts"
    );
    let old_paths: Vec<String> = serde_json::from_str(&pending.old_file_paths)?;
    let mut old_paths: Vec<_> = old_paths.iter().map(String::as_str).collect();
    let mut before_paths: Vec<_> = before
        .iter()
        .filter(|fact| fact.present)
        .map(|fact| fact.path.as_str())
        .collect();
    old_paths.sort_unstable();
    before_paths.sort_unstable();
    anyhow::ensure!(
        old_paths == before_paths,
        "pending predecessor paths differ from publication facts"
    );
    anyhow::ensure!(
        before
            .iter()
            .all(|fact| fact.present || fact.sha256.is_none()),
        "pending predecessor facts are malformed"
    );
    Ok((after_owner, intent))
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
    // Recovery and the local verify command share one evidence-only resolver.
    // It neither moves the receipt nor edits source files; the prepared lease
    // remains owned until the conditional transaction completes.
    verify_publication(dirs, db, &transition, id)
}

fn verify_union_absences(
    dirs: &QumaDirs,
    source: &[SourceFact],
    present_set: &[SourceFact],
) -> Result<()> {
    let present: std::collections::BTreeSet<_> = present_set
        .iter()
        .filter(|fact| fact.present)
        .map(|fact| fact.path.as_str())
        .collect();
    let absent: Vec<_> = source
        .iter()
        .filter(|fact| fact.present && !present.contains(fact.path.as_str()))
        .map(|fact| source_fact_absent(&fact.path))
        .collect();
    verify_source_facts(dirs, &absent)?;
    Ok(())
}

fn validate_intent_paths(
    dirs: &QumaDirs,
    intent: &crate::db::headless_publication::PublicationIntentRecord,
) -> Result<()> {
    let paths = publication_paths(dirs, &intent.id);
    anyhow::ensure!(
        Path::new(&intent.stage_path) == paths.stage
            && Path::new(&intent.final_path) == paths.final_path,
        "publication intent paths do not match its confined ID"
    );
    Ok(())
}

fn verify_affected_before_promotion(
    dirs: &QumaDirs,
    intent: &crate::db::headless_publication::PublicationIntentRecord,
) -> Result<()> {
    let affected: Vec<SourceFact> = serde_json::from_str(&intent.affected_facts)
        .context("invalid publication affected facts")?;
    verify_source_facts(dirs, &affected)?;
    Ok(())
}

fn verify_intent_evidence(
    dirs: &QumaDirs,
    intent: &crate::db::headless_publication::PublicationIntentRecord,
) -> Result<Vec<SourceFact>> {
    validate_intent_paths(dirs, intent)?;
    let final_path = Path::new(&intent.final_path);
    anyhow::ensure!(
        publication_object_exists(dirs, final_path)?,
        "publication final object is missing; preserve the unresolved intent"
    );
    verify_intent_evidence_at(dirs, intent, final_path)
}

fn verified_intent_receipt(
    dirs: &QumaDirs,
    intent: &crate::db::headless_publication::PublicationIntentRecord,
    object: &Path,
) -> Result<(WriteIntent, Vec<SourceFact>, Vec<SourceFact>)> {
    validate_intent_paths(dirs, intent)?;
    let bytes = verify_publication_object(dirs, intent, object)?;
    let recorded: WriteIntent =
        serde_json::from_slice(&bytes).context("invalid publication intent receipt")?;
    if let Some(stage) = &recorded.install_stage {
        stage.validate_name()?;
        if intent.phase != "sealed" {
            match stage.verify(dirs) {
                Ok(()) => (),
                // Exact source evidence can still be verified if the scratch stage is gone.
                Err(error) if is_not_found(&error) => (),
                Err(error) => return Err(error),
            }
        }
    }
    let before: Vec<SourceFact> =
        serde_json::from_str(&intent.before_facts).context("invalid publication before facts")?;
    let affected: Vec<SourceFact> = serde_json::from_str(&intent.affected_facts)
        .context("invalid publication affected facts")?;
    anyhow::ensure!(
        !affected.is_empty(),
        "publication intent has no source evidence"
    );
    anyhow::ensure!(
        recorded.id == intent.id
            && recorded.target_id == intent.target_id
            && recorded.target_kind == intent.target_kind
            && recorded.predecessor
                == Some(Stamp {
                    lineage: intent.lineage.clone(),
                    revision: intent.predecessor_revision
                })
            && recorded.before == before
            && recorded.affected == affected
            && serde_json::to_string(&recorded.metadata)?
                == serde_json::to_string(&MetadataEvidence {
                    before: serde_json::from_str(&intent.metadata_before)?,
                    after: serde_json::from_str(&intent.metadata_after)?,
                })?
            && serde_json::to_string(&recorded.retirements)? == intent.retirements
            && recorded.boot_requirement
                == intent
                    .boot_requirement
                    .as_deref()
                    .map(serde_json::from_str)
                    .transpose()?,
        "publication receipt does not match the durable intent"
    );
    for witness in &recorded.retirements {
        anyhow::ensure!(
            before.iter().any(|fact| fact.present
                && fact.path == witness.source_path
                && fact.sha256.as_deref() == Some(witness.prior_sha256.as_str())),
            "retirement witness is not bound to durable old evidence"
        );
    }
    Ok((recorded, before, affected))
}

fn verify_intent_evidence_at(
    dirs: &QumaDirs,
    intent: &crate::db::headless_publication::PublicationIntentRecord,
    object: &Path,
) -> Result<Vec<SourceFact>> {
    let (recorded, before, affected) = verified_intent_receipt(dirs, intent, object)?;
    let final_facts = verify_source_facts(dirs, &affected)?;
    verify_union_absences(dirs, &before, &affected)?;
    for witness in &recorded.retirements {
        anyhow::ensure!(
            before.iter().any(|fact| {
                fact.present
                    && fact.path == witness.source_path
                    && fact.sha256.as_deref() == Some(witness.prior_sha256.as_str())
            }),
            "retirement witness is not bound to durable old evidence"
        );
    }
    if let Some(stored) = &intent.final_facts {
        let stored: Vec<SourceFact> = serde_json::from_str(stored)?;
        anyhow::ensure!(
            stored == final_facts,
            "final publication evidence changed after sealing"
        );
    }
    Ok(final_facts)
}

fn verify_publication_object(
    dirs: &QumaDirs,
    intent: &crate::db::headless_publication::PublicationIntentRecord,
    object: &Path,
) -> Result<Vec<u8>> {
    validate_intent_paths(dirs, intent)?;
    let paths = publication_paths(dirs, &intent.id);
    let parent = ScopedDir::open(&paths.root)?;
    let name = object
        .file_name()
        .context("publication object has no name")?;
    let object_scope = parent.child(Path::new(name))?;
    let expected_object: PublicationIdentity = serde_json::from_str(&intent.stage_identity)?;
    anyhow::ensure!(
        object_scope.identity()?.same_object(&expected_object),
        "publication object identity changed"
    );
    let mut receipt = object_scope.read_file_no_alias(Path::new("intent.json"))?;
    let receipt_identity = PublicationIdentity::from_file(&receipt)?;
    let expected_receipt: PublicationIdentity = serde_json::from_str(&intent.receipt_identity)?;
    anyhow::ensure!(
        receipt_identity == expected_receipt,
        "publication receipt identity changed"
    );
    let mut bytes = Vec::new();
    receipt.read_to_end(&mut bytes)?;
    anyhow::ensure!(
        format!("{:x}", Sha256::digest(&bytes)) == intent.receipt_sha256,
        "publication receipt digest changed"
    );
    Ok(bytes)
}

fn validate_fact_set(facts: &[SourceFact], require_old_identity: bool) -> Result<()> {
    anyhow::ensure!(!facts.is_empty(), "publication facts must not be empty");
    let mut paths = std::collections::BTreeSet::new();
    for fact in facts {
        crate::spt::scoped::relative_path(&fact.path)?;
        anyhow::ensure!(
            paths.insert(fact.path.clone()),
            "duplicate publication fact path"
        );
        match &fact.provenance {
            SourceProvenance::Present { identity, .. } => {
                anyhow::ensure!(fact.present, "present provenance must mark a present fact");
                anyhow::ensure!(
                    fact.sha256.is_some() && fact.size.is_some(),
                    "present fact lacks hash or size"
                );
                if require_old_identity {
                    anyhow::ensure!(
                        identity.is_some(),
                        "old source fact lacks identity evidence"
                    );
                }
            }
            SourceProvenance::Absent { layers } => {
                anyhow::ensure!(!fact.present, "absent provenance must mark an absent fact");
                anyhow::ensure!(!layers.is_empty(), "absence fact lacks layer proof");
                anyhow::ensure!(
                    fact.sha256.is_none() && fact.size.is_none(),
                    "absent fact has payload metadata"
                );
            }
        }
    }
    Ok(())
}

pub(crate) fn verify_source_facts(
    dirs: &QumaDirs,
    facts: &[SourceFact],
) -> Result<Vec<SourceFact>> {
    if facts.is_empty() {
        return Ok(Vec::new());
    }
    validate_fact_set(facts, false)?;
    let mut verified = Vec::with_capacity(facts.len());
    for fact in facts {
        let relative = crate::spt::scoped::relative_path(&fact.path)?;
        let mut verified_fact = fact.clone();
        match &fact.provenance {
            SourceProvenance::Present { layer, identity } => {
                let root = layer_root(dirs, layer);
                let scope = ScopedDir::open(&root)
                    .with_context(|| format!("open source layer {}", root.display()))?;
                let actual = scope
                    .overlay_file_metadata(&relative)?
                    .context(format!("publication source is unavailable: {}", fact.path))?;
                verify_effective_layer(dirs, layer, &relative)?;
                if let Some(expected) = identity {
                    anyhow::ensure!(
                        actual == *expected,
                        "publication source identity changed: {}",
                        fact.path
                    );
                }
                let mut file = scope.read_file_no_alias(&relative)?;
                let mut data = Vec::new();
                file.read_to_end(&mut data)?;
                anyhow::ensure!(
                    PublicationIdentity::from_file(&file)? == actual,
                    "publication source changed while read: {}",
                    fact.path
                );
                anyhow::ensure!(
                    fact.sha256.as_deref() == Some(format!("{:x}", Sha256::digest(&data)).as_str()),
                    "publication source digest changed: {}",
                    fact.path
                );
                anyhow::ensure!(
                    fact.size == Some(data.len() as u64),
                    "publication source size changed: {}",
                    fact.path
                );
                verified_fact.provenance = SourceProvenance::Present {
                    layer: layer.clone(),
                    identity: Some(actual),
                };
            }
            SourceProvenance::Absent { layers } => {
                for layer in layers {
                    let root = layer_root(dirs, layer);
                    let scope = match ScopedDir::open(&root) {
                        Ok(scope) => scope,
                        Err(error) if is_not_found(&error) => continue,
                        Err(error) => return Err(error),
                    };
                    match scope.overlay_file_metadata(&relative) {
                        Ok(Some(_)) => {
                            bail!("publication source unexpectedly exists: {}", fact.path)
                        }
                        Ok(None) => {}
                        Err(error)
                            if error.downcast_ref::<std::io::Error>().is_some_and(|error| {
                                error.kind() == std::io::ErrorKind::NotFound
                            }) => {}
                        Err(error) => return Err(error),
                    }
                }
            }
        }
        verified.push(verified_fact);
    }
    Ok(verified)
}

#[cfg(test)]
mod tests;
