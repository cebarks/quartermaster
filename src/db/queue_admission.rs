//! Shared checks for lookup/reuse paths that do not necessarily INSERT a row.
use super::{
    queue_review::ReviewPolicy,
    users::{PendingOperation, QueueAction},
    Database,
};
use rusqlite::{Transaction, TransactionBehavior};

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
    let child = metadata(op);
    ops.iter()
        .filter(|parent| parent.id != retiring && parent.id != op.id && parent.item_type == "mod")
        .any(|parent| {
            let parent_pins = metadata(parent);
            let forward = parent_pins
                .get("dependencies")
                .and_then(|v| v.as_array())
                .is_some_and(|pins| {
                    pins.iter().any(|pin| {
                        pin.get("forge_mod_id").and_then(|v| v.as_i64()) == op.forge_mod_id
                    })
                });
            let reverse = child
                .get("queued_for")
                .and_then(|v| v.as_array())
                .is_some_and(|parents| {
                    parents
                        .iter()
                        .any(|id| id.as_i64().is_some() && id.as_i64() == parent.forge_mod_id)
                });
            forward || reverse
        })
}

impl Database {
    /// Shared queued Forge-install publication for CLI and web. Identical work
    /// is idempotent only within its own policy and captured target evidence.
    pub(crate) fn admit_forge_install_captured(
        &self,
        op: &super::users::InsertPendingOp<'_>,
        artifact: &(String, i64),
        retained: Option<&crate::queue::stage::PreparedReuse>,
    ) -> rusqlite::Result<i64> {
        if op.action != QueueAction::Install || op.item_type != "mod" || op.source != "forge" {
            return Err(conflict("not a queued Forge mod install"));
        }
        let forge_id = op
            .forge_mod_id
            .ok_or_else(|| conflict("missing Forge identity"))?;
        let subject = format!("mod:forge:{forge_id}");
        let tx = self
            .conn()
            .is_autocommit()
            .then(|| Transaction::new_unchecked(self.conn(), TransactionBehavior::Immediate))
            .transpose()?;
        self.pending_for_policy(&subject, op.action, op.review_policy)?;
        if self.get_mod_by_forge_id(forge_id)?.is_some() {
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
                || old.artifact_sha256.as_ref() != Some(&artifact.0)
                || old.artifact_size != Some(artifact.1)
            {
                return Err(conflict(
                    "queued subject has incompatible target or evidence",
                ));
            }
            if metadata.get("auto_dependency").and_then(|v| v.as_bool()) != Some(true) {
                retained["auto_dependency"] = false.into();
            }
            if let Some(parents) = metadata
                .get_mut("queued_for")
                .and_then(|v| v.as_array_mut())
            {
                let existing = retained
                    .as_object_mut()
                    .ok_or_else(|| conflict("invalid queued metadata"))?
                    .entry("queued_for")
                    .or_insert_with(|| serde_json::json!([]))
                    .as_array_mut()
                    .ok_or_else(|| conflict("invalid queued parents"))?;
                for parent in parents {
                    if !existing.contains(parent) {
                        existing.push(parent.clone());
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
            .entry("queued_for")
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
        if let Some(parent) = op
            .as_ref()
            .filter(|op| op.item_type == "mod")
            .and_then(|op| op.forge_mod_id)
        {
            let children: Vec<_> = self
                .list_dep_ops_for_parent(parent)?
                .into_iter()
                .filter(|dep| dep.id != id)
                .collect();
            for dep in &children {
                let mut meta: serde_json::Value =
                    serde_json::from_str(dep.metadata.as_deref().unwrap_or("{}"))
                        .map_err(|_| conflict("dependency metadata is invalid"))?;
                let parents = meta
                    .get_mut("queued_for")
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
