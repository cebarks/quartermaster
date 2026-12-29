//! Short, atomic publication of privately prepared Forge installs.
pub use super::lifecycle::{removal_preview, stage_lifecycle, RemovalPreview, RemovalRoot};

#[cfg(test)]
mod new_artifacts_tests;

#[cfg(test)]
mod tests {
    #[test]
    fn fix2_f2_hash_interval_identity_cannot_be_rebaselined() {
        use crate::db::{
            queue_review::ReviewPolicy,
            users::{InsertPendingOp, QueueAction},
            Database,
        };
        use std::io::Write;
        let root = tempfile::tempdir().unwrap();
        let db = Database::open(&root.path().join("db")).unwrap();
        let path = root.path().join("archive.zip");
        std::fs::write(&path, b"original").unwrap();
        let metadata = r#"{"version":"1.0","dependencies":[]}"#;
        db.insert_pending_op(&InsertPendingOp {
            action: QueueAction::Install,
            forge_mod_id: Some(42),
            forge_version_id: Some(420),
            mod_name: "fixture",
            metadata: Some(metadata),
            queued_by: None,
            item_type: "mod",
            forge_addon_id: None,
            archive_path: path.to_str(),
            source: "forge",
            source_url: Some("https://example.invalid/archive"),
            origin: "web",
            review_policy: ReviewPolicy::ReviewRequired,
        })
        .unwrap();
        let op = db
            .get_pending_op_by_forge_id(42, QueueAction::Install)
            .unwrap()
            .unwrap();
        let healthy = super::PreparedReuse::capture(op.clone(), 420, "1.0", metadata).unwrap();
        healthy.validate(&db).unwrap();
        let file = std::fs::File::open(&path).unwrap();
        file.try_lock_shared().unwrap();
        let lease = crate::queue::ArchiveLease(file);
        let verified_mtime = lease.metadata().unwrap().modified().unwrap();
        let captured = crate::db::queue_review::capture_open_artifact(&lease).unwrap();
        // Natural boundary: hashing finished, but the capture has not yet been
        // packaged for admission. Advisory ownership does not freeze bytes.
        let mut writer = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        writer.write_all(b"mutated!").unwrap();
        writer
            .set_times(
                std::fs::FileTimes::new()
                    .set_modified(verified_mtime + std::time::Duration::from_secs(1)),
            )
            .unwrap();
        let result = super::PreparedReuse::from_capture(op, lease, captured)
            .and_then(|prepared| prepared.validate(&db));
        assert!(
            result.is_err(),
            "the old verified digest must not acquire the mutated file's later identity"
        );
        assert_eq!(db.list_pending_ops().unwrap().len(), 1);
    }

    #[test]
    fn workbench_request_dependency_installed_during_preparation() {
        let root = tempfile::tempdir().unwrap();
        let dirs = crate::dirs::QumaDirs::from_legacy(root.path().into());
        let _guard = crate::server_transition::TransitionGuard::try_acquire(&dirs).unwrap();
        let db = crate::db::Database::open(&dirs.db_path()).unwrap();
        std::fs::create_dir_all(dirs.queue_dir()).unwrap();
        let mut ops = Vec::new();
        let mut artifacts = Vec::new();
        for (id, metadata) in [
            (20, r#"{"version":"1.0","dependencies":[]}"#),
            (
                42,
                r#"{"version":"1.0","dependencies":[{"forge_mod_id":20,"version_id":200}]}"#,
            ),
        ] {
            let archive =
                crate::queue::reserve_queue_archive(&dirs.queue_dir().join(format!("{id}.zip")))
                    .unwrap();
            std::fs::write(&archive, b"prepared fixture bytes").unwrap();
            artifacts.push(archive.capture_artifact().unwrap());
            ops.push(super::StagedOp {
                action: crate::db::users::QueueAction::Install,
                forge_mod_id: Some(id),
                forge_version_id: Some(id * 10),
                mod_name: id.to_string(),
                metadata: metadata.into(),
                item_type: "mod",
                forge_addon_id: None,
                source: "forge",
                archive_path: archive,
                source_url: format!("https://example.invalid/{id}"),
            });
        }
        let draft = super::StageDraft {
            ops,
            artifacts,
            reused: vec![],
            retained_root: None,
            queued_by: None,
        };
        db.insert_mod(Some(20), Some(200), "D", None, "1.0", "forge", None, None)
            .unwrap();
        assert!(
            super::commit_staged(&db, &draft, None).is_err(),
            "a stale preparation must retry, not stage an install over an installed dependency"
        );
        assert!(db.list_pending_ops().unwrap().is_empty());
    }
}

use anyhow::{bail, Context, Result};
use rusqlite::{params, Transaction, TransactionBehavior};

use super::StagedOp;
use crate::db::{
    queue_review::ReviewPolicy,
    requests::RequestStatus,
    users::{InsertPendingOp, PendingOperation, QueueAction},
    Database,
};

/// Prepared review-required installs and updates; policy is fixed by this producer.
/// Artifacts remain leased until the caller finishes admission and cleanup.
/// Construction is private: callers cannot substitute uncaptured artifact evidence.
pub struct StageDraft {
    pub(super) ops: Vec<StagedOp>,
    pub(super) artifacts: Vec<crate::db::queue_review::CapturedArtifact>,
    pub(super) reused: Vec<PreparedReuse>,
    pub(super) retained_root: Option<PreparedReuse>,
    pub(super) queued_by: Option<String>,
}

impl StageDraft {
    pub(super) fn dep_count(&self) -> usize {
        self.ops.len().saturating_sub(1) + self.reused.len()
    }
}

/// A reusable operation is prepared evidence, not a fresh lookup by numeric pin.
/// The shared inode lease also prevents an orphan sweep racing preparation.
pub(crate) struct PreparedReuse {
    pub(crate) op: PendingOperation,
    _lease: super::ArchiveLease,
    captured: crate::db::queue_review::CapturedArtifact,
}

impl PreparedReuse {
    pub(crate) fn capture(
        op: PendingOperation,
        version_id: i64,
        version: &str,
        expected: &str,
    ) -> Result<Self> {
        Self::capture_target(op, QueueAction::Install, version_id, version, expected)
    }

    pub(crate) fn capture_target(
        op: PendingOperation,
        action: QueueAction,
        version_id: i64,
        version: &str,
        expected: &str,
    ) -> Result<Self> {
        if op.action != action
            || op.item_type != "mod"
            || op.source != "forge"
            || op.forge_version_id != Some(version_id)
            || super::extract_version_from_metadata(op.metadata.as_deref()).as_deref()
                != Some(version)
            || dependency_evidence(op.metadata.as_deref())? != dependency_evidence(Some(expected))?
        {
            bail!("queued prerequisite has incompatible target or dependency evidence");
        }
        Self::capture_archive(op)
    }

    pub(crate) fn capture_archive(op: PendingOperation) -> Result<Self> {
        use std::os::unix::fs::OpenOptionsExt;
        let path = op
            .archive_path
            .as_deref()
            .context("missing reused archive")?;
        let lease = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)?;
        lease
            .try_lock_shared()
            .context("reused archive is still being prepared")?;
        let lease = super::ArchiveLease(lease);
        let captured = crate::db::queue_review::capture_open_artifact(&lease)?;
        Self::from_capture(op, lease, captured)
    }

    fn from_capture(
        op: PendingOperation,
        lease: super::ArchiveLease,
        captured: crate::db::queue_review::CapturedArtifact,
    ) -> Result<Self> {
        if op.artifact_sha256.as_ref() != Some(&captured.sha256)
            || op.artifact_size != Some(captured.size)
        {
            bail!("reused archive lacks matching captured evidence");
        }
        Ok(Self {
            op,
            _lease: lease,
            captured,
        })
    }

    pub(crate) fn validate(&self, db: &Database) -> Result<()> {
        let old = &self.op;
        db.pending_for_policy(&old.subject_key, old.action, old.review_policy)?;
        let current = db
            .list_pending_ops()?
            .into_iter()
            .find(|op| op.id == old.id)
            .context("prepared prerequisite disappeared")?;
        if current.mod_name != old.mod_name
            || current.subject_key != old.subject_key
            || current.action != old.action
            || current.review_policy != old.review_policy
            || current.origin != old.origin
            || current.item_type != old.item_type
            || current.forge_mod_id != old.forge_mod_id
            || current.forge_version_id != old.forge_version_id
            || current.source != old.source
            || current.source_url != old.source_url
            || current.archive_path != old.archive_path
            || current.artifact_sha256 != old.artifact_sha256
            || current.artifact_size != old.artifact_size
            || immutable_metadata(current.metadata.as_deref())?
                != immutable_metadata(old.metadata.as_deref())?
        {
            bail!("prepared prerequisite changed before admission");
        }
        self.captured.validate_path(std::path::Path::new(
            old.archive_path.as_deref().context("missing archive")?,
        ))?;
        Ok(())
    }
}

fn immutable_metadata(raw: Option<&str>) -> Result<serde_json::Value> {
    let mut metadata: serde_json::Value = serde_json::from_str(raw.context("missing metadata")?)?;
    let object = metadata.as_object_mut().context("invalid metadata")?;
    object.remove("queued_for");
    object.remove("queued_for_addons");
    object.remove("auto_dependency");
    Ok(metadata)
}

/// Authorization is checked at the route before preparation. `approve` requires
/// both requests.resolve and mods.install; legacy staging requires mods.install.
pub struct RequestLink {
    pub request_id: i64,
    pub resolver_id: i64,
    pub approve: bool,
    pub comment: Option<String>,
}

#[derive(Debug)]
pub(crate) enum StageFailure {
    InstalledMismatch,
    Preparation,
    Conflict,
}

impl std::fmt::Display for StageFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::InstalledMismatch => "another installed target requires an explicit update",
            Self::Preparation => "could not fetch or verify prepared target artifacts",
            Self::Conflict => "existing staged work conflicts with the prepared target",
        })
    }
}

impl std::error::Error for StageFailure {}

#[derive(Debug, PartialEq, Eq)]
pub enum TargetState {
    AwaitingInstallation,
    AlreadyInstalled,
}

#[derive(Debug)]
pub struct StageReceipt {
    pub roots: Vec<i64>,
    pub linked: bool,
    pub inserted: usize,
    pub target_state: TargetState,
    pub version_id: Option<i64>,
    pub version: String,
}

/// Resolve an already-installed target without fetching unused archive bytes.
/// Caller holds transition exclusion; recheck the known pin and pending work in
/// the writer transaction, just as admission does after a full preparation.
pub(super) fn commit_if_installed(
    db: &Database,
    forge_id: i64,
    target: &crate::forge::models::ForgeVersion,
    link: &RequestLink,
) -> Result<Option<StageReceipt>> {
    let tx = Transaction::new_unchecked(db.conn(), TransactionBehavior::Immediate)?;
    validate_request(db, link, forge_id, target.id, &target.version)?;
    let Some(installed) = db.get_mod_by_forge_id(forge_id)? else {
        return Ok(None);
    };
    if installed.forge_version_id != Some(target.id) || installed.version != target.version {
        return Err(StageFailure::InstalledMismatch.into());
    }
    let subject = format!("mod:forge:{forge_id}");
    db.pending_for_policy(&subject, QueueAction::Install, ReviewPolicy::ReviewRequired)?;
    if db
        .list_pending_ops()?
        .iter()
        .any(|op| op.subject_key == subject)
    {
        bail!("installed target still has pending work; reconcile it first");
    }
    publish_request(
        db,
        link,
        None,
        target.id,
        &target.version,
        RequestStatus::Installed,
    )?;
    tx.commit()?;
    Ok(Some(StageReceipt {
        roots: vec![],
        linked: false,
        inserted: 0,
        target_state: TargetState::AlreadyInstalled,
        version_id: Some(target.id),
        version: target.version.clone(),
    }))
}

/// Caller holds server transition exclusion. No network, hashing or async work
/// is performed here; all admission, graph and decision writes share one writer.
pub fn commit_staged(
    db: &Database,
    draft: &StageDraft,
    request: Option<RequestLink>,
) -> Result<StageReceipt> {
    let tx = Transaction::new_unchecked(db.conn(), TransactionBehavior::Immediate)?;
    let root = draft.ops.last().context("empty prepared draft")?;
    if root.source != "forge" || root.item_type != "mod" {
        anyhow::ensure!(request.is_none(), "requests require Forge mod targets");
        let receipt = super::sources::commit_other(db, draft)?;
        tx.commit()?;
        return Ok(receipt);
    }
    let forge_id = root.forge_mod_id.context("missing root identity")?;
    let version_id = root.forge_version_id.context("missing root pin")?;
    let version =
        super::extract_version_from_metadata(Some(&root.metadata)).context("missing version")?;
    if let Some(link) = &request {
        validate_request(db, link, forge_id, version_id, &version)?;
    }
    let existing = compatible_pending(db, root)?;
    if let Some(retained) = &draft.retained_root {
        retained.validate(db)?;
    }
    if root.action == QueueAction::Update {
        let metadata: serde_json::Value = serde_json::from_str(&root.metadata)?;
        let current =
            super::review::installed_mod(db, forge_id)?.context("update target disappeared")?;
        if metadata.get("installed_target") != Some(&serde_json::to_value(current)?) {
            bail!("installed update target changed during preparation");
        }
    }
    if let Some(installed) = db
        .get_mod_by_forge_id(forge_id)?
        .filter(|_| root.action == QueueAction::Install)
    {
        if installed.forge_version_id != Some(version_id) || installed.version != version {
            return Err(StageFailure::InstalledMismatch.into());
        }
        if existing.is_some() {
            bail!("installed target still has pending work; reconcile it first");
        }
        if let Some(link) = &request {
            publish_request(
                db,
                link,
                None,
                version_id,
                &version,
                RequestStatus::Installed,
            )?;
        }
        tx.commit()?;
        return Ok(StageReceipt {
            roots: vec![],
            linked: false,
            inserted: 0,
            target_state: TargetState::AlreadyInstalled,
            version_id: Some(version_id),
            version,
        });
    }
    validate_prerequisites(db, draft)?;
    let mut inserted = 0;
    let mut root_id = None;
    for (op, artifact) in draft.ops.iter().zip(&draft.artifacts) {
        if op.forge_mod_id != root.forge_mod_id
            && db
                .get_mod_by_forge_id(op.forge_mod_id.context("missing dependency identity")?)?
                .is_some()
        {
            bail!("dependency installed during preparation; retry staging");
        }
        if compatible_pending(db, op)?.is_none() {
            inserted += 1;
        }
        let id = db.admit_forge_install_captured(
            &InsertPendingOp {
                origin: "web",
                review_policy: ReviewPolicy::ReviewRequired,
                action: op.action,
                forge_mod_id: op.forge_mod_id,
                forge_version_id: op.forge_version_id,
                mod_name: &op.mod_name,
                metadata: Some(&op.metadata),
                queued_by: draft.queued_by.as_deref(),
                item_type: op.item_type,
                forge_addon_id: None,
                archive_path: Some(op.archive_path.to_str().context("non-UTF8 archive")?),
                source: "forge",
                source_url: Some(&op.source_url),
            },
            artifact,
            draft
                .retained_root
                .as_ref()
                .filter(|retained| retained.op.forge_mod_id == op.forge_mod_id),
        )?;
        root_id = Some(id);
    }
    for reused in &draft.reused {
        reused.validate(db)?;
        db.link_pending_dependency(
            reused.op.forge_mod_id.context("missing reused identity")?,
            reused.op.forge_version_id.context("missing reused pin")?,
            forge_id,
            ReviewPolicy::ReviewRequired,
        )?;
    }
    let root_id = root_id.context("missing admitted root")?;
    if let Some(link) = &request {
        publish_request(
            db,
            link,
            Some(root_id),
            version_id,
            &version,
            RequestStatus::Queued,
        )?;
    }
    tx.commit()?;
    Ok(StageReceipt {
        roots: vec![root_id],
        linked: existing.is_some(),
        inserted,
        target_state: TargetState::AwaitingInstallation,
        version_id: Some(version_id),
        version,
    })
}

pub(super) fn validate_prerequisites(db: &Database, draft: &StageDraft) -> Result<()> {
    for metadata in draft.ops.iter().map(|op| op.metadata.as_str()).chain(
        draft
            .reused
            .iter()
            .filter_map(|reused| reused.op.metadata.as_deref()),
    ) {
        let pins: Vec<super::review::Prerequisite> =
            serde_json::from_value(dependency_evidence(Some(metadata))?.1)?;
        for pin in pins {
            let subject = format!("mod:forge:{}", pin.forge_mod_id);
            db.pending_for_policy(&subject, QueueAction::Install, ReviewPolicy::ReviewRequired)?;
            for op in db
                .list_pending_ops()?
                .into_iter()
                .filter(|op| op.subject_key == subject)
            {
                if op.action == QueueAction::Remove || op.forge_version_id != Some(pin.version_id) {
                    bail!("prerequisite has conflicting pending work");
                }
            }
            if let Some(installed) = db.get_mod_by_forge_id(pin.forge_mod_id)? {
                if installed.forge_version_id != Some(pin.version_id) {
                    bail!("installed prerequisite does not match requested pin");
                }
            } else if !draft.ops.iter().any(|op| {
                op.forge_mod_id == Some(pin.forge_mod_id)
                    && op.forge_version_id == Some(pin.version_id)
            }) && !draft.reused.iter().any(|reused| {
                reused.op.forge_mod_id == Some(pin.forge_mod_id)
                    && reused.op.forge_version_id == Some(pin.version_id)
            }) {
                bail!("prerequisite disappeared during preparation; retry staging");
            }
        }
    }
    Ok(())
}

fn dependency_evidence(metadata: Option<&str>) -> Result<(serde_json::Value, serde_json::Value)> {
    let value: serde_json::Value = serde_json::from_str(metadata.context("missing metadata")?)?;
    let direct = value
        .get("dependencies")
        .filter(|v| v.is_array())
        .cloned()
        .context("unknown direct dependency evidence")?;
    let required = super::pins::required(&value)
        .filter(|v| v.is_array())
        .cloned()
        .context("unknown dependency footprint")?;
    Ok((direct, required))
}

fn compatible_pending(db: &Database, op: &StagedOp) -> Result<Option<PendingOperation>> {
    let subject = format!(
        "mod:forge:{}",
        op.forge_mod_id.context("missing Forge identity")?
    );
    db.pending_for_policy(&subject, op.action, ReviewPolicy::ReviewRequired)?;
    let mut matching = None;
    for old in db
        .list_pending_ops()?
        .into_iter()
        .filter(|old| old.subject_key == subject)
    {
        if old.action != op.action
            || old.forge_version_id != op.forge_version_id
            || old.source != "forge"
            || old.source_url.as_deref() != Some(&op.source_url)
            || super::extract_version_from_metadata(old.metadata.as_deref())
                != super::extract_version_from_metadata(Some(&op.metadata))
            || dependency_evidence(old.metadata.as_deref())?
                != dependency_evidence(Some(&op.metadata))?
        {
            bail!("queued subject has incompatible target or evidence");
        }
        matching = Some(old);
    }
    Ok(matching)
}

fn validate_request(
    db: &Database,
    link: &RequestLink,
    forge_id: i64,
    version: i64,
    version_text: &str,
) -> Result<()> {
    let request = db
        .get_mod_request(link.request_id)?
        .context("request disappeared")?;
    if request.forge_mod_id != forge_id
        || request.status != if link.approve { "pending" } else { "approved" }
        || request.target_version_id.is_some_and(|pin| pin != version)
        || request
            .target_version
            .as_deref()
            .is_some_and(|pin| pin != version_text)
    {
        bail!("request status or pinned target changed; refresh and retry");
    }
    Ok(())
}

fn publish_request(
    db: &Database,
    link: &RequestLink,
    op: Option<i64>,
    version_id: i64,
    version: &str,
    status: RequestStatus,
) -> Result<()> {
    db.conn().execute(
        "UPDATE mod_requests SET target_version_id=?2,target_version=?3,stage_failed=0,stage_failure_kind=NULL WHERE id=?1",
        params![link.request_id, version_id, version],
    )?;
    if link.approve {
        db.set_request_resolver(link.request_id, link.resolver_id, link.comment.as_deref())?;
    }
    db.conn().execute(
        "INSERT INTO request_queue_links(request_id,operation_id) VALUES (?1,?2)",
        params![link.request_id, op],
    )?;
    let expected = if link.approve {
        RequestStatus::Pending
    } else {
        RequestStatus::Approved
    };
    if !db.transition_request_status(
        link.request_id,
        &[expected],
        status,
        Some(link.resolver_id),
        link.comment
            .as_deref()
            .or(Some(if status == RequestStatus::Installed {
                "Requested target already installed"
            } else {
                "Approved · awaiting installation"
            })),
    )? {
        bail!("request changed during admission");
    }
    Ok(())
}
