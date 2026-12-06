pub(crate) mod execute;
pub(crate) mod lifecycle;
pub(crate) mod pins;
pub mod removal;
pub mod review;
pub(crate) mod sources;
pub mod stage;
pub use sources::{stage_url, UrlStageRequest};
mod verified;

use std::collections::HashSet;
use std::sync::Arc;

use anyhow::{Context, Result};
use parking_lot::Mutex;

use crate::config::Config;
use crate::container::ContainerManager;
use crate::db::users::QueueAction;
use crate::db::Database;
use crate::dirs::QumaDirs;
use crate::forge::client::ForgeClient;

/// Determine whether a mod operation should be queued instead of applied immediately.
///
/// Returns true when: queue_changes is enabled, --force was NOT passed, and the server is running.
pub async fn should_queue(
    config: &Config,
    force: bool,
    dirs: &QumaDirs,
    container_mgr: Option<&ContainerManager>,
) -> Result<bool> {
    if !config.queue_changes || force {
        return Ok(false);
    }

    crate::server_detect::is_server_running(config, dirs, container_mgr).await
}

/// One application-owned flock, independent of temporarily inherited descriptors.
#[derive(Debug)]
pub(crate) struct ArchiveLease(std::fs::File);

impl Drop for ArchiveLease {
    fn drop(&mut self) {
        // Closing alone can keep flock held by an unrelated fork/try_clone duplicate.
        let _ = self.0.unlock();
    }
}

impl std::ops::Deref for ArchiveLease {
    type Target = std::fs::File;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl std::ops::DerefMut for ArchiveLease {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

/// Keep the inode leased through download and admission, including cloned staged ops.
#[derive(Clone, Debug)]
pub(crate) struct QueueArchive {
    path: std::path::PathBuf,
    _lease: Arc<ArchiveLease>,
}

impl std::ops::Deref for QueueArchive {
    type Target = std::path::Path;
    fn deref(&self) -> &Self::Target {
        &self.path
    }
}

impl AsRef<std::path::Path> for QueueArchive {
    fn as_ref(&self) -> &std::path::Path {
        &self.path
    }
}

/// Acquire ownership before publishing a unique producer path into the swept namespace.
/// Downloaders must write this inode in place, never replace it with a rename.
pub(crate) fn reserve_queue_archive(destination: &std::path::Path) -> Result<QueueArchive> {
    use anyhow::Context;
    let directory = destination
        .parent()
        .context("queue destination has no directory")?;
    let extension = destination
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or("archive");
    // Same-filesystem private creation closes the create-before-lock race. The
    // sweep is nonrecursive; a crashed unpublished preparation is never admitted.
    let private = directory.join(".preparing");
    std::fs::create_dir_all(&private)?;
    let file = tempfile::Builder::new()
        .prefix("queued-")
        .suffix(&format!(".{extension}"))
        .tempfile_in(&private)?;
    file.as_file()
        .try_lock()
        .context("lease producer archive")?;
    let path = directory.join(file.path().file_name().context("missing archive name")?);
    let file = file.persist_noclobber(&path)?;
    Ok(QueueArchive {
        path,
        _lease: Arc::new(ArchiveLease(file)),
    })
}

#[cfg(test)]
mod claimed_artifact_tests {
    #[test]
    fn producer_lease_protects_open_writer_until_last_owner_drops() {
        use std::io::Write;
        let root = tempfile::tempdir().unwrap();
        let dirs = crate::dirs::QumaDirs::from_legacy(root.path().into());
        std::fs::create_dir_all(dirs.queue_dir()).unwrap();
        let db = crate::db::Database::open(&dirs.db_path()).unwrap();
        let owner = super::reserve_queue_archive(&dirs.queue_dir().join("archive.zip")).unwrap();
        let clone = owner.clone();
        let path = owner.to_path_buf();
        let mut writer = std::fs::File::create(&path).unwrap();
        writer.write_all(b"partial ").unwrap();
        drop(owner);
        super::sweep_orphaned_archives(&dirs, &db);
        writer.write_all(b"finished").unwrap();
        drop(writer);
        assert_eq!(std::fs::read(&path).unwrap(), b"partial finished");
        drop(clone);
        super::sweep_orphaned_archives(&dirs, &db);
        assert!(
            !path.exists(),
            "abandoned preparation becomes an ordinary orphan"
        );
    }

    #[test]
    fn fix2_g1_last_application_owner_releases_inherited_description() {
        use std::io::Write;
        for inherited in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let dirs = crate::dirs::QumaDirs::from_legacy(root.path().into());
            std::fs::create_dir_all(dirs.queue_dir()).unwrap();
            let db = crate::db::Database::open(&dirs.db_path()).unwrap();
            let owner =
                super::reserve_queue_archive(&dirs.queue_dir().join("archive.zip")).unwrap();
            let logical_clone = owner.clone();
            let duplicate = inherited.then(|| owner._lease.try_clone().unwrap());
            let path = owner.to_path_buf();
            let mut writer = std::fs::File::create(&path).unwrap();
            writer.write_all(b"partial ").unwrap();
            drop(owner);
            super::sweep_orphaned_archives(&dirs, &db);
            assert!(
                path.exists(),
                "a real logical owner still protects its writer"
            );
            writer.write_all(b"finished").unwrap();
            drop(writer);
            assert_eq!(std::fs::read(&path).unwrap(), b"partial finished");
            drop(logical_clone);
            super::sweep_orphaned_archives(&dirs, &db);
            let retained_after_last_owner = path.exists();
            drop(duplicate);
            super::sweep_orphaned_archives(&dirs, &db);
            assert!(
                !path.exists(),
                "after all descriptors close cleanup must work"
            );
            assert!(
                !retained_after_last_owner,
                "last application owner must release the lease even with inherited={inherited}"
            );
        }
    }

    #[test]
    fn fix2_g1_independent_shared_owners_remain_protected() {
        let root = tempfile::tempdir().unwrap();
        let dirs = crate::dirs::QumaDirs::from_legacy(root.path().into());
        std::fs::create_dir_all(dirs.queue_dir()).unwrap();
        let db = crate::db::Database::open(&dirs.db_path()).unwrap();
        let producer = super::reserve_queue_archive(&dirs.queue_dir().join("archive.zip")).unwrap();
        let path = producer.to_path_buf();
        std::fs::write(&path, b"finished").unwrap();
        drop(producer);
        let first = std::fs::File::open(&path).unwrap();
        first.try_lock_shared().unwrap();
        let first = std::sync::Arc::new(super::ArchiveLease(first));
        let logical_clone = first.clone();
        let inherited = first.try_clone().unwrap();
        let second = std::fs::File::open(&path).unwrap();
        second.try_lock_shared().unwrap();
        let second = super::ArchiveLease(second);
        drop(first);
        super::sweep_orphaned_archives(&dirs, &db);
        assert!(path.exists());
        drop(logical_clone);
        super::sweep_orphaned_archives(&dirs, &db);
        assert!(
            path.exists(),
            "unlocking one description must not release the separate reader"
        );
        drop(second);
        super::sweep_orphaned_archives(&dirs, &db);
        assert!(
            !path.exists(),
            "only an unrelated inherited description remains"
        );
        drop(inherited);
    }

    #[test]
    fn reviewed_queue_producer_supports_extensionless_archive() {
        let root = tempfile::tempdir().unwrap();
        assert!(super::reserve_queue_archive(&root.path().join("download")).is_ok());
    }

    #[test]
    fn reviewed_queue_producer_cannot_reuse_claimed_artifact_path() {
        let root = tempfile::tempdir().unwrap();
        let original = root.path().join("same-second-same-slug.zip");
        std::fs::write(&original, b"claimed immutable bytes").unwrap();
        let next = super::reserve_queue_archive(&original).unwrap();
        assert_ne!(
            next.path, original,
            "producer must not open an already-owned path"
        );
        std::fs::write(next, b"new admission").unwrap();
        assert_eq!(std::fs::read(original).unwrap(), b"claimed immutable bytes");
    }
}

/// Remove orphaned archive files from the queue directory.
/// An archive is orphaned if no pending operation references it.
pub fn sweep_orphaned_archives(dirs: &QumaDirs, db: &crate::db::Database) {
    let queue_dir = dirs.queue_dir();
    if !queue_dir.exists() {
        return;
    }
    // Keep writer exclusion through unlink: admissions/claims in other processes
    // must not publish a reference after the snapshot but before cleanup.
    let Ok(_exclusion) =
        rusqlite::Transaction::new_unchecked(db.conn(), rusqlite::TransactionBehavior::Immediate)
    else {
        return;
    };
    let pending = match db.list_pending_ops() {
        Ok(ops) => ops,
        Err(_) => return,
    };
    let known_paths: HashSet<String> = pending
        .iter()
        .filter_map(|op| op.archive_path.clone())
        .collect();

    let known_targets: HashSet<_> = known_paths
        .iter()
        .filter_map(|path| std::fs::canonicalize(path).ok())
        .collect();
    if let Ok(entries) = std::fs::read_dir(&queue_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if let Some(path_str) = path.to_str() {
                let Ok(target) = path.canonicalize() else {
                    continue;
                };
                if !known_paths.contains(path_str) && !known_targets.contains(&target) {
                    if path.is_dir() {
                        continue;
                    }
                    let Ok(lease) = std::fs::File::open(&path) else {
                        continue;
                    };
                    // Producers acquire the file lease before SQLite admission. Never
                    // wait here while holding SQLite: skip live producers instead.
                    if lease.try_lock().is_err() {
                        continue;
                    }
                    tracing::debug!(path = path_str, "removing orphaned queued archive");
                    let _ = std::fs::remove_file(&path);
                }
            }
        }
    }
}

// ── Metadata helpers ─────────────────────────────────────────────────

/// Build metadata JSON, merging a version string with optional extra metadata.
pub(crate) fn build_metadata(version: &str, extra: Option<&str>) -> String {
    let mut map: serde_json::Map<String, serde_json::Value> = match extra {
        Some(m) => serde_json::from_str(m).unwrap_or_default(),
        None => serde_json::Map::new(),
    };
    map.insert(
        "version".to_string(),
        serde_json::Value::String(version.to_string()),
    );
    serde_json::Value::Object(map).to_string()
}

/// Build metadata for a dependency op. `queued_for` is an array of parent
/// forge_mod_ids that caused this dep to be queued. When cancelling a parent,
/// its ID is removed from the array; the dep is only cancelled when the array
/// is empty and no other ownership remains. Missing ownership markers on legacy
/// rows are deliberately ambiguous and must not authorize cascading deletion.
pub(crate) fn build_dep_metadata(version: &str, parent_forge_mod_id: i64) -> String {
    serde_json::json!({
        "version": version,
        "queued_for": [parent_forge_mod_id],
        "auto_dependency": true,
    })
    .to_string()
}

/// Extract version string from pending op metadata JSON.
pub fn extract_version_from_metadata(metadata: Option<&str>) -> Option<String> {
    metadata
        .and_then(|m| serde_json::from_str::<serde_json::Value>(m).ok())
        .and_then(|v| v.get("version")?.as_str().map(String::from))
}

/// Detect archive extension from download URL. SPT Forge serves both .zip and .7z.
pub(crate) fn archive_extension(download_url: &str) -> &'static str {
    if download_url.ends_with(".7z") {
        "7z"
    } else {
        "zip"
    }
}

/// Sanitize a slug for use in archive filenames. Replaces path separators and
/// traversal sequences to prevent directory traversal in queue archive names.
pub(crate) fn sanitize_slug(slug: &str) -> String {
    slug.replace(['/', '\\'], "-").replace("..", "-")
}

/// Extract `queued_for` parent forge_mod_ids from pending op metadata JSON.
pub fn extract_queued_for(metadata: Option<&str>) -> Vec<i64> {
    metadata
        .and_then(|m| serde_json::from_str::<serde_json::Value>(m).ok())
        .and_then(|v| v.get("queued_for")?.as_array().cloned())
        .map(|arr| arr.iter().filter_map(|v| v.as_i64()).collect())
        .unwrap_or_default()
}

// ── Staging types ────────────────────────────────────────────────────

pub struct StageRequest<'a> {
    pub forge_mod_id: i64,
    pub version_id: i64,
    pub mod_name: &'a str,
    pub slug: Option<&'a str>,
    pub queued_by: Option<&'a str>,
    pub metadata: Option<&'a str>,
}

/// The requested root's actual outcome, including concurrent installation with
/// no queued work; selected target labels are not inferred from installed state.
pub struct StageResult {
    pub dep_count: usize,
    pub already_staged: bool,
    pub target_state: stage::TargetState,
    pub version_id: Option<i64>,
    pub version: String,
    pub warning: Option<String>,
}

impl StageResult {
    fn from_draft(draft: &stage::StageDraft, receipt: stage::StageReceipt) -> Self {
        let warning = draft
            .ops
            .last()
            .and_then(|op| serde_json::from_str::<serde_json::Value>(&op.metadata).ok())
            .and_then(|metadata| {
                metadata
                    .get("fika_warning")
                    .and_then(|w| w.as_str())
                    .map(str::to_owned)
            });
        Self {
            dep_count: draft.dep_count(),
            already_staged: receipt.linked,
            target_state: receipt.target_state,
            version_id: receipt.version_id,
            version: receipt.version,
            warning,
        }
    }
}

// ── Stage + queue: mods ──────────────────────────────────────────────

/// Download a Forge mod archive and all uninstalled dependencies to queue_dir,
/// then insert pending operations for each. If any download fails, all archives
/// from this call are cleaned up and the error is returned.
pub async fn stage_and_queue_mod(
    forge: &ForgeClient,
    db: &Arc<Mutex<Database>>,
    dirs: &QumaDirs,
    req: &StageRequest<'_>,
) -> Result<StageResult> {
    let queue_dir = dirs.queue_dir();
    std::fs::create_dir_all(&queue_dir)?;

    // Track archives we download so we can clean up on failure
    let mut downloaded_archives: Vec<QueueArchive> = Vec::new();

    let result = async {
        let draft = stage_mod_inner(
            forge,
            db,
            dirs,
            req,
            &mut downloaded_archives,
            None,
            QueueAction::Install,
        )
        .await?;
        let _guard = crate::server_transition::acquire(dirs).await?;
        let receipt = stage::commit_staged(&db.lock(), &draft, None)?;
        Ok(StageResult::from_draft(&draft, receipt))
    }
    .await;
    cleanup_prepared(db, &downloaded_archives);
    result
}

/// Request-origin admission shares the exact Forge preparation and archive leases.
pub async fn stage_request_mod(
    forge: &ForgeClient,
    db: &Arc<Mutex<Database>>,
    dirs: &QumaDirs,
    req: &StageRequest<'_>,
    request: stage::RequestLink,
    target: &crate::forge::models::ForgeVersion,
) -> Result<stage::StageReceipt> {
    anyhow::ensure!(
        target.id == req.version_id,
        "prepared request target differs"
    );
    let mut downloaded = Vec::new();
    let result = async {
        {
            let _guard = crate::server_transition::acquire(dirs).await?;
            if let Some(receipt) =
                stage::commit_if_installed(&db.lock(), req.forge_mod_id, target, &request)?
            {
                return Ok(receipt);
            }
        }
        std::fs::create_dir_all(dirs.queue_dir()).context(stage::StageFailure::Preparation)?;
        let draft = stage_mod_inner(
            forge,
            db,
            dirs,
            req,
            &mut downloaded,
            Some(target),
            QueueAction::Install,
        )
        .await
        .map_err(|error| {
            if error.downcast_ref::<stage::StageFailure>().is_some() {
                error
            } else {
                error.context(stage::StageFailure::Preparation)
            }
        })?;
        let _guard = crate::server_transition::acquire(dirs).await?;
        stage::commit_staged(&db.lock(), &draft, Some(request))
    }
    .await;
    cleanup_prepared(db, &downloaded);
    result
}

fn cleanup_prepared(db: &Arc<Mutex<Database>>, archives: &[QueueArchive]) {
    // Unique paths from this preparation only, and keep leases until after commit.
    let Ok(ops) = db.lock().list_pending_ops() else {
        return;
    };
    for archive in archives {
        if !ops
            .iter()
            .any(|op| op.archive_path.as_deref() == archive.to_str())
        {
            let _ = std::fs::remove_file(archive);
        }
    }
}

/// Collected fields for a single pending operation ready to insert.
struct StagedOp {
    action: QueueAction,
    forge_mod_id: Option<i64>,
    forge_version_id: Option<i64>,
    mod_name: String,
    metadata: String,
    item_type: &'static str,
    forge_addon_id: Option<i64>,
    source: &'static str,
    archive_path: QueueArchive,
    source_url: String,
}

impl QueueArchive {
    pub(crate) fn capture_artifact(
        &self,
    ) -> std::io::Result<crate::db::queue_review::CapturedArtifact> {
        self.path
            .to_str()
            .ok_or_else(|| std::io::Error::other("queue path is not UTF-8"))?;
        let captured = crate::db::queue_review::capture_open_artifact(&self._lease)?;
        captured.validate_path(&self.path)?;
        Ok(captured)
    }
}

async fn stage_mod_inner(
    forge: &ForgeClient,
    db: &Arc<Mutex<Database>>,
    dirs: &QumaDirs,
    req: &StageRequest<'_>,
    downloaded: &mut Vec<QueueArchive>,
    known_target: Option<&crate::forge::models::ForgeVersion>,
    action: QueueAction,
) -> Result<stage::StageDraft> {
    let queue_dir = dirs.queue_dir();

    // 1. Resolve version to get download URL
    let forge_mod = forge.get_mod(req.forge_mod_id, false).await?;
    let version = if let Some(target) = known_target {
        anyhow::ensure!(
            target.id == req.version_id,
            "prepared target differs from selected version"
        );
        target.clone()
    } else {
        forge
            .get_versions(req.forge_mod_id, None)
            .await?
            .into_iter()
            .find(|v| v.id == req.version_id)
            .ok_or_else(|| {
                anyhow::anyhow!("version {} not found for {}", req.version_id, req.mod_name)
            })?
    };
    let download_url = version.link.as_deref().ok_or_else(|| {
        anyhow::anyhow!("no download link for {} v{}", req.mod_name, version.version)
    })?;

    // 2. Resolve dependencies
    let dep_nodes = forge
        .get_dependencies(
            &[(&req.forge_mod_id.to_string(), &version.version)],
            &crate::spt::detect::read_spt_version(&dirs.spt_server)?.spt_version,
        )
        .await?;

    let pins = pins::capture(req.forge_mod_id, req.version_id, &dep_nodes)?;
    let mut main_metadata: serde_json::Value = serde_json::from_str(&pins::metadata(
        &build_metadata(&version.version, req.metadata),
        req.forge_mod_id,
        &pins,
    )?)?;
    if action == QueueAction::Update {
        let installed = review::installed_mod(&db.lock(), req.forge_mod_id)?
            .context("update target is not installed")?;
        let installed = serde_json::to_value(installed)?;
        if let Some(expected) = main_metadata.get("installed_target") {
            anyhow::ensure!(
                *expected == installed,
                "installed update target changed before preparation; refresh selection"
            );
        }
        main_metadata["installed_target"] = installed;
    }
    if db
        .lock()
        .get_mod_by_forge_id(crate::config::FIKA_CLIENT_FORGE_ID)?
        .is_some()
    {
        use crate::forge::models::FikaCompat;
        let warning = match version.fika_compatibility {
            Some(FikaCompat::Incompatible) => Some("is Fika INCOMPATIBLE"),
            Some(FikaCompat::Unknown) => Some("has unknown Fika compatibility"),
            _ => None,
        };
        if let Some(warning) = warning {
            main_metadata["fika_warning"] =
                format!("{} v{} {warning}", req.mod_name, version.version).into();
        }
    }
    let main_metadata = main_metadata.to_string();
    let retained_root = {
        let existing = {
            let db = db.lock();
            db.pending_for_policy(
                &format!("mod:forge:{}", req.forge_mod_id),
                action,
                crate::db::queue_review::ReviewPolicy::ReviewRequired,
            )
            .context(stage::StageFailure::Conflict)?;
            db.get_pending_op_by_forge_id(req.forge_mod_id, action)?
        };
        existing
            .map(|op| {
                stage::PreparedReuse::capture_target(
                    op,
                    action,
                    req.version_id,
                    &version.version,
                    &main_metadata,
                )
            })
            .transpose()
            .context(stage::StageFailure::Conflict)?
    };
    let direct_nodes = dep_nodes
        .iter()
        .find(|node| node.id == req.forge_mod_id)
        .map_or(dep_nodes.as_slice(), |node| node.dependencies.as_slice());
    let (mut staged_ops, reused) = prepare_dependencies(
        forge,
        db,
        dirs,
        direct_nodes,
        &pins,
        DependencyOwner::Mod(req.forge_mod_id),
        downloaded,
    )
    .await?;

    // 4. Download main mod archive
    let timestamp = chrono::Utc::now().format("%Y%m%d%H%M%S");
    let slug = sanitize_slug(
        req.slug
            .unwrap_or_else(|| forge_mod.slug.as_deref().unwrap_or("mod")),
    );
    let ext = archive_extension(download_url);
    let dest =
        crate::queue::reserve_queue_archive(&queue_dir.join(format!("{timestamp}-{slug}.{ext}")))?;
    downloaded.push(dest.clone());
    forge.download_file(download_url, &dest).await?;

    staged_ops.push(StagedOp {
        action,
        forge_mod_id: Some(req.forge_mod_id),
        forge_version_id: Some(req.version_id),
        mod_name: req.mod_name.to_string(),
        metadata: main_metadata,
        item_type: "mod",
        forge_addon_id: None,
        source: "forge",
        archive_path: dest,
        source_url: download_url.to_string(),
    });

    // === INSERT PHASE ===
    // All downloads succeeded. Batch-insert all ops in a single SQLite transaction.
    let artifacts = staged_ops
        .iter()
        .map(|op| op.archive_path.capture_artifact())
        .collect::<std::io::Result<Vec<_>>>()?;
    Ok(stage::StageDraft {
        ops: staged_ops,
        artifacts,
        reused,
        retained_root,
        queued_by: req.queued_by.map(str::to_owned),
    })
}

#[derive(Clone, Copy)]
enum DependencyOwner {
    Mod(i64),
    Addon(i64),
}

#[allow(clippy::too_many_arguments)]
async fn prepare_dependencies(
    forge: &ForgeClient,
    db: &Arc<Mutex<Database>>,
    dirs: &QumaDirs,
    nodes: &[crate::forge::models::DependencyNode],
    pins: &pins::Pins,
    owner: DependencyOwner,
    downloaded: &mut Vec<QueueArchive>,
) -> Result<(Vec<StagedOp>, Vec<stage::PreparedReuse>)> {
    let queue_dir = dirs.queue_dir();
    let mut deps_to_install = Vec::new();
    let mut skipped_conflicts = Vec::new();
    {
        let db_guard = db.lock();
        crate::cli::install::collect_deps_to_install(
            nodes,
            &db_guard,
            &mut deps_to_install,
            &mut skipped_conflicts,
        )?;
    }

    if !skipped_conflicts.is_empty() {
        tracing::warn!(
            count = skipped_conflicts.len(),
            names = ?skipped_conflicts,
            "skipped conflicting dependencies"
        );
    }

    // === DOWNLOAD PHASE ===
    // Download all archives first. If any download fails, clean up and return
    // error — DB is never touched.
    let mut staged_ops: Vec<StagedOp> = Vec::new();
    let mut reused = Vec::new();

    // 3. Download each uninstalled dep
    let mut visited: HashSet<i64> = HashSet::new();
    if let DependencyOwner::Mod(id) = owner {
        visited.insert(id);
    }

    for dep in &deps_to_install {
        if !visited.insert(dep.mod_id) {
            continue;
        }

        // Snapshot under the DB mutex; lease/hash outside it. Admission must
        // revalidate this exact row and evidence, not re-find a numeric pin.
        let existing = {
            let db = db.lock();
            if db
                .pending_for_policy(
                    &format!("mod:forge:{}", dep.mod_id),
                    QueueAction::Install,
                    crate::db::queue_review::ReviewPolicy::ReviewRequired,
                )
                .context(stage::StageFailure::Conflict)?
            {
                db.get_pending_op_by_forge_id(dep.mod_id, QueueAction::Install)?
            } else {
                None
            }
        };
        if let Some(op) = existing {
            reused.push(
                stage::PreparedReuse::capture(
                    op,
                    dep.version_id,
                    &dep.version,
                    &pins::metadata("{}", dep.mod_id, pins)?,
                )
                .context(stage::StageFailure::Conflict)?,
            );
            continue;
        }

        // Resolve download URL for this dep
        let dep_versions = forge.get_versions(dep.mod_id, None).await?;
        let dep_version = dep_versions
            .iter()
            .find(|v| v.id == dep.version_id)
            .ok_or_else(|| {
                anyhow::anyhow!("version {} for dep {} not found", dep.version_id, dep.name)
            })?;
        anyhow::ensure!(
            dep_version.version == dep.version,
            "selected dependency version label changed"
        );
        let dep_url = dep_version.link.as_deref().ok_or_else(|| {
            anyhow::anyhow!("no download link for dep {} v{}", dep.name, dep.version)
        })?;

        // Download dep archive
        let timestamp = chrono::Utc::now().format("%Y%m%d%H%M%S");
        let dep_slug = sanitize_slug(
            &forge
                .get_mod(dep.mod_id, false)
                .await?
                .slug
                .unwrap_or_else(|| dep.name.clone()),
        );
        let ext = archive_extension(dep_url);
        let dest = crate::queue::reserve_queue_archive(
            &queue_dir.join(format!("{timestamp}-{dep_slug}.{ext}")),
        )?;
        downloaded.push(dest.clone());
        forge.download_file(dep_url, &dest).await?;

        let dep_metadata = pins::metadata(
            &match owner {
                DependencyOwner::Mod(id) => build_dep_metadata(&dep.version, id),
                DependencyOwner::Addon(id) => serde_json::json!({"version":dep.version,"queued_for":[],"queued_for_addons":[id],"auto_dependency":true}).to_string(),
            },
            dep.mod_id,
            pins,
        )?;

        staged_ops.push(StagedOp {
            action: QueueAction::Install,
            forge_mod_id: Some(dep.mod_id),
            forge_version_id: Some(dep.version_id),
            mod_name: dep.name.clone(),
            metadata: dep_metadata,
            item_type: "mod",
            forge_addon_id: None,
            source: "forge",
            archive_path: dest,
            source_url: dep_url.to_string(),
        });
    }

    Ok((staged_ops, reused))
}

// ── Stage + queue: updates ───────────────────────────────────────────

/// Stage a Forge mod update — downloads the new version archive and queues the update.
/// Dependencies are resolved for the new version: any uninstalled deps are downloaded
/// and queued as installs (deps before the update).
pub async fn stage_and_queue_update(
    forge: &ForgeClient,
    db: &Arc<Mutex<Database>>,
    dirs: &QumaDirs,
    forge_mod_id: i64,
    version_id: i64,
    mod_name: &str,
    queued_by: Option<&str>,
) -> Result<StageResult> {
    let req = StageRequest {
        forge_mod_id,
        version_id,
        mod_name,
        slug: None,
        queued_by,
        metadata: None,
    };
    stage_update_target(forge, db, dirs, &req, None).await
}

/// Preserve an already validated offered target through preparation; legacy
/// callers without an offer still resolve the requested numeric pin normally.
pub(crate) async fn stage_update_target(
    forge: &ForgeClient,
    db: &Arc<Mutex<Database>>,
    dirs: &QumaDirs,
    req: &StageRequest<'_>,
    target: Option<&crate::forge::models::ForgeVersion>,
) -> Result<StageResult> {
    std::fs::create_dir_all(dirs.queue_dir())?;
    let mut downloaded = Vec::new();
    let result = async {
        let draft = stage_mod_inner(
            forge,
            db,
            dirs,
            req,
            &mut downloaded,
            target,
            QueueAction::Update,
        )
        .await?;
        let _guard = crate::server_transition::acquire(dirs).await?;
        let receipt = stage::commit_staged(&db.lock(), &draft, None)?;
        Ok(StageResult::from_draft(&draft, receipt))
    }
    .await;
    cleanup_prepared(db, &downloaded);
    result
}

// ── Stage + queue: addons ────────────────────────────────────────────

/// Stage a Forge addon install/update — downloads the archive and queues the operation.
/// Captures the selected add-on's prerequisite forest and exact installed parent;
/// Apply and recovery use those frozen identities without a Forge API call.
#[allow(clippy::too_many_arguments)]
pub async fn stage_and_queue_addon(
    forge: &ForgeClient,
    db: &Arc<Mutex<Database>>,
    dirs: &QumaDirs,
    action: QueueAction,
    forge_addon_id: i64,
    version_id: i64,
    addon_name: &str,
    parent_forge_mod_id: i64,
    queued_by: Option<&str>,
) -> Result<stage::StageReceipt> {
    let addon = forge.get_addon(forge_addon_id, false).await?;
    anyhow::ensure!(
        addon.mod_id == Some(parent_forge_mod_id),
        "add-on belongs to a different parent"
    );
    let versions = forge.get_addon_versions(forge_addon_id).await?;
    let version = versions
        .iter()
        .find(|v| v.id == version_id)
        .context("add-on version not found")?;
    let url = version
        .link
        .as_deref()
        .context("add-on has no download link")?;
    let nodes = forge
        .get_addon_dependencies(
            &[(&forge_addon_id.to_string(), &version.version)],
            &crate::spt::detect::read_spt_version(&dirs.spt_server)?.spt_version,
        )
        .await?;
    let (graph, flat) = pins::capture_forest(&nodes)?;
    let mut targets = serde_json::Map::new();
    let mut prerequisites = Vec::new();
    {
        let db = db.lock();
        for node in &flat {
            let selected = node
                .latest_compatible_version
                .as_ref()
                .context("missing selected version")?;
            let installed = review::installed_mod(&db, node.id)?;
            if let Some(old) = &installed {
                anyhow::ensure!(
                    old.forge_version_id == Some(selected.id) && old.version == selected.version,
                    "installed prerequisite conflicts with selected add-on pin"
                );
            }
            targets.insert(node.id.to_string(), serde_json::json!({"version_id":selected.id,"version":selected.version,"installed":installed}));
            prerequisites.push(review::Prerequisite {
                forge_mod_id: node.id,
                version_id: selected.id,
            });
        }
    }
    let mut metadata = serde_json::json!({
        "version": version.version, "dependencies": prerequisites,
        "dependency_graph": graph, "prerequisite_targets": targets, "parent_forge_mod_id": parent_forge_mod_id,
        "mod_version_constraint": version.mod_version_constraint,
    });
    {
        let db = db.lock();
        let parent = review::installed_mod(&db, parent_forge_mod_id)?
            .context("add-on parent is not installed")?;
        if let Some(constraint) = &version.mod_version_constraint {
            anyhow::ensure!(
                crate::cli::common::version_satisfies_constraint(&parent.version, constraint),
                "add-on version does not support installed parent"
            );
        }
        if action == QueueAction::Update {
            anyhow::ensure!(
                review::installed_addon(&db, forge_addon_id)?
                    .is_some_and(|old| old.parent_mod_id == Some(parent.local_id)),
                "add-on installed parent differs"
            );
        }
        metadata["parent_target"] = serde_json::to_value(parent)?;
        if action == QueueAction::Update {
            metadata["installed_target"] = serde_json::to_value(
                review::installed_addon(&db, forge_addon_id)?.context("add-on is not installed")?,
            )?;
        }
    }
    sources::stage_other(
        forge,
        db,
        dirs,
        sources::OtherRequest {
            action,
            addon_id: Some(forge_addon_id),
            version_id: Some(version_id),
            name: addon_name,
            url,
            metadata,
            queued_by,
            mod_dependencies: flat,
        },
    )
    .await
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn should_queue_disabled_in_config() {
        let mut config = Config::default();
        config.queue_changes = false;
        let dirs = QumaDirs::from_legacy(PathBuf::from("/nonexistent"));
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let result = rt.block_on(should_queue(&config, false, &dirs, None));
        assert!(!result.unwrap());
    }

    #[test]
    fn should_queue_force_overrides() {
        let config = Config::default();
        let dirs = QumaDirs::from_legacy(PathBuf::from("/nonexistent"));
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let result = rt.block_on(should_queue(&config, true, &dirs, None));
        assert!(!result.unwrap());
    }

    #[test]
    fn build_metadata_version_only() {
        let m = build_metadata("1.2.3", None);
        let v: serde_json::Value = serde_json::from_str(&m).unwrap();
        assert_eq!(v["version"], "1.2.3");
    }

    #[test]
    fn build_metadata_merges_extra() {
        let m = build_metadata("2.0.0", Some(r#"{"foo":"bar"}"#));
        let v: serde_json::Value = serde_json::from_str(&m).unwrap();
        assert_eq!(v["version"], "2.0.0");
        assert_eq!(v["foo"], "bar");
    }

    #[test]
    fn build_metadata_overwrites_version_in_extra() {
        let m = build_metadata("3.0.0", Some(r#"{"version":"old"}"#));
        let v: serde_json::Value = serde_json::from_str(&m).unwrap();
        assert_eq!(v["version"], "3.0.0");
    }

    #[test]
    fn build_dep_metadata_structure() {
        let m = build_dep_metadata("1.0.0", 42);
        let v: serde_json::Value = serde_json::from_str(&m).unwrap();
        assert_eq!(v["version"], "1.0.0");
        assert_eq!(v["queued_for"], serde_json::json!([42]));
    }

    #[test]
    fn extract_version_from_metadata_present() {
        let m = r#"{"version":"1.2.3","other":"stuff"}"#;
        assert_eq!(
            extract_version_from_metadata(Some(m)),
            Some("1.2.3".to_string())
        );
    }

    #[test]
    fn extract_version_from_metadata_missing() {
        assert_eq!(extract_version_from_metadata(None), None);
        assert_eq!(
            extract_version_from_metadata(Some(r#"{"other":"stuff"}"#)),
            None
        );
    }

    #[test]
    fn extract_version_from_metadata_invalid_json() {
        assert_eq!(extract_version_from_metadata(Some("not json")), None);
    }

    #[test]
    fn archive_extension_detects_7z() {
        assert_eq!(archive_extension("https://example.com/mod.7z"), "7z");
    }

    #[test]
    fn archive_extension_defaults_to_zip() {
        assert_eq!(archive_extension("https://example.com/mod.zip"), "zip");
        assert_eq!(archive_extension("https://example.com/mod.tar.gz"), "zip");
        assert_eq!(archive_extension("https://example.com/mod"), "zip");
    }

    #[test]
    fn sanitize_slug_replaces_path_separators() {
        assert_eq!(sanitize_slug("safe-slug"), "safe-slug");
        assert_eq!(sanitize_slug("../../../etc/passwd"), "------etc-passwd");
        assert_eq!(sanitize_slug("foo/bar"), "foo-bar");
        assert_eq!(sanitize_slug("foo\\bar"), "foo-bar");
        assert_eq!(sanitize_slug("normal"), "normal");
    }

    #[test]
    fn extract_queued_for_parses_array() {
        let meta = r#"{"version":"1.0","queued_for":[42,99]}"#;
        assert_eq!(extract_queued_for(Some(meta)), vec![42, 99]);
    }

    #[test]
    fn extract_queued_for_handles_missing() {
        assert!(extract_queued_for(None).is_empty());
        assert!(extract_queued_for(Some(r#"{"version":"1.0"}"#)).is_empty());
        assert!(extract_queued_for(Some("bad json")).is_empty());
    }
}
