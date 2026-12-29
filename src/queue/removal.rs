//! Destructive authorization covers reverse dependents, even for target-only deletion.
//! Reservations commit before filesystem work and never expire after interruption.
use std::{collections::BTreeSet, sync::Arc};

use anyhow::{bail, Context, Result};
use rusqlite::{params, Transaction, TransactionBehavior};

use crate::{
    config::Config,
    db::Database,
    dirs::QumaDirs,
    server_transition::{PreparedUpdate, TransitionGuard},
};

pub enum RemovalRequest {
    TargetMod(i64),
    CascadeMod(i64),
    /// The exact dependent IDs shown before the operator's prompt, not a fresh cascade.
    NamedCascade {
        root: i64,
        dependents: Vec<i64>,
    },
    Addon(i64),
}

pub struct RemovalReservation {
    id: i64,
    row_id: Option<i64>,
    mods: Vec<i64>,
    addons: Vec<i64>,
    exact: Option<super::lifecycle::RemovalPreview>,
    guard: Arc<TransitionGuard>,
}

/// Reserve under installation exclusion and SQLite writer exclusion. No filesystem
/// mutation happens here; dropping this token deliberately does NOT release ownership.
pub fn reserve(
    db: &Database,
    dirs: &QumaDirs,
    guard: Arc<TransitionGuard>,
    request: RemovalRequest,
    row_id: Option<i64>,
) -> Result<RemovalReservation> {
    guard.validate(dirs)?;
    let tx = Transaction::new_unchecked(db.conn(), TransactionBehavior::Immediate)?;
    let target_keys = match &request {
        RemovalRequest::Addon(id) => subject_keys(db, "addon", *id)?,
        RemovalRequest::TargetMod(id) | RemovalRequest::CascadeMod(id) => {
            subject_keys(db, "mod", *id)?
        }
        RemovalRequest::NamedCascade { root, .. } => subject_keys(db, "mod", *root)?,
    };
    let (mods, addons, subjects) = footprint(db, request)?;
    if let Some(row) = row_id {
        let op = db
            .list_pending_ops()?
            .into_iter()
            .find(|op| op.id == row)
            .context("removal row disappeared")?;
        if op.action != crate::db::users::QueueAction::Remove
            || op.review_policy != crate::db::queue_review::ReviewPolicy::CliAutomatic
        {
            bail!("protected removal has no confirmed named cascade");
        }
        if !db
            .select_pending_ops(
                db.list_pending_ops()?,
                crate::db::queue_review::ReviewPolicy::CliAutomatic,
                &BTreeSet::new(),
            )?
            .iter()
            .any(|p| p.id == row)
        {
            bail!("removal blocked: protected prerequisite or unresolved execution/removal reservation");
        }
        let matches = if op.item_type == "mod" {
            op.forge_mod_id
                .is_some_and(|id| target_keys.contains(&format!("mod:forge:{id}")))
        } else {
            op.forge_addon_id
                .is_some_and(|id| target_keys.contains(&format!("addon:forge:{id}")))
        };
        if !matches {
            bail!("removal row does not identify the requested target");
        }
    }
    for subject in &subjects {
        let conflict: bool = db.conn().query_row(
            "SELECT EXISTS(SELECT 1 FROM pending_references ref
             JOIN pending_operations p ON p.id=ref.row_id
             WHERE ref.subject_key=?1 AND p.id IS NOT ?2 AND
             (p.review_policy='review_required' OR EXISTS(SELECT 1 FROM queue_claims c WHERE c.row_id=p.id AND c.status IN ('claimed','started','uncertain'))))
             OR EXISTS(SELECT 1 FROM queue_claims WHERE subject_key=?1 AND status IN ('claimed','started','uncertain'))
             OR EXISTS(SELECT 1 FROM active_removal_subjects WHERE subject_key=?1)",
            params![subject,row_id], |r|r.get(0))?;
        if conflict {
            bail!("removal blocked: protected work or unresolved claim/reservation for {subject}");
        }
    }
    require_clean_publication(db)?;
    db.conn().execute(
        "INSERT INTO queue_removals(row_id,status) VALUES (?1,'reserved')",
        [row_id],
    )?;
    let id = db.conn().last_insert_rowid();
    for subject in subjects {
        db.conn().execute(
            "INSERT INTO queue_removal_subjects(removal_id,subject_key) VALUES (?1,?2)",
            params![id, subject],
        )?;
    }
    tx.commit()?;
    Ok(RemovalReservation {
        id,
        row_id,
        mods,
        addons,
        exact: None,
        guard,
    })
}

/// Only the already-owned frozen claim can authorize the dashboard cascade.
pub(crate) fn reserve_reviewed(
    db: &Database,
    dirs: &QumaDirs,
    guard: Arc<TransitionGuard>,
    claim: &crate::db::queue_claims::Claim,
) -> Result<RemovalReservation> {
    guard.validate(dirs)?;
    let tx = Transaction::new_unchecked(db.conn(), TransactionBehavior::Immediate)?;
    let owned: bool = db.conn().query_row("SELECT EXISTS(SELECT 1 FROM queue_claims WHERE attempt_id=?1 AND row_id=?2 AND status='claimed' AND frozen=?3)", params![claim.attempt,claim.item.row_id,serde_json::to_string(&claim.item)?], |r|r.get(0))?;
    anyhow::ensure!(owned, "reviewed removal claim is not owned");
    let subjects = super::lifecycle::validate_item(db, &claim.item)?;
    let metadata: serde_json::Value = serde_json::from_str(&claim.item.metadata)?;
    let preview: super::lifecycle::RemovalPreview =
        serde_json::from_value(metadata["removal_preview"].clone())?;
    require_clean_publication(db)?;
    db.conn().execute(
        "INSERT INTO queue_removals(row_id,status) VALUES (?1,'reserved')",
        [claim.item.row_id],
    )?;
    let id = db.conn().last_insert_rowid();
    for subject in subjects {
        db.conn().execute(
            "INSERT INTO queue_removal_subjects(removal_id,subject_key) VALUES (?1,?2)",
            params![id, subject],
        )?;
    }
    tx.commit()?;
    Ok(RemovalReservation {
        id,
        row_id: Some(claim.item.row_id),
        mods: vec![],
        addons: vec![],
        exact: Some(preview),
        guard,
    })
}

// Refuse before inserting a reservation: no removal was attempted, so there is
// no second operation to mark uncertain while the first publication is dirty.
fn require_clean_publication(db: &Database) -> Result<()> {
    anyhow::ensure!(
        !db.publication_work_needed()?,
        "removal blocked: publication already has an unresolved write intent"
    );
    Ok(())
}

fn footprint(
    db: &Database,
    request: RemovalRequest,
) -> Result<(Vec<i64>, Vec<i64>, BTreeSet<String>)> {
    if let RemovalRequest::Addon(id) = request {
        db.get_addon(id)?.context("addon no longer installed")?;
        let subjects = subject_keys(db, "addon", id)?;
        return Ok((vec![], vec![id], subjects));
    }
    let root = match &request {
        RemovalRequest::TargetMod(id) | RemovalRequest::CascadeMod(id) => *id,
        RemovalRequest::NamedCascade { root, .. } => *root,
        RemovalRequest::Addon(_) => unreachable!(),
    };
    db.get_mod(root)?.context("mod no longer installed")?;
    let mut stmt = db
        .conn()
        .prepare("SELECT id FROM installed_removal_mods WHERE root=?1 ORDER BY id")?;
    let affected: BTreeSet<i64> = stmt
        .query_map([root], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    validate_graph(db, &affected)?;
    let mods = match request {
        RemovalRequest::TargetMod(_) => vec![root],
        RemovalRequest::CascadeMod(_) => affected
            .iter()
            .copied()
            .filter(|id| *id != root)
            .chain([root])
            .collect(),
        RemovalRequest::NamedCascade { dependents, .. } => {
            let named: BTreeSet<_> = dependents.iter().copied().chain([root]).collect();
            if named != affected {
                bail!(
                    "dependency cascade changed since confirmation; review the named removal again"
                );
            }
            let mut seen = BTreeSet::new();
            dependents
                .into_iter()
                .rev()
                .filter(|id| *id != root && seen.insert(*id))
                .chain([root])
                .collect()
        }
        RemovalRequest::Addon(_) => unreachable!(),
    };
    let mut stmt = db
        .conn()
        .prepare("SELECT subject_key FROM installed_removal_subjects WHERE root=?1")?;
    let subjects = stmt
        .query_map([root], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    // Addons are owned by the selected mods and removed by the low-level primitive.
    Ok((mods, vec![], subjects))
}

fn subject_keys(db: &Database, kind: &str, id: i64) -> Result<BTreeSet<String>> {
    let mut stmt = db
        .conn()
        .prepare("SELECT subject_key FROM installed_subjects WHERE kind=?1 AND id=?2")?;
    let rows = stmt
        .query_map(params![kind, id], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(rows)
}

fn validate_graph(db: &Database, affected: &BTreeSet<i64>) -> Result<()> {
    for edge in db.get_all_dependencies()? {
        let local = edge
            .depends_on_mod_id
            .map(|id| db.get_mod(id))
            .transpose()?
            .flatten();
        let forge = edge
            .depends_on_forge_id
            .map(|id| db.get_mod_by_forge_id(id))
            .transpose()?
            .flatten();
        let relevant = affected.contains(&edge.mod_id)
            || local.as_ref().is_some_and(|m| affected.contains(&m.id))
            || forge.as_ref().is_some_and(|m| affected.contains(&m.id));
        if relevant
            && (local.is_none() && forge.is_none()
                || matches!((&local,&forge),(Some(a),Some(b)) if a.id!=b.id))
        {
            bail!("unresolvable installed dependency {} prevents safe removal; reconcile the graph first",edge.id);
        }
        if edge.depends_on_mod_id.is_none() && edge.depends_on_forge_id.is_none() {
            bail!(
                "unresolvable installed dependency {} has no stable target",
                edge.id
            );
        }
    }
    Ok(())
}

impl RemovalReservation {
    pub fn execute(
        self,
        prepared: &PreparedUpdate,
        db: &Database,
        dirs: &QumaDirs,
        config: &Config,
    ) -> Result<()> {
        prepared.validate(dirs)?;
        self.guard.validate(dirs)?;
        let result = self.execute_owned(prepared, db, dirs, config);
        if let Err(error) = &result {
            db.conn().execute("UPDATE queue_removals SET status='uncertain',reason=?2 WHERE id=?1 AND status='reserved'",
                params![self.id,format!("removal may be partial; manual reconciliation required: {error:#}")])?;
        }
        result
    }

    fn execute_owned(
        &self,
        prepared: &PreparedUpdate,
        db: &Database,
        dirs: &QumaDirs,
        config: &Config,
    ) -> Result<()> {
        let owned:bool=db.conn().query_row("SELECT EXISTS(SELECT 1 FROM queue_removals WHERE id=?1 AND status='reserved' AND row_id IS ?2)",params![self.id,self.row_id],|r|r.get(0))?;
        if !owned {
            bail!("removal ownership is uncertain; manual reconciliation required");
        }
        if let Some(preview) = &self.exact {
            anyhow::ensure!(
                *preview == super::lifecycle::removal_preview(db, preview.root)?,
                "removal changed after reservation; refusing mutation"
            );
            for target in &preview.targets {
                match target.identity {
                    super::lifecycle::RemovalRoot::Mod(id) => {
                        let incoming: bool = db.conn().query_row("SELECT EXISTS(SELECT 1 FROM mod_dependencies d JOIN installed_mods m ON m.id=?1 WHERE d.depends_on_mod_id=m.id OR d.depends_on_forge_id=m.forge_mod_id) OR EXISTS(SELECT 1 FROM addon_dependencies d JOIN installed_mods m ON m.id=?1 WHERE d.depends_on_mod_id=m.id OR d.depends_on_forge_id=m.forge_mod_id)", [id], |r|r.get(0))?;
                        anyhow::ensure!(
                            !incoming,
                            "new or unordered dependent blocks leaf removal"
                        );
                        crate::ops::remove_mod_leaf(prepared, db, dirs, config, id)?;
                    }
                    super::lifecycle::RemovalRoot::Addon(id) => {
                        crate::ops::remove_addon_reserved(prepared, db, dirs, config, id)?;
                    }
                }
            }
        }
        for &addon in &self.addons {
            crate::ops::remove_addon_reserved(prepared, db, dirs, config, addon)?;
        }
        for &id in &self.mods {
            crate::ops::remove_mod_reserved(prepared, db, dirs, config, id)?;
        }
        let tx = Transaction::new_unchecked(db.conn(), TransactionBehavior::Immediate)?;
        // Removal changes current installation, not historical request fulfillment.
        db.conn().execute("UPDATE queue_removals SET status='applied',reason='exact removal completed' WHERE id=?1",[self.id])?;
        if let Some(row) = self.row_id.filter(|_| self.exact.is_none()) {
            if db.delete_pending_op(row)? != 1 {
                bail!("removed queue row disappeared before retirement");
            }
        }
        tx.commit()?;
        Ok(())
    }
}

/// Shared automatic adapter. Callers keep their existing transition/overlay guard.
pub fn apply_automatic(
    prepared: &PreparedUpdate,
    db: &Database,
    dirs: &QumaDirs,
    config: &Config,
    guard: Arc<TransitionGuard>,
    op: &crate::db::users::PendingOperation,
) -> Result<()> {
    let request = if op.item_type == "addon" {
        RemovalRequest::Addon(
            db.get_addon_by_forge_id(op.forge_addon_id.context("missing addon identity")?)?
                .context("addon no longer installed; reconcile queued removal")?
                .id,
        )
    } else {
        RemovalRequest::CascadeMod(
            db.get_mod_by_forge_id(op.forge_mod_id.context("missing mod identity")?)?
                .context("mod no longer installed; reconcile queued removal")?
                .id,
        )
    };
    reserve(db, dirs, guard, request, Some(op.id))?.execute(prepared, db, dirs, config)
}
