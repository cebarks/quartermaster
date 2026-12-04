pub(crate) mod execute;
mod pins;
pub mod removal;
pub mod review;
mod verified;

use std::collections::HashSet;
use std::sync::Arc;

use anyhow::Result;
use parking_lot::Mutex;

use crate::config::Config;
use crate::container::ContainerManager;
use crate::db::users::{InsertPendingOp, QueueAction};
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

/// Keep the inode leased through download and admission, including cloned staged ops.
#[derive(Clone, Debug)]
pub(crate) struct QueueArchive {
    path: std::path::PathBuf,
    _lease: Arc<std::fs::File>,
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
        _lease: Arc::new(file),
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
/// is empty.
pub(crate) fn build_dep_metadata(version: &str, parent_forge_mod_id: i64) -> String {
    serde_json::json!({
        "version": version,
        "queued_for": [parent_forge_mod_id],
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

pub struct StageResult {
    pub dep_count: usize,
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

    let result = stage_mod_inner(forge, db, dirs, req, &mut downloaded_archives).await;

    if result.is_err() {
        for path in &downloaded_archives {
            let _ = std::fs::remove_file(path);
        }
    }

    result
}

/// Collected fields for a single pending operation ready to insert.
struct StagedOp {
    action: QueueAction,
    forge_mod_id: Option<i64>,
    forge_version_id: Option<i64>,
    mod_name: String,
    metadata: String,
    item_type: &'static str,
    archive_path: QueueArchive,
    source_url: String,
}

impl QueueArchive {
    pub(crate) fn capture_artifact(&self) -> std::io::Result<(String, i64)> {
        let path = self
            .path
            .to_str()
            .ok_or_else(|| std::io::Error::other("queue path is not UTF-8"))?;
        crate::db::queue_review::capture_artifact(path)
    }
}

async fn stage_mod_inner(
    forge: &ForgeClient,
    db: &Arc<Mutex<Database>>,
    dirs: &QumaDirs,
    req: &StageRequest<'_>,
    downloaded: &mut Vec<QueueArchive>,
) -> Result<StageResult> {
    let queue_dir = dirs.queue_dir();

    // 1. Resolve version to get download URL
    let forge_mod = forge.get_mod(req.forge_mod_id, false).await?;
    let versions = forge.get_versions(req.forge_mod_id, None).await?;
    let version = versions
        .iter()
        .find(|v| v.id == req.version_id)
        .ok_or_else(|| {
            anyhow::anyhow!("version {} not found for {}", req.version_id, req.mod_name)
        })?;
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
    let mut deps_to_install = Vec::new();
    let mut skipped_conflicts = Vec::new();
    {
        let db_guard = db.lock();
        crate::cli::install::collect_deps_to_install(
            &dep_nodes,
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
    visited.insert(req.forge_mod_id);

    for dep in &deps_to_install {
        if !visited.insert(dep.mod_id) {
            continue;
        }

        // Read-only early check; link only in the final admission transaction.
        if db.lock().pending_for_policy(
            &format!("mod:forge:{}", dep.mod_id),
            QueueAction::Install,
            crate::db::queue_review::ReviewPolicy::ReviewRequired,
        )? {
            reused.push((dep.mod_id, dep.version_id));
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
        forge.download_file(dep_url, &dest).await?;
        downloaded.push(dest.clone());

        let dep_metadata = pins::metadata(
            &build_dep_metadata(&dep.version, req.forge_mod_id),
            dep.mod_id,
            &pins,
        )?;

        staged_ops.push(StagedOp {
            action: QueueAction::Install,
            forge_mod_id: Some(dep.mod_id),
            forge_version_id: Some(dep.version_id),
            mod_name: dep.name.clone(),
            metadata: dep_metadata,
            item_type: "mod",
            archive_path: dest,
            source_url: dep_url.to_string(),
        });
    }

    // 4. Download main mod archive
    let timestamp = chrono::Utc::now().format("%Y%m%d%H%M%S");
    let slug = sanitize_slug(
        req.slug
            .unwrap_or_else(|| forge_mod.slug.as_deref().unwrap_or("mod")),
    );
    let ext = archive_extension(download_url);
    let dest =
        crate::queue::reserve_queue_archive(&queue_dir.join(format!("{timestamp}-{slug}.{ext}")))?;
    forge.download_file(download_url, &dest).await?;
    downloaded.push(dest.clone());

    let main_metadata = pins::metadata(
        &build_metadata(&version.version, req.metadata),
        req.forge_mod_id,
        &pins,
    )?;

    staged_ops.push(StagedOp {
        action: QueueAction::Install,
        forge_mod_id: Some(req.forge_mod_id),
        forge_version_id: Some(req.version_id),
        mod_name: req.mod_name.to_string(),
        metadata: main_metadata,
        item_type: "mod",
        archive_path: dest,
        source_url: download_url.to_string(),
    });

    // === INSERT PHASE ===
    // All downloads succeeded. Batch-insert all ops in a single SQLite transaction.
    let artifacts = staged_ops
        .iter()
        .map(|op| op.archive_path.capture_artifact())
        .collect::<std::io::Result<Vec<_>>>()?;
    let dep_count = staged_ops.len() - 1; // last op is the main mod
    {
        let db_guard = db.lock();
        let tx = rusqlite::Transaction::new_unchecked(
            db_guard.conn(),
            rusqlite::TransactionBehavior::Immediate,
        )?;
        for (op, artifact) in staged_ops.iter().zip(&artifacts) {
            db_guard.insert_pending_op_captured(
                &InsertPendingOp {
                    origin: "web",
                    review_policy: crate::db::queue_review::ReviewPolicy::ReviewRequired,
                    action: op.action,
                    forge_mod_id: op.forge_mod_id,
                    forge_version_id: op.forge_version_id,
                    mod_name: &op.mod_name,
                    metadata: Some(&op.metadata),
                    queued_by: req.queued_by,
                    item_type: op.item_type,
                    forge_addon_id: None,
                    archive_path: Some(op.archive_path.to_str().expect("valid UTF-8 path")),
                    source: "forge",
                    source_url: Some(&op.source_url),
                },
                Some(artifact),
            )?;
        }
        for (dep, version) in reused {
            db_guard.link_pending_dependency(
                dep,
                version,
                req.forge_mod_id,
                crate::db::queue_review::ReviewPolicy::ReviewRequired,
            )?;
        }
        tx.commit()?;
    }

    Ok(StageResult { dep_count })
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
    let queue_dir = dirs.queue_dir();
    std::fs::create_dir_all(&queue_dir)?;

    let mut downloaded_archives: Vec<QueueArchive> = Vec::new();

    let result = stage_update_inner(
        forge,
        db,
        dirs,
        forge_mod_id,
        version_id,
        mod_name,
        queued_by,
        &mut downloaded_archives,
    )
    .await;

    if result.is_err() {
        for path in &downloaded_archives {
            let _ = std::fs::remove_file(path);
        }
    }

    result
}

#[allow(clippy::too_many_arguments)]
async fn stage_update_inner(
    forge: &ForgeClient,
    db: &Arc<Mutex<Database>>,
    dirs: &QumaDirs,
    forge_mod_id: i64,
    version_id: i64,
    mod_name: &str,
    queued_by: Option<&str>,
    downloaded: &mut Vec<QueueArchive>,
) -> Result<StageResult> {
    let queue_dir = dirs.queue_dir();

    // Resolve version
    let versions = forge.get_versions(forge_mod_id, None).await?;
    let version = versions
        .iter()
        .find(|v| v.id == version_id)
        .ok_or_else(|| anyhow::anyhow!("version {} not found", version_id))?;
    let download_url = version
        .link
        .as_deref()
        .ok_or_else(|| anyhow::anyhow!("no download link for {} v{}", mod_name, version.version))?;

    // Resolve deps for the new version — queue installs for any uninstalled
    let dep_nodes = forge
        .get_dependencies(
            &[(&forge_mod_id.to_string(), &version.version)],
            &crate::spt::detect::read_spt_version(&dirs.spt_server)?.spt_version,
        )
        .await?;

    let pins = pins::capture(forge_mod_id, version_id, &dep_nodes)?;
    // A resolved response may wrap the requested (already installed) root.
    // Collect its children, otherwise collect_deps_to_install skips that subtree.
    let direct_nodes = dep_nodes
        .iter()
        .find(|node| node.id == forge_mod_id)
        .map_or(dep_nodes.as_slice(), |node| node.dependencies.as_slice());
    let mut deps_to_install = Vec::new();
    let mut skipped = Vec::new();
    {
        let db_guard = db.lock();
        crate::cli::install::collect_deps_to_install(
            direct_nodes,
            &db_guard,
            &mut deps_to_install,
            &mut skipped,
        )?;
    }

    // === DOWNLOAD PHASE ===
    let mut staged_ops: Vec<StagedOp> = Vec::new();
    let mut reused = Vec::new();

    let mut visited: HashSet<i64> = HashSet::new();
    visited.insert(forge_mod_id);

    for dep in &deps_to_install {
        if !visited.insert(dep.mod_id) {
            continue;
        }
        // Read-only early check; link only in the final admission transaction.
        if db.lock().pending_for_policy(
            &format!("mod:forge:{}", dep.mod_id),
            QueueAction::Install,
            crate::db::queue_review::ReviewPolicy::ReviewRequired,
        )? {
            reused.push((dep.mod_id, dep.version_id));
            continue;
        }

        let dep_versions = forge.get_versions(dep.mod_id, None).await?;
        let dep_ver = dep_versions
            .iter()
            .find(|v| v.id == dep.version_id)
            .ok_or_else(|| anyhow::anyhow!("dep version not found for {}", dep.name))?;
        let dep_url = dep_ver
            .link
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("no download link for dep {}", dep.name))?;

        let timestamp = chrono::Utc::now().format("%Y%m%d%H%M%S");
        let dep_mod_info = forge.get_mod(dep.mod_id, false).await?;
        let dep_slug = sanitize_slug(&dep_mod_info.slug.unwrap_or_else(|| dep.name.clone()));
        let ext = archive_extension(dep_url);
        let dest = crate::queue::reserve_queue_archive(
            &queue_dir.join(format!("{timestamp}-{dep_slug}.{ext}")),
        )?;
        forge.download_file(dep_url, &dest).await?;
        downloaded.push(dest.clone());

        let dep_metadata = pins::metadata(
            &build_dep_metadata(&dep.version, forge_mod_id),
            dep.mod_id,
            &pins,
        )?;

        staged_ops.push(StagedOp {
            action: QueueAction::Install,
            forge_mod_id: Some(dep.mod_id),
            forge_version_id: Some(dep.version_id),
            mod_name: dep.name.clone(),
            metadata: dep_metadata,
            item_type: "mod",
            archive_path: dest,
            source_url: dep_url.to_string(),
        });
    }

    // Download main mod archive
    let timestamp = chrono::Utc::now().format("%Y%m%d%H%M%S");
    let mod_info = forge.get_mod(forge_mod_id, false).await?;
    let slug = sanitize_slug(&mod_info.slug.unwrap_or_else(|| mod_name.to_string()));
    let ext = archive_extension(download_url);
    let dest =
        crate::queue::reserve_queue_archive(&queue_dir.join(format!("{timestamp}-{slug}.{ext}")))?;
    forge.download_file(download_url, &dest).await?;
    downloaded.push(dest.clone());

    let update_metadata =
        pins::metadata(&build_metadata(&version.version, None), forge_mod_id, &pins)?;

    staged_ops.push(StagedOp {
        action: QueueAction::Update,
        forge_mod_id: Some(forge_mod_id),
        forge_version_id: Some(version_id),
        mod_name: mod_name.to_string(),
        metadata: update_metadata,
        item_type: "mod",
        archive_path: dest,
        source_url: download_url.to_string(),
    });

    // === INSERT PHASE ===
    // All downloads succeeded. Batch-insert in a single SQLite transaction.
    let artifacts = staged_ops
        .iter()
        .map(|op| op.archive_path.capture_artifact())
        .collect::<std::io::Result<Vec<_>>>()?;
    let dep_count = staged_ops.len() - 1;
    {
        let db_guard = db.lock();
        let tx = rusqlite::Transaction::new_unchecked(
            db_guard.conn(),
            rusqlite::TransactionBehavior::Immediate,
        )?;
        for (op, artifact) in staged_ops.iter().zip(&artifacts) {
            db_guard.insert_pending_op_captured(
                &InsertPendingOp {
                    origin: "web",
                    review_policy: crate::db::queue_review::ReviewPolicy::ReviewRequired,
                    action: op.action,
                    forge_mod_id: op.forge_mod_id,
                    forge_version_id: op.forge_version_id,
                    mod_name: &op.mod_name,
                    metadata: Some(&op.metadata),
                    queued_by,
                    item_type: op.item_type,
                    forge_addon_id: None,
                    archive_path: Some(op.archive_path.to_str().expect("valid UTF-8 path")),
                    source: "forge",
                    source_url: Some(&op.source_url),
                },
                Some(artifact),
            )?;
        }
        for (dep, version) in reused {
            db_guard.link_pending_dependency(
                dep,
                version,
                forge_mod_id,
                crate::db::queue_review::ReviewPolicy::ReviewRequired,
            )?;
        }
        tx.commit()?;
    }

    Ok(StageResult { dep_count })
}

// ── Stage + queue: addons ────────────────────────────────────────────

/// Stage a Forge addon install/update — downloads the archive and queues the operation.
/// Addons have no dependency resolution. Stores `parent_forge_mod_id` in metadata so
/// `apply_addon_install` can find the parent mod at apply time without a Forge API call.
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
) -> Result<()> {
    let queue_dir = dirs.queue_dir();
    std::fs::create_dir_all(&queue_dir)?;

    let addon = forge.get_addon(forge_addon_id, true).await?;
    let versions = addon.versions.unwrap_or_default();
    let version = versions
        .iter()
        .find(|v| v.id == version_id)
        .ok_or_else(|| {
            anyhow::anyhow!("version {} not found for addon {}", version_id, addon_name)
        })?;
    let download_url = version.link.as_deref().ok_or_else(|| {
        anyhow::anyhow!(
            "no download link for addon {} v{}",
            addon_name,
            version.version
        )
    })?;

    let timestamp = chrono::Utc::now().format("%Y%m%d%H%M%S");
    let slug = sanitize_slug(addon.slug.as_deref().unwrap_or("addon"));
    let ext = archive_extension(download_url);
    let dest =
        crate::queue::reserve_queue_archive(&queue_dir.join(format!("{timestamp}-{slug}.{ext}")))?;
    forge.download_file(download_url, &dest).await?;

    // Store parent_forge_mod_id, version, and mod_version_constraint in metadata
    // so apply can find the parent mod without a Forge API call
    let mut meta = serde_json::json!({
        "version": version.version,
        "parent_forge_mod_id": parent_forge_mod_id,
    });
    if let Some(ref constraint) = version.mod_version_constraint {
        meta["mod_version_constraint"] = serde_json::Value::String(constraint.clone());
    }
    let metadata = meta.to_string();

    let db_guard = db.lock();
    db_guard.insert_pending_op(&InsertPendingOp {
        origin: "web",
        review_policy: crate::db::queue_review::ReviewPolicy::ReviewRequired,
        action,
        forge_mod_id: None,
        forge_version_id: Some(version_id),
        mod_name: addon_name,
        metadata: Some(&metadata),
        queued_by,
        item_type: "addon",
        forge_addon_id: Some(forge_addon_id),
        archive_path: Some(dest.to_str().expect("valid UTF-8 path")),
        source: "forge",
        source_url: Some(download_url),
    })?;

    Ok(())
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
