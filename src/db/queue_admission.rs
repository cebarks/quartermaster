//! Shared checks for lookup/reuse paths that do not necessarily INSERT a row.
use super::{
    queue_review::ReviewPolicy,
    users::{PendingOperation, QueueAction},
    Database,
};
use rusqlite::{Transaction, TransactionBehavior};

pub(crate) fn staged_subject(op: &super::users::InsertPendingOp<'_>) -> rusqlite::Result<String> {
    if let Some(id) = op.forge_addon_id.filter(|_| op.item_type == "addon") {
        return Ok(format!("addon:forge:{id}"));
    }
    if let Some(id) = op.forge_mod_id.filter(|_| op.item_type == "mod") {
        return Ok(format!("mod:forge:{id}"));
    }
    let metadata: serde_json::Value =
        serde_json::from_str(op.metadata.unwrap_or("{}")).unwrap_or_default();
    if op.item_type == "mod"
        && (op.source == "url"
            || matches!(
                op.action,
                QueueAction::Enable | QueueAction::Disable | QueueAction::Remove
            ))
    {
        if let Some(id) = metadata.get("local_mod_id").and_then(|id| id.as_i64()) {
            return Ok(format!("mod:local:{id}"));
        }
        if let Some(project) = metadata.get("project_source").and_then(|p| p.as_str()) {
            return Ok(format!(
                "mod:project:{}",
                serde_json::json!([project, op.mod_name])
            ));
        }
        if let Some(url) = op.source_url {
            return Ok(format!("mod:url:{url}"));
        }
    }
    // Legacy/file producers retain the database's per-row fallback identity.
    Ok(String::new())
}

fn conflict(message: &str) -> rusqlite::Error {
    rusqlite::Error::SqliteFailure(
        rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CONSTRAINT_TRIGGER),
        Some(message.into()),
    )
}

/// Check both relationship representations; legacy reverse references may be
/// incomplete, and modern parent pins may coexist with legacy metadata.
fn referenced_by_pending(op: &PendingOperation, ops: &[PendingOperation], retiring: i64) -> bool {
    let metadata = |op: &PendingOperation| {
        serde_json::from_str::<serde_json::Value>(op.metadata.as_deref().unwrap_or("{}"))
            .unwrap_or_default()
    };
    let Some(forge_id) = op.forge_mod_id.filter(|_| op.item_type == "mod") else {
        return false;
    };
    let child = metadata(op);
    ops.iter()
        .filter(|parent| parent.id != retiring && parent.id != op.id)
        .any(|parent| {
            let evidence = metadata(parent);
            let forward = crate::queue::pins::required(&evidence)
                .and_then(|v| v.as_array())
                .is_some_and(|pins| {
                    pins.iter().any(|pin| {
                        pin.get("forge_mod_id").and_then(|v| v.as_i64()) == Some(forge_id)
                    })
                })
                || evidence.get("parent_forge_mod_id").and_then(|v| v.as_i64()) == Some(forge_id);
            let (key, owner) = if parent.item_type == "addon" {
                ("queued_for_addons", parent.forge_addon_id)
            } else {
                ("queued_for", parent.forge_mod_id)
            };
            let reverse = owner.is_some_and(|owner| {
                child
                    .get(key)
                    .and_then(|v| v.as_array())
                    .is_some_and(|parents| parents.iter().any(|id| id.as_i64() == Some(owner)))
            });
            forward || reverse
        })
}

impl Database {
    /// Caller holds server-transition exclusion through the entire mutation.
    /// Protect both queued roots and their indirect prerequisites, plus claims
    /// whose queue row may already have been retired.
    pub(crate) fn check_direct_subjects(&self, subjects: &[String]) -> rusqlite::Result<()> {
        for subject in subjects {
            let blocked: bool = self.conn().query_row(
                "SELECT EXISTS(SELECT 1 FROM pending_references r JOIN pending_operations p ON p.id=r.row_id
                 WHERE r.subject_key=?1 AND (p.review_policy='review_required' OR EXISTS(
                     SELECT 1 FROM queue_claims c WHERE c.row_id=p.id AND c.status IN ('claimed','started','uncertain'))))
                 OR EXISTS(SELECT 1 FROM active_queue_references WHERE subject_key=?1)
                 OR EXISTS(SELECT 1 FROM active_removal_subjects WHERE subject_key=?1)",
                [subject], |row| row.get(0))?;
            if blocked {
                return Err(conflict(
                    "direct operation overlaps protected or in-flight work; review it first",
                ));
            }
        }
        Ok(())
    }

    pub(crate) fn check_direct_mod(
        &self,
        forge_id: Option<i64>,
        local_id: Option<i64>,
        url: Option<&str>,
        name: &str,
    ) -> anyhow::Result<()> {
        let mut subjects = Vec::new();
        if let Some(id) = forge_id {
            subjects.push(format!("mod:forge:{id}"));
        }
        if let Some(id) = local_id {
            subjects.push(format!("mod:local:{id}"));
        }
        if let Some(url) = url {
            subjects.push(format!("mod:url:{url}"));
            let project = crate::queue::sources::project_source(url)?;
            for old in self
                .list_pending_ops()?
                .into_iter()
                .filter(|old| old.source == "url" && old.mod_name == name)
            {
                let metadata: serde_json::Value =
                    serde_json::from_str(old.metadata.as_deref().unwrap_or("{}"))
                        .unwrap_or_default();
                let old_project = metadata
                    .get("project_source")
                    .and_then(|value| value.as_str())
                    .map(str::to_owned)
                    .or_else(|| {
                        old.source_url
                            .as_deref()
                            .and_then(|url| crate::queue::sources::project_source(url).ok())
                    });
                if old_project.as_deref() == Some(project.as_str())
                    && (old.review_policy == ReviewPolicy::ReviewRequired
                        || self.queue_row_claimed(old.id)?)
                {
                    return Err(conflict("URL project overlaps protected or in-flight work").into());
                }
            }
            subjects.push(format!(
                "mod:project:{}",
                serde_json::json!([project, name])
            ));
        }
        self.check_direct_subjects(&subjects)?;
        Ok(())
    }

    /// Shared queued Forge-install publication for CLI and web. Identical work
    /// is idempotent only within its own policy and captured target evidence.
    pub(crate) fn admit_forge_install_captured(
        &self,
        op: &super::users::InsertPendingOp<'_>,
        artifact: &super::queue_review::CapturedArtifact,
        retained: Option<&crate::queue::stage::PreparedReuse>,
    ) -> rusqlite::Result<i64> {
        if !matches!(op.action, QueueAction::Install | QueueAction::Update) {
            return Err(conflict("not a staged install/update"));
        }
        let subject = staged_subject(op)?;
        let tx = self
            .conn()
            .is_autocommit()
            .then(|| Transaction::new_unchecked(self.conn(), TransactionBehavior::Immediate))
            .transpose()?;
        artifact
            .validate_path(std::path::Path::new(
                op.archive_path
                    .ok_or_else(|| conflict("missing captured archive path"))?,
            ))
            .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
        self.pending_for_policy(&subject, op.action, op.review_policy)?;
        if op.action == QueueAction::Install
            && op
                .forge_mod_id
                .map(|id| self.get_mod_by_forge_id(id))
                .transpose()?
                .flatten()
                .is_some()
        {
            return Err(conflict(
                "target became installed during preparation; refresh before staging",
            ));
        }
        let mut metadata: serde_json::Value = serde_json::from_str(op.metadata.unwrap_or("{}"))
            .map_err(|_| conflict("invalid prepared metadata"))?;
        let mut existing: Vec<_> = self
            .list_pending_ops()?
            .into_iter()
            .filter(|row| row.subject_key == subject)
            .collect();
        if existing.len() > 1 {
            return Err(conflict("subject has competing queued actions"));
        }
        let id = if let Some(old) = existing.pop() {
            let prepared = retained
                .filter(|prepared| prepared.op.id == old.id)
                .ok_or_else(|| conflict("retained operation was not prepared; retry staging"))?;
            prepared
                .validate(self)
                .map_err(|_| conflict("prepared retained archive changed; retry staging"))?;
            let mut retained: serde_json::Value =
                serde_json::from_str(old.metadata.as_deref().unwrap_or("{}"))
                    .map_err(|_| conflict("invalid queued metadata"))?;
            if old.action != op.action
                || old.forge_version_id != op.forge_version_id
                || old.source != op.source
                || old.source_url.as_deref() != op.source_url
                || retained.get("version") != metadata.get("version")
                || retained.get("dependencies") != metadata.get("dependencies")
                || crate::queue::pins::required(&retained)
                    != crate::queue::pins::required(&metadata)
                || retained.get("installed_target") != metadata.get("installed_target")
                || retained.get("parent_target") != metadata.get("parent_target")
                || retained.get("parent_forge_mod_id") != metadata.get("parent_forge_mod_id")
                || retained.get("mod_version_constraint") != metadata.get("mod_version_constraint")
                || retained.get("local_mod_id") != metadata.get("local_mod_id")
                || retained.get("project_source") != metadata.get("project_source")
                || retained.get("dependency_graph") != metadata.get("dependency_graph")
                || retained.get("prerequisite_targets") != metadata.get("prerequisite_targets")
                || old.artifact_sha256.as_ref() != Some(&artifact.sha256)
                || old.artifact_size != Some(artifact.size)
            {
                return Err(conflict(
                    "queued subject has incompatible target or evidence",
                ));
            }
            if metadata.get("auto_dependency").and_then(|v| v.as_bool()) != Some(true) {
                retained["auto_dependency"] = false.into();
            }
            for owner_key in ["queued_for", "queued_for_addons"] {
                if let Some(parents) = metadata.get_mut(owner_key).and_then(|v| v.as_array_mut()) {
                    let existing = retained
                        .as_object_mut()
                        .ok_or_else(|| conflict("invalid queued metadata"))?
                        .entry(owner_key)
                        .or_insert_with(|| serde_json::json!([]))
                        .as_array_mut()
                        .ok_or_else(|| conflict("invalid queued parents"))?;
                    for parent in parents {
                        if !existing.contains(parent) {
                            existing.push(parent.clone());
                        }
                    }
                }
            }
            self.update_pending_op_metadata(old.id, &retained.to_string())?;
            old.id
        } else {
            if retained.is_some() {
                return Err(conflict(
                    "prepared retained operation disappeared; retry staging",
                ));
            }
            self.insert_pending_op_captured(op, Some(artifact))?
        };
        if let Some(tx) = tx {
            tx.commit()?;
        }
        Ok(id)
    }

    /// A lookup is not authorization to reuse another surface's pending work.
    /// Call again in the final admission transaction after downloads complete.
    pub fn pending_for_policy(
        &self,
        subject: &str,
        action: QueueAction,
        policy: ReviewPolicy,
    ) -> rusqlite::Result<bool> {
        let tx = self
            .conn()
            .is_autocommit()
            .then(|| Transaction::new_unchecked(self.conn(), TransactionBehavior::Immediate))
            .transpose()?;
        let reserved: bool = self.conn().query_row(
            "SELECT EXISTS(SELECT 1 FROM active_removal_subjects WHERE subject_key=?1)",
            [subject],
            |r| r.get(0),
        )?;
        if reserved {
            return Err(conflict("subject has an unresolved removal reservation"));
        }
        let referenced: bool = self.conn().query_row(
            "SELECT EXISTS(SELECT 1 FROM pending_references r JOIN pending_operations p ON p.id=r.row_id
                WHERE r.subject_key=?1 AND p.review_policy!=?2)
             OR EXISTS(SELECT 1 FROM active_queue_references WHERE subject_key=?1)",
            rusqlite::params![subject,policy.as_str()], |r|r.get(0))?;
        if referenced {
            return Err(conflict(
                "subject is referenced by another policy or unresolved claim",
            ));
        }
        let mut found = false;
        for op in self
            .list_pending_ops()?
            .into_iter()
            .filter(|op| op.subject_key == subject)
        {
            if op.review_policy != policy {
                return Err(conflict("queued subject belongs to another review policy"));
            }
            if self.queue_row_claimed(op.id)? {
                return Err(conflict("queued subject has an unresolved execution claim"));
            }
            found |= op.action == action;
        }
        if let Some(tx) = tx {
            tx.commit()?;
        }
        Ok(found)
    }

    /// Revalidate and link a reused dependency in the same writer transaction as
    /// its new parent. Failure rolls back every new row and previous-row edit.
    pub fn link_pending_dependency(
        &self,
        forge_id: i64,
        version: i64,
        parent: i64,
        policy: ReviewPolicy,
    ) -> rusqlite::Result<()> {
        self.link_pending_owner(forge_id, version, parent, policy, "queued_for")
    }

    pub(crate) fn link_pending_addon_dependency(
        &self,
        forge_id: i64,
        version: i64,
        addon: i64,
    ) -> rusqlite::Result<()> {
        self.link_pending_owner(
            forge_id,
            version,
            addon,
            ReviewPolicy::ReviewRequired,
            "queued_for_addons",
        )
    }

    fn link_pending_owner(
        &self,
        forge_id: i64,
        version: i64,
        parent: i64,
        policy: ReviewPolicy,
        owner_key: &str,
    ) -> rusqlite::Result<()> {
        let tx = self
            .conn()
            .is_autocommit()
            .then(|| Transaction::new_unchecked(self.conn(), TransactionBehavior::Immediate))
            .transpose()?;
        if !self.pending_for_policy(
            &format!("mod:forge:{forge_id}"),
            QueueAction::Install,
            policy,
        )? {
            return Err(conflict(
                "queued dependency disappeared before admission; retry staging",
            ));
        }
        let op = self
            .get_pending_op_by_forge_id(forge_id, QueueAction::Install)?
            .ok_or_else(|| conflict("queued dependency disappeared"))?;
        if op.forge_version_id != Some(version) {
            return Err(conflict("queued dependency has another pinned version"));
        }
        let mut metadata: serde_json::Value =
            serde_json::from_str(op.metadata.as_deref().unwrap_or("{}"))
                .map_err(|_| conflict("queued dependency metadata is invalid"))?;
        let obj = metadata
            .as_object_mut()
            .ok_or_else(|| conflict("queued dependency metadata is not an object"))?;
        let parents = obj
            .entry(owner_key)
            .or_insert_with(|| serde_json::json!([]))
            .as_array_mut()
            .ok_or_else(|| conflict("queued dependency parents are invalid"))?;
        if !parents.iter().any(|v| v.as_i64() == Some(parent)) {
            parents.push(parent.into());
        }
        self.update_pending_op_metadata(op.id, &metadata.to_string())?;
        if let Some(tx) = tx {
            tx.commit()?;
        }
        Ok(())
    }

    /// Cancellation is one mutation, including shared-dependency link edits.
    /// Never unlink producer artifacts here; the ownership-aware orphan sweep does that.
    pub fn cancel_pending_tree(
        &self,
        id: i64,
    ) -> rusqlite::Result<(Option<PendingOperation>, Vec<String>)> {
        self.cancel_pending_tree_decision(id, None)
    }

    /// `(actor, intended_request)` requires separate requests.resolve authority.
    /// The confirmed scope must still be exactly one eligible recipient.
    pub fn cancel_pending_tree_decision(
        &self,
        id: i64,
        rejection: Option<(i64, i64)>,
    ) -> rusqlite::Result<(Option<PendingOperation>, Vec<String>)> {
        let tx = Transaction::new_unchecked(self.conn(), TransactionBehavior::Immediate)?;
        let ops = self.list_pending_ops()?;
        let op = ops.iter().find(|op| op.id == id).cloned();
        let recipients = self.linked_request_ids(id)?;
        if let Some((_, intended)) = rejection {
            let root = op
                .as_ref()
                .ok_or_else(|| conflict("operation disappeared; refresh first"))?;
            let version = crate::queue::extract_version_from_metadata(root.metadata.as_deref());
            if recipients != [intended]
                || !self.linked_requests_match_target(
                    id,
                    root.forge_mod_id,
                    root.forge_version_id,
                    version.as_deref(),
                )?
            {
                return Err(conflict("rejection requires exactly the confirmed eligible request; use ordinary Unstage for shared work"));
            }
        }
        let reject_by = rejection.map(|(actor, _)| actor);
        if let Some(op) = op
            .as_ref()
            .filter(|op| op.item_type == "mod" && op.forge_mod_id.is_some())
        {
            if referenced_by_pending(op, &ops, id) {
                return Err(conflict("prerequisite is still referenced by pending work"));
            }
        }
        let mut cancelled = Vec::new();
        let owner = op.as_ref().and_then(|op| match op.item_type.as_str() {
            "mod" => op.forge_mod_id.map(|id| ("queued_for", id)),
            "addon" => op.forge_addon_id.map(|id| ("queued_for_addons", id)),
            _ => None,
        });
        if let Some((owner_key, parent)) = owner {
            let children: Vec<_> =
                if owner_key == "queued_for" {
                    self.list_dep_ops_for_parent(parent)?
                        .into_iter()
                        .filter(|dep| dep.id != id)
                        .collect()
                } else {
                    ops.iter()
                        .filter(|dep| {
                            dep.id != id && {
                                let meta: serde_json::Value =
                                    serde_json::from_str(dep.metadata.as_deref().unwrap_or("{}"))
                                        .unwrap_or_default();
                                meta.get(owner_key).and_then(|v| v.as_array()).is_some_and(
                                    |owners| owners.iter().any(|v| v.as_i64() == Some(parent)),
                                )
                            }
                        })
                        .cloned()
                        .collect()
                };
            for dep in &children {
                let mut meta: serde_json::Value =
                    serde_json::from_str(dep.metadata.as_deref().unwrap_or("{}"))
                        .map_err(|_| conflict("dependency metadata is invalid"))?;
                let parents = meta
                    .get_mut(owner_key)
                    .and_then(|v| v.as_array_mut())
                    .ok_or_else(|| conflict("dependency parents are invalid"))?;
                parents.retain(|v| v.as_i64() != Some(parent));
                self.update_pending_op_metadata(dep.id, &meta.to_string())?;
            }
            // Iterate only this cancellation's affected children. A child may
            // become unreferenced after its own auto-owned parent is retired.
            loop {
                let remaining = self.list_pending_ops()?;
                let mut removed = false;
                for dep in remaining
                    .iter()
                    .filter(|dep| children.iter().any(|c| c.id == dep.id))
                {
                    let meta: serde_json::Value =
                        serde_json::from_str(dep.metadata.as_deref().unwrap_or("{}"))
                            .map_err(|_| conflict("dependency metadata is invalid"))?;
                    if meta.get("auto_dependency").and_then(|v| v.as_bool()) == Some(true)
                        && meta
                            .get("queued_for")
                            .and_then(|v| v.as_array())
                            .is_some_and(Vec::is_empty)
                        && meta
                            .get("queued_for_addons")
                            .and_then(|v| v.as_array())
                            .is_none_or(Vec::is_empty)
                        && self.linked_request_ids(dep.id)?.is_empty()
                        && !referenced_by_pending(dep, &remaining, id)
                    {
                        // Claims/reservations are still enforced by the existing
                        // deletion guards; a failure rolls back the whole unstage.
                        self.delete_pending_op(dep.id)?;
                        cancelled.push(dep.mod_name.clone());
                        removed = true;
                    }
                }
                if !removed {
                    break;
                }
            }
        }
        for request in recipients {
            use super::requests::RequestStatus;
            let changed = self.transition_request_status(
                request,
                &[RequestStatus::Queued, RequestStatus::Approved],
                if reject_by.is_some() {
                    RequestStatus::Rejected
                } else {
                    RequestStatus::Pending
                },
                reject_by,
                Some(if reject_by.is_some() {
                    "Unstaged and rejected"
                } else {
                    "Unstaged · needs review"
                }),
            )?;
            if !changed {
                return Err(conflict("linked request decision changed; refresh first"));
            }
            if let Some(actor) = reject_by {
                self.set_request_resolver(request, actor, Some("Unstaged and rejected"))?;
            }
            self.conn().execute(
                "DELETE FROM request_queue_links WHERE request_id=?1",
                [request],
            )?;
        }
        self.delete_pending_op(id)?;
        tx.commit()?;
        Ok((op, cancelled))
    }
}
