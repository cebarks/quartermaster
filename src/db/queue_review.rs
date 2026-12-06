//! Queue authorization policy, independent of artifact source.

use std::collections::{BTreeMap, BTreeSet};

use super::{users::PendingOperation, Database};

/// Capture a regular, non-symlink archive once at the admission boundary.
/// Rechecking these bytes under the execution guard remains mandatory.
pub(crate) fn capture_artifact(path: &str) -> std::io::Result<CapturedArtifact> {
    use std::os::unix::fs::OpenOptionsExt;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    capture_open_artifact(&file)
}

/// Digest and identity belong to the same verified open-file hash interval.
pub(crate) struct CapturedArtifact {
    pub(crate) sha256: String,
    pub(crate) size: i64,
    pub(crate) identity: std::fs::Metadata,
}

/// Hash the very inode held by a preparation lease, not a separately opened path.
pub(crate) fn capture_open_artifact(file: &std::fs::File) -> std::io::Result<CapturedArtifact> {
    use sha2::{Digest, Sha256};
    use std::os::unix::fs::FileExt;
    let before = file.metadata()?;
    if !before.is_file() {
        return Err(std::io::Error::other("artifact is not a regular file"));
    }
    let mut hash = Sha256::new();
    // Positional reads do not share/advance a cloned lease's file cursor.
    let mut size = 0u64;
    let mut buffer = [0u8; 65536];
    loop {
        let read = match file.read_at(&mut buffer, size) {
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            result => result?,
        };
        if read == 0 {
            break;
        }
        hash.update(&buffer[..read]);
        size += read as u64;
    }
    let after = file.metadata()?;
    if size != before.len() || !same_file_version(&before, &after) {
        return Err(std::io::Error::other("artifact changed during capture"));
    }
    let size = i64::try_from(size).map_err(std::io::Error::other)?;
    Ok(CapturedArtifact {
        sha256: format!("{:x}", hash.finalize()),
        size,
        identity: after,
    })
}

fn same_file_version(a: &std::fs::Metadata, b: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    a.is_file()
        && b.is_file()
        && a.dev() == b.dev()
        && a.ino() == b.ino()
        && a.len() == b.len()
        && a.mtime() == b.mtime()
        && a.mtime_nsec() == b.mtime_nsec()
        && a.ctime() == b.ctime()
        && a.ctime_nsec() == b.ctime_nsec()
}

impl CapturedArtifact {
    /// Cheap publication check; no reopening/re-hashing under the writer lock.
    pub(crate) fn validate_path(&self, path: &std::path::Path) -> std::io::Result<()> {
        if !same_file_version(&self.identity, &std::fs::symlink_metadata(path)?) {
            return Err(std::io::Error::other(
                "prepared archive changed before publication",
            ));
        }
        Ok(())
    }
}

impl Database {
    #[allow(dead_code)] // Public eligibility query; drains also report blocked removal candidates.
    pub fn list_automatic_pending_ops(&self) -> rusqlite::Result<Vec<PendingOperation>> {
        self.read_snapshot(|| {
            self.select_pending_ops(
                self.list_pending_ops()?,
                ReviewPolicy::CliAutomatic,
                &BTreeSet::new(),
            )
        })
    }

    /// Nonremoval-only selector retained for explicitly non-destructive consumers.
    #[allow(dead_code)] // Explicit non-destructive selection for compatibility callers.
    pub fn list_automatic_nonremoval_pending_ops(&self) -> rusqlite::Result<Vec<PendingOperation>> {
        self.read_snapshot(|| {
            let ops = self.list_pending_ops()?;
            let excluded = ops
                .iter()
                .filter(|op| op.action == super::users::QueueAction::Remove)
                .map(|op| op.id)
                .collect();
            self.select_pending_ops(ops, ReviewPolicy::CliAutomatic, &excluded)
        })
    }

    /// Shared eligibility closure and deterministic prerequisite order.
    /// Caller must hold a DB read snapshot.
    pub(crate) fn select_pending_ops(
        &self,
        ops: Vec<PendingOperation>,
        policy: ReviewPolicy,
        excluded: &BTreeSet<i64>,
    ) -> rusqlite::Result<Vec<PendingOperation>> {
        let mut prerequisites = vec![BTreeSet::new(); ops.len()];
        let mut eligible: Vec<bool> = ops
            .iter()
            .map(|op| op.review_policy == policy && !excluded.contains(&op.id))
            .collect();
        for (index, op) in ops.iter().enumerate() {
            eligible[index] &=
                !self.queue_row_claimed(op.id)? && !self.automatic_retry_needs_review(op.id)?;
        }
        let by_forge: BTreeMap<i64, Vec<usize>> = ops
            .iter()
            .enumerate()
            .filter(|(_, op)| op.item_type == "mod")
            .filter_map(|(index, op)| op.forge_mod_id.map(|id| (id, index)))
            .fold(BTreeMap::new(), |mut map, (id, index)| {
                map.entry(id).or_default().push(index);
                map
            });
        for (index, op) in ops.iter().enumerate() {
            let metadata = match op
                .metadata
                .as_deref()
                .map(serde_json::from_str::<serde_json::Value>)
            {
                None => continue,
                Some(Ok(value)) if value.is_object() => value,
                _ => {
                    eligible[index] = false;
                    continue;
                }
            };
            if let Some(parents) = metadata.get("queued_for") {
                if let Some(parents) = parents.as_array() {
                    for parent in parents {
                        if let Some(id) = parent.as_i64() {
                            for &parent_index in by_forge.get(&id).into_iter().flatten() {
                                prerequisites[parent_index].insert(index);
                            }
                        } else {
                            eligible[index] = false;
                        }
                    }
                } else {
                    eligible[index] = false;
                }
            }
            if let Some(deps) = crate::queue::pins::required(&metadata) {
                eligible[index] &= self.resolve_queue_prerequisites(
                    deps,
                    &ops,
                    &by_forge,
                    &mut prerequisites[index],
                )?;
            }
        }
        Ok(automatic_dependency_order(ops, prerequisites, eligible))
    }

    fn resolve_queue_prerequisites(
        &self,
        value: &serde_json::Value,
        ops: &[PendingOperation],
        by_forge: &BTreeMap<i64, Vec<usize>>,
        required: &mut BTreeSet<usize>,
    ) -> rusqlite::Result<bool> {
        let Some(deps) = value.as_array() else {
            return Ok(false);
        };
        for dep in deps {
            let (Some(id), Some(version)) = (
                dep.get("forge_mod_id").and_then(|v| v.as_i64()),
                dep.get("version_id").and_then(|v| v.as_i64()),
            ) else {
                return Ok(false);
            };
            if let Some(queued) = by_forge.get(&id) {
                // Pending work takes precedence over installed state: executing it
                // later could invalidate the pin or leave a prerequisite uncertain.
                if queued.len() != 1 {
                    return Ok(false);
                }
                let index = queued[0];
                if ops[index].forge_version_id != Some(version)
                    || ops[index].action == super::users::QueueAction::Remove
                {
                    return Ok(false);
                }
                required.insert(index);
            } else if !self
                .get_mod_by_forge_id(id)?
                .is_some_and(|installed| installed.forge_version_id == Some(version))
            {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

fn automatic_dependency_order(
    ops: Vec<PendingOperation>,
    prerequisites: Vec<BTreeSet<usize>>,
    eligible: Vec<bool>,
) -> Vec<PendingOperation> {
    let mut remaining: Vec<usize> = prerequisites.iter().map(BTreeSet::len).collect();
    let mut dependents = vec![Vec::new(); ops.len()];
    for (parent, required) in prerequisites.iter().enumerate() {
        for &child in required {
            dependents[child].push(parent);
        }
    }
    let mut ready: BTreeSet<(i64, usize)> = ops
        .iter()
        .enumerate()
        .filter(|(index, _)| eligible[*index] && remaining[*index] == 0)
        .map(|(index, op)| (op.id, index))
        .collect();
    let mut ordered = Vec::new();
    // Ineligible prerequisites and cycles never enter `ready`, so neither can
    // release their dependents. Independent automatic work is still runnable.
    while let Some((_, index)) = ready.pop_first() {
        ordered.push(ops[index].clone());
        for &parent in &dependents[index] {
            remaining[parent] -= 1;
            if eligible[parent] && remaining[parent] == 0 {
                ready.insert((ops[parent].id, parent));
            }
        }
    }
    ordered
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewPolicy {
    ReviewRequired,
    CliAutomatic,
}

impl ReviewPolicy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ReviewRequired => "review_required",
            Self::CliAutomatic => "cli_automatic",
        }
    }
}

impl rusqlite::types::FromSql for ReviewPolicy {
    fn column_result(value: rusqlite::types::ValueRef<'_>) -> rusqlite::types::FromSqlResult<Self> {
        match value.as_str()? {
            "review_required" => Ok(Self::ReviewRequired),
            "cli_automatic" => Ok(Self::CliAutomatic),
            _ => Err(rusqlite::types::FromSqlError::Other(Box::new(
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "unknown queue review policy",
                ),
            ))),
        }
    }
}
