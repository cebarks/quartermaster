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

impl Database {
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
        let tx = Transaction::new_unchecked(self.conn(), TransactionBehavior::Immediate)?;
        let op = self.list_pending_ops()?.into_iter().find(|op| op.id == id);
        let mut cancelled = Vec::new();
        if let Some(parent) = op
            .as_ref()
            .filter(|op| op.item_type == "mod")
            .and_then(|op| op.forge_mod_id)
        {
            for dep in self
                .list_dep_ops_for_parent(parent)?
                .into_iter()
                .filter(|dep| dep.id != id)
            {
                let mut meta: serde_json::Value =
                    serde_json::from_str(dep.metadata.as_deref().unwrap_or("{}"))
                        .map_err(|_| conflict("dependency metadata is invalid"))?;
                let parents = meta
                    .get_mut("queued_for")
                    .and_then(|v| v.as_array_mut())
                    .ok_or_else(|| conflict("dependency parents are invalid"))?;
                parents.retain(|v| v.as_i64() != Some(parent));
                if parents.is_empty() {
                    self.delete_pending_op(dep.id)?;
                    cancelled.push(dep.mod_name);
                } else {
                    self.update_pending_op_metadata(dep.id, &meta.to_string())?;
                }
            }
        }
        self.delete_pending_op(id)?;
        tx.commit()?;
        Ok((op, cancelled))
    }
}
