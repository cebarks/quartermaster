//! Durable ownership has no expiry: time passing never makes ambiguous work safe to replay.
use super::Database;
use crate::queue::review::{review_snapshot, ReviewBatch, ReviewItem, ReviewScope};
use anyhow::{bail, Context, Result};
use rusqlite::{params, OptionalExtension, Transaction, TransactionBehavior};

#[derive(Debug)]
pub(crate) struct Claim {
    pub attempt: i64,
    pub item: ReviewItem,
    pub required_rows: Vec<i64>,
    pub status: String,
    pub evidence: Option<String>,
}

#[derive(Debug)]
pub struct QueueOutcome {
    pub scope: String,
    pub row_id: i64,
    pub name: String,
    pub status: String,
    pub reason: String,
}

impl Database {
    /// Manager/operator-only journal view, including successful retired rows.
    pub fn recent_queue_outcomes(&self) -> Result<Vec<QueueOutcome>> {
        let mut stmt = self.conn().prepare("SELECT a.scope,c.row_id,c.frozen,c.status,c.reason FROM queue_claims c JOIN queue_attempts a ON a.id=c.attempt_id ORDER BY c.attempt_id DESC,c.ordinal LIMIT 50")?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get(1)?,
                r.get::<_, String>(2)?,
                r.get(3)?,
                r.get(4)?,
            ))
        })?;
        let mut outcomes = rows
            .map(|r| {
                let (scope, row_id, frozen, status, reason) = r?;
                let item: ReviewItem = serde_json::from_str(&frozen)?;
                Ok(QueueOutcome {
                    scope,
                    row_id,
                    name: item.name,
                    status,
                    reason,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        let mut removals = self.conn().prepare("SELECT r.row_id,r.status,r.reason,group_concat(s.subject_key, ', ') FROM queue_removals r JOIN queue_removal_subjects s ON s.removal_id=r.id WHERE r.row_id IS NOT NULL AND NOT EXISTS (SELECT 1 FROM queue_claims c JOIN queue_attempts a ON a.id=c.attempt_id WHERE c.row_id=r.row_id AND a.scope='protected') GROUP BY r.id ORDER BY r.id DESC LIMIT 50")?;
        let rows = removals.query_map([], |r| {
            Ok(QueueOutcome {
                scope: "automatic removal".into(),
                row_id: r.get(0)?,
                status: r.get(1)?,
                reason: r.get(2)?,
                name: r.get(3)?,
            })
        })?;
        outcomes.extend(rows.collect::<rusqlite::Result<Vec<_>>>()?);
        Ok(outcomes)
    }

    /// Reopened reservations cannot prove that no deletion occurred. Retain their
    /// ownership and journal rather than acquiring a new execution claim.
    pub(crate) fn unresolved_removal_reason(&self, row_id: i64) -> Result<Option<String>> {
        self.conn().execute(
            "UPDATE queue_removals SET status='uncertain',
             reason=CASE WHEN reason='' THEN 'Unresolved removal reservation; manual reconciliation required' ELSE reason END
             WHERE row_id=?1 AND status='reserved'", [row_id])?;
        Ok(self.conn().query_row(
            "SELECT reason FROM queue_removals WHERE row_id=?1 AND status='uncertain' ORDER BY id DESC LIMIT 1",
            [row_id], |r| r.get(0)).optional()?)
    }

    pub(crate) fn record_blocked_removal(&self, row_id: i64, reason: &str) -> Result<()> {
        let tx = Transaction::new_unchecked(self.conn(), TransactionBehavior::Immediate)?;
        let Some(op) = self
            .list_pending_ops()?
            .into_iter()
            .find(|op| op.id == row_id)
        else {
            return Ok(());
        };
        let item = crate::queue::review::review_item(self, &op)?;
        let batch = review_snapshot(self, ReviewScope::Automatic)?;
        let digest = format!("blocked-removal:{row_id}:{}", batch.digest);
        self.conn().execute(
            "INSERT INTO queue_attempts(scope,digest) VALUES ('automatic',?1)",
            [digest],
        )?;
        let attempt = self.conn().last_insert_rowid();
        self.conn().execute("INSERT INTO queue_claims(attempt_id,row_id,ordinal,subject_key,archive_path,frozen,required_rows,status,reason) VALUES (?1,?2,0,?3,'',?4,'[]','blocked',?5)", params![attempt,row_id,item.subject_key,serde_json::to_string(&item)?,reason])?;
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn queue_row_claimed(&self, row: i64) -> rusqlite::Result<bool> {
        // A legacy row can share an artifact path with a different claimed subject.
        // Exclude it too: an old automatic caller may clean that path after applying.
        self.conn().query_row(
            "SELECT EXISTS(SELECT 1 FROM queue_claims c
             JOIN pending_operations p ON p.id=?1
             WHERE c.status IN ('claimed','started','uncertain')
             AND (c.row_id=p.id OR c.subject_key=p.subject_key OR c.archive_path=p.archive_path))
             OR EXISTS(SELECT 1 FROM pending_references p JOIN active_removal_subjects s USING(subject_key) WHERE p.row_id=?1)",
            [row],
            |r| r.get(0),
        )
    }

    pub(crate) fn last_queue_claim(&self, row: i64) -> rusqlite::Result<Option<String>> {
        self.conn().query_row("SELECT attempt_id || ':' || status FROM queue_claims WHERE row_id=?1 ORDER BY attempt_id DESC LIMIT 1",[row],|r|r.get(0)).optional()
    }

    pub(crate) fn claim_review(
        &self,
        scope: ReviewScope,
        digest: &str,
    ) -> Result<(ReviewBatch, Vec<Claim>)> {
        let tx = Transaction::new_unchecked(self.conn(), TransactionBehavior::Immediate)?;
        let batch = review_snapshot(self, scope)?;
        if batch.digest != digest {
            bail!("stale or already claimed review; refresh before confirming");
        }
        let selected: Vec<_> = batch
            .items
            .iter()
            .filter(|i| i.blocked_reason.is_none())
            .collect();
        if selected.is_empty() {
            bail!("review has no executable items");
        }
        self.conn()
            .execute(
                "INSERT INTO queue_attempts(scope,digest) VALUES (?1,?2)",
                params![scope.as_str(), digest],
            )
            .context("review submission was already used")?;
        let attempt = self.conn().last_insert_rowid();
        let mut claims = Vec::new();
        for (ordinal, item) in selected.iter().enumerate() {
            let ordinal = i64::try_from(ordinal)?;
            let mut required_rows = Vec::new();
            for child in &selected {
                let pin = item
                    .required_prerequisites()
                    .context("unknown prerequisite set")?
                    .iter()
                    .any(|pin| {
                        Some(pin.forge_mod_id) == child.forge_mod_id
                            && Some(pin.version_id) == child.target_version_id
                    });
                let meta: serde_json::Value = serde_json::from_str(&child.metadata)?;
                let queued_for = meta
                    .get("queued_for")
                    .and_then(|v| v.as_array())
                    .is_some_and(|parents| parents.iter().any(|v| v.as_i64() == item.forge_mod_id));
                if child.row_id != item.row_id && (pin || queued_for) {
                    required_rows.push(child.row_id);
                }
            }
            // Non-artifact lifecycle claims retain the legacy NOT NULL column without a file path.
            let archive_path = item
                .artifact
                .as_ref()
                .map_or("", |artifact| artifact.path.as_str());
            self.conn().execute("INSERT INTO queue_claims(attempt_id,row_id,ordinal,subject_key,archive_path,frozen,required_rows,status) VALUES (?1,?2,?3,?4,?5,?6,?7,'claimed')",params![attempt,item.row_id,ordinal,item.subject_key,archive_path,serde_json::to_string(item)?,serde_json::to_string(&required_rows)?])?;
            claims.push(Claim {
                attempt,
                item: (*item).clone(),
                required_rows,
                status: "claimed".into(),
                evidence: None,
            });
        }
        tx.commit()?;
        Ok((batch, claims))
    }

    pub(crate) fn claim_automatic(
        &self,
    ) -> Result<(Vec<Claim>, crate::queue::review::ApplyReport)> {
        use crate::db::{queue_review::ReviewPolicy, users::QueueAction};
        use crate::queue::review::{review_item, ApplyReport, ItemOutcome};
        let tx = Transaction::new_unchecked(self.conn(), TransactionBehavior::Immediate)?;
        let all = self.list_pending_ops()?;
        let mut excluded = std::collections::BTreeSet::new();
        let mut items = std::collections::BTreeMap::new();
        let mut reasons = std::collections::BTreeMap::new();
        for op in &all {
            let item = review_item(self, op)?;
            let reason = if op.review_policy != ReviewPolicy::CliAutomatic {
                Some("Protected work remains queued for explicit review".to_owned())
            } else if op.action == QueueAction::Remove {
                excluded.insert(op.id);
                None
            } else if self.queue_row_claimed(op.id)? {
                Some("Unresolved execution/removal ownership; reconciliation required".into())
            } else if !item.request_ids.is_empty()
                && !self.linked_requests_match_target(
                    op.id,
                    item.forge_mod_id,
                    item.target_version_id,
                    item.target_version.as_deref(),
                )?
            {
                Some(
                    "Linked request target or decision no longer matches; unstage and review"
                        .into(),
                )
            } else if self.automatic_retry_needs_review(op.id)? {
                item.blocked_reason.clone()
            } else {
                crate::queue::execute::automatic_blocker(&item)
            };
            if let Some(reason) = reason {
                excluded.insert(op.id);
                reasons.insert(op.id, reason);
            }
            items.insert(op.id, item);
        }
        let selected =
            self.select_pending_ops(all.clone(), ReviewPolicy::CliAutomatic, &excluded)?;
        let mut report = ApplyReport {
            protected_remaining: all
                .iter()
                .filter(|op| op.review_policy == ReviewPolicy::ReviewRequired)
                .map(|op| op.id)
                .collect(),
            ..Default::default()
        };
        for op in &all {
            if op.review_policy == ReviewPolicy::CliAutomatic && op.action == QueueAction::Remove {
                continue;
            }
            if !selected.iter().any(|s| s.id == op.id) {
                report.blocked.push(ItemOutcome {
                    row_id: op.id,
                    reason: reasons.remove(&op.id).unwrap_or_else(|| {
                        "Prerequisite unavailable, protected, claimed, or cyclic".into()
                    }),
                });
            }
        }
        if selected.is_empty() {
            tx.commit()?;
            return Ok((Vec::new(), report));
        }
        let batch = review_snapshot(self, ReviewScope::Automatic)?;
        // The automatic snapshot binds the same context, but is never a confirmation token.
        let digest = format!("automatic:{}", batch.digest);
        self.conn().execute(
            "INSERT INTO queue_attempts(scope,digest) VALUES ('automatic',?1)",
            [&digest],
        )?;
        let attempt = self.conn().last_insert_rowid();
        let mut claims = Vec::new();
        for (ordinal, op) in selected.iter().enumerate() {
            let item = items.get(&op.id).context("selected item missing")?.clone();
            let mut required_rows = Vec::new();
            for child in &selected {
                let pin = item.required_prerequisites().is_some_and(|pins| {
                    pins.iter().any(|pin| {
                        Some(pin.forge_mod_id) == child.forge_mod_id
                            && Some(pin.version_id) == child.forge_version_id
                    })
                });
                let parents = crate::queue::extract_queued_for(child.metadata.as_deref());
                if child.id != op.id
                    && (pin || op.forge_mod_id.is_some_and(|id| parents.contains(&id)))
                {
                    required_rows.push(child.id);
                }
            }
            let archive = &item
                .artifact
                .as_ref()
                .context("missing captured archive")?
                .path;
            self.conn().execute("INSERT INTO queue_claims(attempt_id,row_id,ordinal,subject_key,archive_path,frozen,required_rows,status) VALUES (?1,?2,?3,?4,?5,?6,?7,'claimed')", params![attempt,item.row_id,i64::try_from(ordinal)?,item.subject_key,archive,serde_json::to_string(&item)?,serde_json::to_string(&required_rows)?])?;
            claims.push(Claim {
                attempt,
                item,
                required_rows,
                status: "claimed".into(),
                evidence: None,
            });
        }
        tx.commit()?;
        Ok((claims, report))
    }

    pub(crate) fn automatic_retry_needs_review(&self, row: i64) -> rusqlite::Result<bool> {
        self.conn().query_row(
            "SELECT EXISTS(SELECT 1 FROM queue_claims c JOIN pending_operations p ON p.id=c.row_id
             WHERE p.id=?1 AND p.review_policy='cli_automatic' AND c.status IN ('failed','blocked')
             AND json_array_length(c.required_rows)>0
             AND json_type(CASE WHEN json_valid(p.metadata) THEN p.metadata ELSE '{}' END,'$.dependencies') IS NOT 'array')",
            [row], |r| r.get(0))
    }

    pub(crate) fn has_unresolved_queue_claims(&self) -> rusqlite::Result<bool> {
        self.conn().query_row("SELECT EXISTS(SELECT 1 FROM queue_claims WHERE status IN ('claimed','started','uncertain'))", [], |r|r.get(0))
    }

    pub(crate) fn active_queue_claims(&self) -> Result<Vec<Claim>> {
        let mut stmt=self.conn().prepare("SELECT attempt_id,frozen,required_rows,status,evidence FROM queue_claims WHERE status IN ('claimed','started','uncertain') ORDER BY attempt_id,ordinal")?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, Option<String>>(4)?,
            ))
        })?;
        rows.map(|r| {
            let (attempt, item, required, status, evidence) = r?;
            Ok(Claim {
                attempt,
                item: serde_json::from_str(&item)?,
                required_rows: serde_json::from_str(&required)?,
                status,
                evidence,
            })
        })
        .collect()
    }

    pub(crate) fn set_queue_claim(
        &self,
        claim: &Claim,
        status: &str,
        reason: &str,
        evidence: Option<&str>,
    ) -> Result<()> {
        let changed=self.conn().execute("UPDATE queue_claims SET status=?3,reason=?4,evidence=COALESCE(?5,evidence) WHERE attempt_id=?1 AND row_id=?2 AND status IN ('claimed','started','uncertain')",params![claim.attempt,claim.item.row_id,status,reason,evidence])?;
        if changed != 1 {
            bail!("execution claim no longer owned");
        }
        Ok(())
    }

    /// One parent's edges, request publication, outcome and retirement are atomic.
    pub(crate) fn finalize_queue_claim(&self, claim: &Claim) -> Result<()> {
        let tx = Transaction::new_unchecked(self.conn(), TransactionBehavior::Immediate)?;
        claim.item.validate_required_mods(self)?;
        if matches!(claim.item.action.as_str(), "remove" | "enable" | "disable") {
            crate::queue::lifecycle::prove_completed(self, &claim.item)?;
            self.finish_claim_row(claim)?;
            tx.commit()?;
            return Ok(());
        }
        if claim.item.item_type == "addon" {
            let addon = self
                .get_addon_by_forge_id(claim.item.forge_addon_id.context("missing addon id")?)?
                .context("addon missing")?;
            if Some(addon.forge_version_id) != claim.item.target_version_id
                || Some(&addon.version) != claim.item.target_version.as_ref()
            {
                bail!("addon target mismatch");
            }
            let metadata: serde_json::Value = serde_json::from_str(&claim.item.metadata)?;
            let parent = claim.item.addon_parent()?;
            let parent_id = parent.forge_id.context("missing parent identity")?;
            anyhow::ensure!(
                addon.parent_mod_id == parent.local_id,
                "addon parent changed"
            );
            anyhow::ensure!(
                serde_json::to_value(crate::queue::review::installed_mod(self, parent_id)?)?
                    == serde_json::to_value(Some(parent))?,
                "addon parent state changed"
            );
            if let Some(pins) = &claim.item.prerequisites {
                crate::queue::review::validate_addon_prerequisites(self, &metadata)?;
                let mut resolved = Vec::new();
                for pin in pins {
                    let dependency = self
                        .get_mod_by_forge_id(pin.forge_mod_id)?
                        .context("add-on prerequisite missing")?;
                    anyhow::ensure!(
                        dependency.forge_version_id == Some(pin.version_id),
                        "add-on prerequisite pin changed"
                    );
                    resolved.push((pin, dependency));
                }
                self.conn().execute(
                    "DELETE FROM addon_dependencies WHERE addon_id=?1",
                    [addon.id],
                )?;
                for (pin, dependency) in resolved {
                    self.conn().execute("INSERT INTO addon_dependencies(addon_id,depends_on_mod_id,depends_on_forge_id,version_id,version) VALUES (?1,?2,?3,?4,?5)",
                        rusqlite::params![addon.id,dependency.id,pin.forge_mod_id,pin.version_id,dependency.version])?;
                }
            }
            // An automatic legacy operation with unknown evidence must not prune known relations.
            self.finish_claim_row(claim)?;
            tx.commit()?;
            return Ok(());
        }
        if claim.item.forge_mod_id.is_none() {
            if claim.item.policy != super::queue_review::ReviewPolicy::CliAutomatic
                && (!claim.item.installed_identity_known
                    || claim.item.source != "url"
                    || !(claim.item.subject_key.starts_with("mod:project:")
                        || claim.item.subject_key.starts_with("mod:local:")))
            {
                bail!("unproven reviewed local identity");
            }
            // The executor proved the returned local ID against private file evidence.
            self.finish_claim_row(claim)?;
            tx.commit()?;
            return Ok(());
        }
        let parent = self
            .get_mod_by_forge_id(claim.item.forge_mod_id.context("missing parent identity")?)?
            .context("parent missing")?;
        if parent.forge_version_id != claim.item.target_version_id
            || Some(&parent.version) != claim.item.target_version.as_ref()
        {
            bail!("installed parent does not match frozen target");
        }
        let automatic_pins;
        let pins = if let Some(pins) = &claim.item.prerequisites {
            pins
        } else {
            if claim.item.policy != super::queue_review::ReviewPolicy::CliAutomatic {
                bail!("unknown dependency set");
            }
            automatic_pins = self.automatic_claim_pins(claim)?;
            &automatic_pins
        };
        let mut dependencies = Vec::new();
        for pin in pins {
            let dep = self
                .get_mod_by_forge_id(pin.forge_mod_id)?
                .context("pinned prerequisite missing")?;
            if dep.forge_version_id != Some(pin.version_id) {
                bail!("pinned prerequisite version changed");
            }
            dependencies.push(dep);
        }
        // Authoritative set only: retain matching rows so the upsert repairs old NULL endpoints.
        for edge in self.get_dependencies(parent.id)? {
            if claim.item.prerequisites.is_some()
                && !dependencies
                    .iter()
                    .any(|dep| dep.forge_mod_id == edge.depends_on_forge_id)
            {
                self.conn()
                    .execute("DELETE FROM mod_dependencies WHERE id=?1", [edge.id])?;
            }
        }
        for dep in dependencies {
            self.insert_dependency(
                parent.id,
                Some(dep.id),
                dep.forge_mod_id,
                Some(&dep.name),
                None,
            )?;
        }
        if self.linked_request_ids(claim.item.row_id)? != claim.item.request_ids {
            bail!("linked recipients differ from the frozen claim");
        }
        self.fulfill_linked_requests(
            claim.item.row_id,
            parent.forge_mod_id.context("missing Forge id")?,
            parent.forge_version_id.context("missing version id")?,
            &parent.version,
        )?;
        if claim.item.policy == super::queue_review::ReviewPolicy::CliAutomatic {
            self.fulfill_unlinked_requests(
                parent.forge_mod_id.context("missing Forge id")?,
                parent.forge_version_id,
                &parent.version,
            )?;
        }
        self.finish_claim_row(claim)?;
        tx.commit()?;
        Ok(())
    }

    fn finish_claim_row(&self, claim: &Claim) -> Result<()> {
        self.set_queue_claim(
            claim,
            "applied",
            "installed target and recorded relationships committed",
            None,
        )?;
        if self.delete_pending_op(claim.item.row_id)? != 1 {
            bail!("claimed queue row disappeared");
        }
        Ok(())
    }

    fn automatic_claim_pins(
        &self,
        claim: &Claim,
    ) -> Result<Vec<crate::queue::review::Prerequisite>> {
        let mut stmt = self
            .conn()
            .prepare("SELECT frozen,status FROM queue_claims WHERE attempt_id=?1 AND row_id!=?2")?;
        let rows = stmt.query_map(params![claim.attempt, claim.item.row_id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?;
        let mut pins = Vec::new();
        for row in rows {
            let (frozen, status) = row?;
            let child: ReviewItem = serde_json::from_str(&frozen)?;
            let parents = crate::queue::extract_queued_for(Some(&child.metadata));
            if claim
                .item
                .forge_mod_id
                .is_some_and(|parent| parents.contains(&parent))
            {
                if status != "applied" {
                    bail!("recorded automatic prerequisite incomplete");
                }
                pins.push(crate::queue::review::Prerequisite {
                    forge_mod_id: child.forge_mod_id.context("missing child Forge identity")?,
                    version_id: child.target_version_id.context("missing child target")?,
                });
            }
        }
        Ok(pins)
    }
}
