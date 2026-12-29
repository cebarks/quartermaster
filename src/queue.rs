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
#[cfg(test)]
use rusqlite::OptionalExtension;

use crate::config::Config;
use crate::container::ContainerManager;
use crate::db::users::QueueAction;
use crate::db::Database;
use crate::dirs::QumaDirs;
use crate::forge::client::ForgeClient;

#[cfg(test)]
fn transition_approved_request_to_queued(
    tx: &rusqlite::Transaction<'_>,
    request_id: i64,
    forge_mod_id: i64,
    actor_id: i64,
) -> Result<()> {
    let linked: Option<(i64, String)> = tx
        .query_row(
            "SELECT forge_mod_id, status FROM mod_requests WHERE id = ?1",
            [request_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let (linked_forge_id, status) = linked.context("mod request no longer exists")?;
    anyhow::ensure!(
        linked_forge_id == forge_mod_id,
        "request Forge mod ID does not match queued parent"
    );
    anyhow::ensure!(status == "approved", "request is no longer approved");
    anyhow::ensure!(
        tx.execute(
            "UPDATE mod_requests SET status = 'queued' WHERE id = ?1 AND status = 'approved'",
            [request_id],
        )? == 1,
        "request changed before queue staging completed"
    );
    tx.execute(
        "INSERT INTO request_status_log (request_id, from_status, to_status, changed_by, comment)
         VALUES (?1, 'approved', 'queued', ?2, 'Queued for install')",
        rusqlite::params![request_id, actor_id],
    )?;
    Ok(())
}

#[cfg(test)]
pub(crate) fn finalize_queued_install(
    db: &Database,
    op_id: i64,
    request_id: Option<i64>,
    forge_mod_id: Option<i64>,
    metadata: Option<&str>,
) -> Result<()> {
    let tx = db.conn().unchecked_transaction()?;
    let queued_version_id: Option<i64> = tx.query_row(
        "SELECT forge_version_id FROM pending_operations WHERE id = ?1",
        [op_id],
        |row| row.get(0),
    )?;
    let kind: (String, Option<i64>) = tx.query_row(
        "SELECT item_type, forge_addon_id FROM pending_operations WHERE id=?1",
        [op_id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    if kind.0 == "addon" {
        let addon = db
            .get_addon_by_forge_id(kind.1.context("missing queued addon ID")?)?
            .context("queued addon not installed")?;
        anyhow::ensure!(
            Some(addon.forge_version_id) == queued_version_id
                && extract_version_from_metadata(metadata).as_deref()
                    == Some(addon.version.as_str()),
            "queued addon version mismatch"
        );
    } else if let Some(parent_forge_id) = forge_mod_id {
        let parent = db
            .get_mod_by_forge_id(parent_forge_id)?
            .context("queued parent is not installed")?;
        validate_installed_version(&parent, metadata, queued_version_id)?;
        for (edge_parent_forge_id, dependency_forge_id, expected_version) in
            extract_planned_dependencies(metadata, parent_forge_id)
        {
            let edge_parent = db
                .get_mod_by_forge_id(edge_parent_forge_id)?
                .with_context(|| {
                    format!("planned dependency parent {edge_parent_forge_id} is not installed")
                })?;
            let dependency = db
                .get_mod_by_forge_id(dependency_forge_id)?
                .with_context(|| {
                    format!("planned dependency {dependency_forge_id} is not installed")
                })?;
            anyhow::ensure!(
            dependency.version == expected_version,
            "planned dependency {dependency_forge_id} version mismatch: expected {expected_version}, found {}",
            dependency.version
        );
            match db.insert_dependency(
                edge_parent.id,
                Some(dependency.id),
                Some(dependency_forge_id),
                Some(&dependency.name),
                None,
            ) {
                Ok(_) => {}
                Err(rusqlite::Error::SqliteFailure(err, _))
                    if err.code == rusqlite::ffi::ErrorCode::ConstraintViolation => {}
                Err(err) => return Err(err.into()),
            }
        }
    }
    let removed = tx.execute("DELETE FROM pending_operations WHERE id = ?1", [op_id])?;
    anyhow::ensure!(removed == 1, "queued install changed before finalization");

    if let Some(request_id) = request_id {
        let forge_mod_id = forge_mod_id.context("linked request has no Forge mod ID")?;
        let request: Option<(i64, String)> = tx
            .query_row(
                "SELECT forge_mod_id, status FROM mod_requests WHERE id = ?1",
                [request_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let (linked_mod_id, status) = request.context("linked request no longer exists")?;
        anyhow::ensure!(
            linked_mod_id == forge_mod_id,
            "queued request metadata does not match the installed Forge mod"
        );
        if status == "queued" {
            tx.execute(
                "UPDATE mod_requests SET status = 'installed' WHERE id = ?1 AND status = 'queued'",
                [request_id],
            )?;
            tx.execute(
                "INSERT INTO request_status_log (request_id, from_status, to_status, comment)
                 VALUES (?1, 'queued', 'installed', 'Installed via queue')",
                [request_id],
            )?;
        } else {
            anyhow::ensure!(
                status == "installed",
                "linked request was no longer queued or installed; preserve the queue record"
            );
        }
    }
    tx.commit()?;
    Ok(())
}

/// Determine whether a mod operation should be queued instead of applied immediately.
///
/// Returns true when a running server requires the operation to be deferred.
/// `--force` never bypasses the stopped-server safety boundary.
pub async fn should_queue(
    config: &Config,
    force: bool,
    dirs: &QumaDirs,
    container_mgr: Option<&ContainerManager>,
) -> Result<bool> {
    let running = crate::server_detect::is_server_running(config, dirs, container_mgr).await?;
    if !running {
        return Ok(false);
    }
    if force {
        anyhow::bail!("cannot mutate installed files while the server is running; --force cannot bypass the transition boundary");
    }
    if config.queue_changes {
        return Ok(true);
    }
    anyhow::bail!("server is running; stop it before applying this change")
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
    build_metadata_with_dependencies(version, extra, 0, &[])
}

pub(crate) fn build_metadata_with_dependencies(
    version: &str,
    extra: Option<&str>,
    _root_forge_mod_id: i64,
    dependencies: &[(i64, i64, String)],
) -> String {
    let mut map: serde_json::Map<String, serde_json::Value> = match extra {
        Some(m) => serde_json::from_str(m).unwrap_or_default(),
        None => serde_json::Map::new(),
    };
    map.insert(
        "version".to_string(),
        serde_json::Value::String(version.to_string()),
    );
    map.insert(
        "planned_dependencies".to_string(),
        serde_json::Value::Array(
            dependencies
                .iter()
                .map(|(parent_id, id, version)| {
                    serde_json::json!({
                        "parent_forge_mod_id": parent_id,
                        "forge_mod_id": id,
                        "version": version,
                    })
                })
                .collect(),
        ),
    );
    serde_json::Value::Object(map).to_string()
}

#[cfg(test)]
pub(crate) fn planned_dependency_versions(
    nodes: &[crate::forge::models::DependencyNode],
    root_forge_mod_id: i64,
    db: &Database,
) -> Result<Vec<(i64, i64, String)>> {
    fn visit(
        nodes: &[crate::forge::models::DependencyNode],
        parent_forge_mod_id: i64,
        db: &Database,
        out: &mut Vec<(i64, i64, String)>,
    ) -> Result<()> {
        for node in nodes {
            if node.conflict {
                continue;
            }
            let installed = db.get_mod_by_forge_id(node.id)?;
            let resolved = installed
                .as_ref()
                .map(|mod_| mod_.version.clone())
                .or_else(|| {
                    node.latest_compatible_version
                        .as_ref()
                        .map(|v| v.version.clone())
                });
            if let Some(version) = resolved {
                if !out
                    .iter()
                    .any(|(parent_id, id, _)| *parent_id == parent_forge_mod_id && *id == node.id)
                {
                    out.push((parent_forge_mod_id, node.id, version));
                }
            }
            if installed.is_none() {
                visit(&node.dependencies, node.id, db, out)?;
            }
        }
        Ok(())
    }
    let mut out = Vec::new();
    visit(nodes, root_forge_mod_id, db, &mut out)?;
    Ok(out)
}

#[cfg(test)]
pub(crate) fn extract_planned_dependencies(
    metadata: Option<&str>,
    root_forge_mod_id: i64,
) -> Vec<(i64, i64, String)> {
    metadata
        .and_then(|m| serde_json::from_str::<serde_json::Value>(m).ok())
        .and_then(|v| v.get("planned_dependencies")?.as_array().cloned())
        .map(|items| {
            items
                .into_iter()
                .filter_map(|item| {
                    Some((
                        item.get("parent_forge_mod_id")
                            .and_then(|value| value.as_i64())
                            .unwrap_or(root_forge_mod_id),
                        item.get("forge_mod_id")?.as_i64()?,
                        item.get("version")?.as_str()?.to_string(),
                    ))
                })
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
pub(crate) fn validate_installed_version(
    installed: &crate::db::mods::InstalledMod,
    metadata: Option<&str>,
    expected_version_id: Option<i64>,
) -> Result<()> {
    let expected =
        extract_version_from_metadata(metadata).context("queued install has no pinned version")?;
    anyhow::ensure!(
        installed.version == expected,
        "queued mod version mismatch: expected {expected}, found {}",
        installed.version
    );
    anyhow::ensure!(
        installed.forge_version_id == expected_version_id,
        "queued Forge version ID mismatch: expected {:?}, found {:?}",
        expected_version_id,
        installed.forge_version_id
    );
    Ok(())
}

/// Build metadata for a dependency op. `queued_for` is an array of parent
/// forge_mod_ids that caused this dep to be queued. When cancelling a parent,
/// its ID is removed from the array; the dep is only cancelled when the array
/// is empty and no other ownership remains. Missing ownership markers on legacy
/// rows are deliberately ambiguous and must not authorize cascading deletion.
#[cfg(test)]
pub(crate) fn add_queued_for(metadata: Option<&str>, parent_forge_mod_id: i64) -> Result<String> {
    let mut value: serde_json::Value = metadata
        .map(serde_json::from_str)
        .transpose()?
        .unwrap_or_else(|| serde_json::json!({}));
    let parents = value
        .as_object_mut()
        .context("queued dependency metadata must be an object")?
        .entry("queued_for")
        .or_insert_with(|| serde_json::json!([]));
    let parents = parents
        .as_array_mut()
        .context("queued_for metadata must be an array")?;
    if !parents
        .iter()
        .any(|value| value.as_i64() == Some(parent_forge_mod_id))
    {
        parents.push(serde_json::json!(parent_forge_mod_id));
    }
    Ok(value.to_string())
}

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
    use crate::db::users::InsertPendingOp;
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
    fn metadata_round_trips_planned_dependencies() {
        let metadata =
            build_metadata_with_dependencies("2.0.0", None, 10, &[(11, 42, "1.4.0".to_string())]);
        assert_eq!(
            extract_planned_dependencies(Some(&metadata), 10),
            vec![(11, 42, "1.4.0".to_string())]
        );
    }

    #[test]
    fn planned_dependencies_keep_immediate_parent_and_stop_at_installed_nodes() {
        let db = Database::open_in_memory().unwrap();
        db.insert_mod(Some(20), Some(200), "B", None, "1.0.0", "forge", None, None)
            .unwrap();
        let nodes: Vec<crate::forge::models::DependencyNode> =
            serde_json::from_value(serde_json::json!([{
                "id": 20,
                "guid": null,
                "name": "B",
                "slug": null,
                "latest_compatible_version": {"id": 200, "version": "1.0.0"},
                "dependencies": [{
                    "id": 30,
                    "guid": null,
                    "name": "C",
                    "slug": null,
                    "latest_compatible_version": {"id": 300, "version": "3.0.0"},
                    "dependencies": [],
                    "conflict": false
                }],
                "conflict": false
            }]))
            .unwrap();

        assert_eq!(
            planned_dependency_versions(&nodes, 10, &db).unwrap(),
            vec![(10, 20, "1.0.0".to_string())]
        );
        db.conn()
            .execute("DELETE FROM installed_mods WHERE forge_mod_id = 20", [])
            .unwrap();
        assert_eq!(
            planned_dependency_versions(&nodes, 10, &db).unwrap(),
            vec![(10, 20, "1.0.0".to_string()), (20, 30, "3.0.0".to_string()),]
        );
    }

    #[test]
    fn add_queued_for_preserves_metadata_and_adds_distinct_parent_once() {
        let first = add_queued_for(Some(r#"{"version":"1.0.0","queued_for":[10]}"#), 20).unwrap();
        let second = add_queued_for(Some(&first), 20).unwrap();
        assert_eq!(extract_queued_for(Some(&second)), vec![10, 20]);
        assert_eq!(
            extract_version_from_metadata(Some(&second)).as_deref(),
            Some("1.0.0")
        );
    }

    #[test]
    fn queued_parent_finalization_records_planned_dependency_edge() {
        let db = Database::open_in_memory().unwrap();
        db.insert_mod(
            Some(10),
            Some(100),
            "Parent",
            None,
            "2.0.0",
            "forge",
            None,
            None,
        )
        .unwrap();
        db.insert_mod(
            Some(20),
            Some(200),
            "Dependency",
            None,
            "1.4.0",
            "forge",
            None,
            None,
        )
        .unwrap();
        db.insert_mod(
            Some(30),
            Some(300),
            "Nested dependency",
            None,
            "3.0.0",
            "forge",
            None,
            None,
        )
        .unwrap();
        let metadata = build_metadata_with_dependencies(
            "2.0.0",
            None,
            10,
            &[(10, 20, "1.4.0".into()), (20, 30, "3.0.0".into())],
        );
        let op_id = db
            .insert_pending_op(&InsertPendingOp {
                origin: "cli",
                review_policy: crate::db::queue_review::ReviewPolicy::CliAutomatic,
                action: QueueAction::Install,
                forge_mod_id: Some(10),
                forge_version_id: Some(100),
                mod_name: "Parent",
                metadata: Some(&metadata),
                queued_by: None,
                item_type: "mod",
                forge_addon_id: None,
                archive_path: None,
                source: "forge",
                source_url: None,
            })
            .unwrap();

        db.conn()
            .execute(
                "UPDATE installed_mods SET version = '1.5.0' WHERE forge_mod_id = 20",
                [],
            )
            .unwrap();
        assert!(finalize_queued_install(&db, op_id, None, Some(10), Some(&metadata)).is_err());
        assert_eq!(db.list_pending_ops().unwrap().len(), 1);
        db.conn()
            .execute(
                "UPDATE installed_mods SET version = '1.4.0' WHERE forge_mod_id = 20",
                [],
            )
            .unwrap();
        finalize_queued_install(&db, op_id, None, Some(10), Some(&metadata)).unwrap();

        let edge_count: i64 = db.conn().query_row(
            "SELECT COUNT(*) FROM mod_dependencies d JOIN installed_mods p ON p.id = d.mod_id JOIN installed_mods c ON c.id = d.depends_on_mod_id WHERE (p.forge_mod_id = 10 AND c.forge_mod_id = 20) OR (p.forge_mod_id = 20 AND c.forge_mod_id = 30)",
            [],
            |row| row.get(0),
        ).unwrap();
        assert_eq!(edge_count, 2);
        assert!(db.list_pending_ops().unwrap().is_empty());
    }

    #[test]
    fn request_queue_transition_validates_forge_identity_and_logs_actor() {
        let db = Database::open_in_memory().unwrap();
        let user_id = db.insert_user("admin", None, None, "admin", false).unwrap();
        let request_id = db
            .create_mod_request(user_id, 10, "Parent", None, None, "unknown", None)
            .unwrap();
        db.conn()
            .execute(
                "UPDATE mod_requests SET status='approved' WHERE id=?1",
                [request_id],
            )
            .unwrap();

        let tx = db.conn().unchecked_transaction().unwrap();
        assert!(transition_approved_request_to_queued(&tx, request_id, 11, user_id).is_err());
        drop(tx);
        assert_eq!(
            db.get_mod_request(request_id).unwrap().unwrap().status,
            "approved"
        );

        let tx = db.conn().unchecked_transaction().unwrap();
        transition_approved_request_to_queued(&tx, request_id, 10, user_id).unwrap();
        tx.commit().unwrap();
        assert_eq!(
            db.get_mod_request(request_id).unwrap().unwrap().status,
            "queued"
        );
        let (from_status, to_status, changed_by): (String, String, i64) = db
            .conn()
            .query_row(
                "SELECT from_status, to_status, changed_by FROM request_status_log WHERE request_id=?1",
                [request_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(
            (from_status.as_str(), to_status.as_str(), changed_by),
            ("approved", "queued", user_id)
        );
    }

    #[test]
    fn queued_addon_install_finalizes_only_at_pinned_version() {
        let db = Database::open_in_memory().unwrap();
        db.insert_mod(
            Some(10),
            Some(100),
            "Parent",
            None,
            "1.0.0",
            "forge",
            None,
            None,
        )
        .unwrap();
        db.insert_addon(77, 1, 701, "Addon", None, "1.0.0", None)
            .unwrap();
        let metadata = r#"{"version":"1.0.0","parent_forge_mod_id":10}"#;
        let op_id = db
            .insert_pending_op(&InsertPendingOp {
                origin: "cli",
                review_policy: crate::db::queue_review::ReviewPolicy::CliAutomatic,
                action: QueueAction::Install,
                forge_mod_id: None,
                forge_version_id: Some(701),
                mod_name: "Addon",
                metadata: Some(metadata),
                queued_by: None,
                item_type: "addon",
                forge_addon_id: Some(77),
                archive_path: None,
                source: "forge",
                source_url: None,
            })
            .unwrap();
        finalize_queued_install(&db, op_id, None, None, Some(metadata)).unwrap();
        assert!(db.list_pending_ops().unwrap().is_empty());

        let wrong_pin = r#"{"version":"2.0.0","parent_forge_mod_id":10}"#;
        let op_id = db
            .insert_pending_op(&InsertPendingOp {
                origin: "cli",
                review_policy: crate::db::queue_review::ReviewPolicy::CliAutomatic,
                action: QueueAction::Install,
                forge_mod_id: None,
                forge_version_id: Some(702),
                mod_name: "Addon",
                metadata: Some(wrong_pin),
                queued_by: None,
                item_type: "addon",
                forge_addon_id: Some(77),
                archive_path: None,
                source: "forge",
                source_url: None,
            })
            .unwrap();
        assert!(finalize_queued_install(&db, op_id, None, None, Some(wrong_pin)).is_err());
        assert_eq!(db.list_pending_ops().unwrap().len(), 1);
    }

    #[test]
    fn queued_local_install_needs_no_forge_identity() {
        let db = Database::open_in_memory().unwrap();
        let op_id = db
            .insert_pending_op(&InsertPendingOp {
                origin: "cli",
                review_policy: crate::db::queue_review::ReviewPolicy::CliAutomatic,
                action: QueueAction::Install,
                forge_mod_id: None,
                forge_version_id: None,
                mod_name: "Local",
                metadata: None,
                queued_by: None,
                item_type: "mod",
                forge_addon_id: None,
                archive_path: None,
                source: "file",
                source_url: None,
            })
            .unwrap();
        finalize_queued_install(&db, op_id, None, None, None).unwrap();
        assert!(db.list_pending_ops().unwrap().is_empty());
    }

    #[test]
    fn queued_parent_version_mismatch_retains_operation() {
        let db = Database::open_in_memory().unwrap();
        db.insert_mod(
            Some(10),
            Some(100),
            "Parent",
            None,
            "3.0.0",
            "forge",
            None,
            None,
        )
        .unwrap();
        let metadata = build_metadata("2.0.0", None);
        let op_id = db
            .insert_pending_op(&InsertPendingOp {
                origin: "cli",
                review_policy: crate::db::queue_review::ReviewPolicy::CliAutomatic,
                action: QueueAction::Install,
                forge_mod_id: Some(10),
                forge_version_id: Some(100),
                mod_name: "Parent",
                metadata: Some(&metadata),
                queued_by: None,
                item_type: "mod",
                forge_addon_id: None,
                archive_path: None,
                source: "forge",
                source_url: None,
            })
            .unwrap();

        assert!(finalize_queued_install(&db, op_id, None, Some(10), Some(&metadata)).is_err());
        assert_eq!(db.list_pending_ops().unwrap().len(), 1);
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
