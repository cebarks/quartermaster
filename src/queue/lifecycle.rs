//! Exact installed-state operations: no downloads and no live writes at staging.
use std::collections::{BTreeMap, BTreeSet};

use anyhow::{bail, ensure, Context, Result};
use rusqlite::{params, Transaction, TransactionBehavior};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::review::{InstalledState, ReviewItem};
use crate::db::{
    queue_review::ReviewPolicy,
    users::{InsertPendingOp, QueueAction},
    Database,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RemovalRoot {
    Mod(i64),
    Addon(i64),
}

impl RemovalRoot {
    pub fn kind(self) -> &'static str {
        match self {
            Self::Mod(_) => "mod",
            Self::Addon(_) => "addon",
        }
    }
    pub fn id(self) -> i64 {
        match self {
            Self::Mod(id) | Self::Addon(id) => id,
        }
    }
    pub(crate) fn keys(self, db: &Database) -> Result<Vec<String>> {
        let mut stmt = db.conn().prepare("SELECT subject_key FROM installed_subjects WHERE kind=?1 AND id=?2 ORDER BY subject_key")?;
        let keys = stmt
            .query_map(params![self.kind(), self.id()], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        Ok(keys)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemovalTarget {
    pub identity: RemovalRoot,
    pub name: String,
    pub state: InstalledState,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemovalPreview {
    pub root: RemovalRoot,
    pub targets: Vec<RemovalTarget>,
    pub edges: Vec<serde_json::Value>,
    pub subjects: Vec<String>,
    pub digest: String,
}

fn target(db: &Database, identity: RemovalRoot) -> Result<RemovalTarget> {
    let (name, state) = match identity {
        RemovalRoot::Mod(id) => (
            db.get_mod(id)?.context("mod no longer installed")?.name,
            super::review::installed_local(db, id)?.context("mod no longer installed")?,
        ),
        RemovalRoot::Addon(id) => {
            let addon = db.get_addon(id)?.context("add-on no longer installed")?;
            (
                addon.name,
                super::review::installed_addon(db, addon.forge_addon_id)?
                    .context("add-on no longer installed")?,
            )
        }
    };
    Ok(RemovalTarget {
        identity,
        name,
        state,
    })
}

// Both endpoint namespaces must agree. Never interpret addon_id as mod_id.
fn endpoint(db: &Database, local: Option<i64>, forge: Option<i64>) -> Result<i64> {
    let a = local.map(|id| db.get_mod(id)).transpose()?.flatten();
    let b = forge
        .map(|id| db.get_mod_by_forge_id(id))
        .transpose()?
        .flatten();
    ensure!(
        !matches!((&a, &b), (Some(a), Some(b)) if a.id != b.id),
        "conflicting installed dependency endpoints; reconcile before removal"
    );
    Ok(a.or(b)
        .context("unresolved installed dependency; reconcile before removal")?
        .id)
}

/// Ordered reverse closure with owned and dependent add-ons. The digest binds
/// exact installed identities, pins, ownership and dependency evidence.
pub fn removal_preview(db: &Database, root: RemovalRoot) -> Result<RemovalPreview> {
    target(db, root)?;
    let mut reverse: BTreeMap<RemovalRoot, BTreeSet<RemovalRoot>> = BTreeMap::new();
    let mut edges = Vec::new();
    for dep in db.get_all_dependencies()? {
        let to = RemovalRoot::Mod(endpoint(
            db,
            dep.depends_on_mod_id,
            dep.depends_on_forge_id,
        )?);
        let from = RemovalRoot::Mod(dep.mod_id);
        reverse.entry(to).or_default().insert(from);
        edges.push((
            from,
            to,
            serde_json::json!([
                "mod",
                dep.id,
                dep.mod_id,
                dep.depends_on_mod_id,
                dep.depends_on_forge_id,
                dep.depends_on_name,
                dep.version_constraint
            ]),
        ));
    }
    for addon in db.list_addons()? {
        let from = RemovalRoot::Addon(addon.id);
        let to = RemovalRoot::Mod(addon.parent_mod_id);
        reverse.entry(to).or_default().insert(from);
        edges.push((
            from,
            to,
            serde_json::json!(["owner", addon.id, addon.parent_mod_id]),
        ));
    }
    let mut stmt = db.conn().prepare("SELECT addon_id,depends_on_mod_id,depends_on_forge_id,version_id,version FROM addon_dependencies ORDER BY addon_id,depends_on_forge_id")?;
    let deps = stmt.query_map([], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, Option<i64>>(1)?,
            r.get::<_, i64>(2)?,
            r.get::<_, i64>(3)?,
            r.get::<_, String>(4)?,
        ))
    })?;
    for dep in deps {
        let (addon, local, forge, pin, version) = dep?;
        let from = RemovalRoot::Addon(addon);
        let to = RemovalRoot::Mod(endpoint(db, local, Some(forge))?);
        reverse.entry(to).or_default().insert(from);
        edges.push((
            from,
            to,
            serde_json::json!(["addon", addon, local, forge, pin, version]),
        ));
    }
    let mut ordered = Vec::new();
    visit(
        root,
        &reverse,
        &mut BTreeSet::new(),
        &mut BTreeSet::new(),
        &mut ordered,
    )?;
    let affected: BTreeSet<_> = ordered.iter().copied().collect();
    let edges = edges
        .into_iter()
        .filter(|(a, b, _)| affected.contains(a) || affected.contains(b))
        .map(|(_, _, v)| v)
        .collect();
    let targets = ordered
        .into_iter()
        .map(|id| target(db, id))
        .collect::<Result<Vec<_>>>()?;
    let mut subjects = BTreeSet::new();
    for t in &targets {
        subjects.extend(t.identity.keys(db)?);
    }
    let mut preview = RemovalPreview {
        root,
        targets,
        edges,
        subjects: subjects.into_iter().collect(),
        digest: String::new(),
    };
    preview.digest = format!("{:x}", Sha256::digest(serde_json::to_vec(&preview)?));
    Ok(preview)
}

fn visit(
    node: RemovalRoot,
    graph: &BTreeMap<RemovalRoot, BTreeSet<RemovalRoot>>,
    active: &mut BTreeSet<RemovalRoot>,
    done: &mut BTreeSet<RemovalRoot>,
    order: &mut Vec<RemovalRoot>,
) -> Result<()> {
    if done.contains(&node) {
        return Ok(());
    }
    ensure!(
        active.insert(node),
        "dependency cycle prevents safe removal; reconcile the graph before staging"
    );
    if let Some(children) = graph.get(&node) {
        for child in children {
            visit(*child, graph, active, done, order)?;
        }
    }
    active.remove(&node);
    done.insert(node);
    order.push(node);
    Ok(())
}

/// Publish one protected root, retaining the entire cascade as its authority.
/// An identical desire is idempotent; changing it requires explicit unstage.
pub fn stage_lifecycle(
    db: &Database,
    root: RemovalRoot,
    action: QueueAction,
    digest: Option<&str>,
    actor: &str,
) -> Result<i64> {
    ensure!(
        matches!(
            action,
            QueueAction::Remove | QueueAction::Enable | QueueAction::Disable
        ),
        "not a lifecycle action"
    );
    let tx = Transaction::new_unchecked(db.conn(), TransactionBehavior::Immediate)?;
    let installed = target(db, root)?;
    let preview = if action == QueueAction::Remove {
        let preview = removal_preview(db, root)?;
        ensure!(
            digest == Some(preview.digest.as_str()),
            "removal cascade changed; refresh the full preview and confirm again"
        );
        Some(preview)
    } else {
        None
    };
    let subjects = match &preview {
        Some(p) => p.subjects.clone(),
        None => root.keys(db)?,
    };
    let metadata = serde_json::json!({"lifecycle_root":root,"local_mod_id": if root.kind()=="mod" { Some(root.id()) } else { None }, "installed_target":installed.state,"version":installed.state.version,"dependencies":[],"affected_subjects":subjects,"removal_preview":preview}).to_string();
    let mut existing = None;
    for op in db.list_pending_ops()? {
        if op.metadata.as_deref() == Some(&metadata)
            && op.action == action
            && op.review_policy == ReviewPolicy::ReviewRequired
        {
            ensure!(
                !db.queue_row_claimed(op.id)?,
                "operation is already claimed; wait or reconcile"
            );
            existing = Some(op.id);
        }
    }
    for subject in &subjects {
        let conflict: bool = db.conn().query_row("SELECT EXISTS(SELECT 1 FROM pending_references WHERE subject_key=?1 AND row_id IS NOT ?2) OR EXISTS(SELECT 1 FROM active_queue_references WHERE subject_key=?1) OR EXISTS(SELECT 1 FROM active_removal_subjects WHERE subject_key=?1)", params![subject,existing], |r| r.get(0))?;
        ensure!(!conflict, "staged or in-flight work conflicts with this operation; explicitly unstage before changing the target");
    }
    if let Some(id) = existing {
        tx.commit()?;
        return Ok(id);
    }
    let id = db.insert_pending_op(&InsertPendingOp {
        action,
        forge_mod_id: if root.kind() == "mod" {
            installed.state.forge_id
        } else {
            None
        },
        forge_version_id: installed.state.forge_version_id,
        mod_name: &installed.name,
        metadata: Some(&metadata),
        queued_by: Some(actor),
        item_type: root.kind(),
        forge_addon_id: if root.kind() == "addon" {
            installed.state.forge_id
        } else {
            None
        },
        archive_path: None,
        source: &installed.state.source,
        source_url: installed.state.source_url.as_deref(),
        origin: "web",
        review_policy: ReviewPolicy::ReviewRequired,
    })?;
    tx.commit()?;
    Ok(id)
}

pub(crate) fn execute(
    db: &Database,
    dirs: &crate::dirs::QumaDirs,
    config: &crate::config::Config,
    prepared: &crate::server_transition::PreparedUpdate,
    claim: &crate::db::queue_claims::Claim,
) -> Result<()> {
    let preflight = (|| {
        prepared.validate(dirs)?;
        ensure!(
            prepared.managed_stop_verified(),
            "managed stop is not verified"
        );
        validate_item(db, &claim.item)?;
        if claim.item.action == "remove" {
            super::removal::reserve_reviewed(db, dirs, prepared.guard(), claim).map(Some)
        } else {
            Ok(None)
        }
    })();
    let reservation = match preflight {
        Ok(reservation) => reservation,
        Err(error) => {
            db.set_queue_claim(
                claim,
                "failed",
                &format!("lifecycle preflight: {error}"),
                None,
            )?;
            return Err(error);
        }
    };
    db.set_queue_claim(
        claim,
        "started",
        "exact installed-state operation intended",
        None,
    )?;
    let result = (|| {
        if let Some(reservation) = reservation {
            reservation.execute(prepared, db, dirs, config)?;
        } else {
            let old = claim
                .item
                .installed
                .as_ref()
                .context("missing installed state")?;
            let disable = claim.item.action == "disable";
            if old.disabled != disable {
                match (claim.item.item_type.as_str(), disable) {
                    ("mod", true) => {
                        crate::ops::disable_mod(prepared, db, dirs, config, old.local_id)?
                    }
                    ("mod", false) => {
                        crate::ops::enable_mod(prepared, db, dirs, config, old.local_id)?
                    }
                    ("addon", true) => {
                        crate::ops::disable_addon(prepared, db, dirs, config, old.local_id)?
                    }
                    ("addon", false) => {
                        crate::ops::enable_addon(prepared, db, dirs, config, old.local_id)?
                    }
                    _ => bail!("unknown lifecycle kind"),
                }
            }
        }
        db.finalize_queue_claim(claim)
    })();
    if let Err(error) = &result {
        db.set_queue_claim(
            claim,
            "uncertain",
            &format!("lifecycle may be partial; reconcile manually: {error}"),
            None,
        )?;
    }
    result
}

pub(crate) fn prove_completed(db: &Database, item: &ReviewItem) -> Result<()> {
    let metadata: serde_json::Value = serde_json::from_str(&item.metadata)?;
    if item.action == "remove" {
        let preview: RemovalPreview = serde_json::from_value(metadata["removal_preview"].clone())?;
        for t in preview.targets {
            let exists = match t.identity {
                RemovalRoot::Mod(id) => db.get_mod(id)?.is_some(),
                RemovalRoot::Addon(id) => db.get_addon(id)?.is_some(),
            };
            ensure!(!exists, "confirmed removal target still installed");
        }
    } else {
        let root: RemovalRoot = serde_json::from_value(metadata["lifecycle_root"].clone())?;
        let mut expected = item.installed.clone().context("missing lifecycle target")?;
        expected.disabled = item.action == "disable";
        ensure!(
            target(db, root)?.state == expected,
            "desired state not established"
        );
    }
    Ok(())
}

pub(crate) fn validate_item(db: &Database, item: &ReviewItem) -> Result<Vec<String>> {
    ensure!(
        item.policy == ReviewPolicy::ReviewRequired,
        "automatic lifecycle work has no dashboard consent"
    );
    let metadata: serde_json::Value = serde_json::from_str(&item.metadata)?;
    let root: RemovalRoot = serde_json::from_value(metadata["lifecycle_root"].clone())?;
    ensure!(
        root.kind() == item.item_type,
        "lifecycle identity kind mismatch"
    );
    let current = target(db, root)?;
    ensure!(
        Some(&current.state) == item.installed.as_ref()
            && serde_json::to_value(&current.state)? == metadata["installed_target"],
        "installed target changed; unstage and re-stage"
    );
    let keys = root.keys(db)?;
    ensure!(
        keys.contains(&item.subject_key),
        "lifecycle subject mismatch"
    );
    let subjects = if item.action == "remove" {
        let frozen: RemovalPreview = serde_json::from_value(metadata["removal_preview"].clone())?;
        ensure!(
            frozen == removal_preview(db, root)?,
            "removal cascade changed; unstage and confirm a fresh preview"
        );
        frozen.subjects
    } else {
        ensure!(
            matches!(item.action.as_str(), "enable" | "disable"),
            "unsupported lifecycle action"
        );
        keys
    };
    ensure!(
        serde_json::to_value(&subjects)? == metadata["affected_subjects"],
        "affected subjects mismatch"
    );
    for subject in &subjects {
        let conflict: bool = db.conn().query_row("SELECT EXISTS(SELECT 1 FROM pending_references WHERE subject_key=?1 AND row_id!=?2) OR EXISTS(SELECT 1 FROM active_removal_subjects WHERE subject_key=?1) OR EXISTS(SELECT 1 FROM active_queue_references WHERE subject_key=?1 AND row_id!=?2)",params![subject,item.row_id], |r|r.get(0))?;
        if conflict {
            bail!("conflicting operation or reservation; resolve before review");
        }
    }
    Ok(subjects)
}
