//! Read-only canonical previews and the internal confirmed execution contract.
//! A digest alone grants no permission: apply_selection recaptures and claims
//! under SQLite exclusion, verifies private bytes, and requires managed stop.
//! CLI/web confirmation and automatic lifecycle execution share the durable executor.

#[allow(unused_imports)] // Recovery API is also consumed by external integrations.
pub use super::execute::{
    apply_selection, apply_selection_with_prepared, reconcile_claims, ApplyContext, ApplyReport,
    ApplySelection, ItemOutcome,
};
use std::collections::{BTreeMap, BTreeSet};

use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::db::{queue_review::ReviewPolicy, users::PendingOperation, Database};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewScope {
    Protected,
    Automatic,
}

impl ReviewScope {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Protected => "protected",
            Self::Automatic => "automatic",
        }
    }

    pub fn title(self) -> &'static str {
        match self {
            Self::Protected => "Protected review",
            Self::Automatic => "Automatic review",
        }
    }

    fn policy(self) -> ReviewPolicy {
        match self {
            Self::Protected => ReviewPolicy::ReviewRequired,
            Self::Automatic => ReviewPolicy::CliAutomatic,
        }
    }
}

#[derive(Debug, Clone, Serialize, serde::Deserialize)]
pub struct ReviewBatch {
    pub scope: ReviewScope,
    pub digest: String,
    /// Eligible items in prerequisite order, then blocked items in row order.
    pub items: Vec<ReviewItem>,
}

#[derive(Debug, Clone, Serialize, serde::Deserialize)]
pub struct InstalledState {
    pub local_id: i64,
    pub forge_id: Option<i64>,
    pub forge_version_id: Option<i64>,
    pub version: String,
    pub disabled: bool,
    pub source: String,
    pub source_url: Option<String>,
    pub guid: Option<String>,
    pub group_id: Option<i64>,
    pub parent_mod_id: Option<i64>,
    pub mod_version_constraint: Option<String>,
}

#[derive(Debug, Clone, Serialize, serde::Deserialize)]
pub struct ArtifactIdentity {
    pub sha256: String,
    pub size: i64,
    pub path: String,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, serde::Deserialize, Serialize)]
pub struct Prerequisite {
    pub forge_mod_id: i64,
    pub version_id: i64,
}

#[derive(Debug, Clone, Serialize, serde::Deserialize)]
pub struct ReviewItem {
    pub row_id: i64,
    pub subject_key: String,
    pub name: String,
    pub action: String,
    pub item_type: String,
    pub source: String,
    pub source_url: Option<String>,
    pub origin: String,
    pub policy: ReviewPolicy,
    pub forge_mod_id: Option<i64>,
    pub forge_addon_id: Option<i64>,
    pub installed: Option<InstalledState>,
    /// None is not necessarily absence: unknown legacy subjects are blocked.
    pub installed_identity_known: bool,
    pub target_version_id: Option<i64>,
    pub target_version: Option<String>,
    pub artifact: Option<ArtifactIdentity>,
    /// None means unknown, not an empty prerequisite set.
    pub prerequisites: Option<Vec<Prerequisite>>,
    /// Removal cascades have not been confirmed and therefore remain None.
    pub affected_subjects: Option<Vec<String>>,
    /// Canonical metadata preserves unknown fields, request links, dependency
    /// pins and cascade meaning. Missing declarations are NOT an empty graph.
    pub metadata: String,
    pub related_installed: BTreeMap<i64, Option<InstalledState>>,
    pub blocked_reason: Option<String>,
    /// Existing CLI-automatic policy selection, not a validated execution claim.
    /// Legacy automatic metadata can be selected but insufficient for review.
    pub automatic_selected: bool,
    /// Durable attempt/status changes invalidate a prior confirmation.
    pub last_claim: Option<String>,
    /// Recipients are part of the reviewed meaning, not just mutable UI metadata.
    #[serde(default)]
    pub request_ids: Vec<i64>,
    /// Present only for an exact, currently eligible single-request decision.
    #[serde(default)]
    pub reject_request_id: Option<i64>,
}

impl ReviewBatch {
    pub fn has_executable_items(&self) -> bool {
        self.items.iter().any(|item| item.blocked_reason.is_none())
    }
}

impl ReviewItem {
    pub fn installed_version_label(&self) -> &str {
        match &self.installed {
            Some(state) => &state.version,
            None if self.installed_identity_known => "absent",
            None => "unknown",
        }
    }

    pub fn target_version_label(&self) -> &str {
        if self.action == "remove" {
            "remove (unconfirmed)"
        } else {
            self.target_version.as_deref().unwrap_or("unknown")
        }
    }
}

/// Snapshot DB state only; never read archive contents or mutate live files.
/// The canonical v1 fingerprint uses ordered structs/maps, not rendered HTML.
/// It conservatively binds all queued semantic context so cross-scope incoming
/// prerequisite links cannot change without invalidating a future confirmation.
pub fn review(db: &Database, scope: ReviewScope) -> anyhow::Result<ReviewBatch> {
    let transaction = db.conn().unchecked_transaction()?;
    let batch = review_snapshot(db, scope)?;
    transaction.commit()?;
    Ok(batch)
}

/// Caller owns the SQLite snapshot (IMMEDIATE during confirmation).
pub(crate) fn review_snapshot(db: &Database, scope: ReviewScope) -> anyhow::Result<ReviewBatch> {
    let ops = db.list_pending_ops()?;
    let mut context = ops
        .iter()
        .map(|op| review_item(db, op))
        .collect::<rusqlite::Result<Vec<_>>>()?;
    context.sort_by_key(|item| item.row_id);
    let removals = ops
        .iter()
        .filter(|op| op.action == crate::db::users::QueueAction::Remove)
        .map(|op| op.id)
        .collect();
    let automatic: BTreeSet<_> = db
        .select_pending_ops(ops.clone(), ReviewPolicy::CliAutomatic, &removals)?
        .into_iter()
        .map(|op| op.id)
        .collect();
    for item in &mut context {
        item.automatic_selected = automatic.contains(&item.row_id);
    }
    let excluded = context
        .iter()
        .filter(|item| item.blocked_reason.is_some())
        .map(|item| item.row_id)
        .collect();
    let selected = db.select_pending_ops(ops, scope.policy(), &excluded)?;
    let order: BTreeMap<_, _> = selected
        .iter()
        .enumerate()
        .map(|(index, op)| (op.id, index))
        .collect();
    let mut items: Vec<_> = context
        .iter()
        .filter(|item| item.policy == scope.policy())
        .cloned()
        .collect();
    for item in &mut items {
        if item.blocked_reason.is_none() && !order.contains_key(&item.row_id) {
            item.blocked_reason =
                Some("Prerequisite unavailable, protected in another scope, or cyclic".into());
        }
    }
    items.sort_by_key(|item| {
        (
            order.get(&item.row_id).copied().unwrap_or(usize::MAX),
            item.row_id,
        )
    });
    let canonical = serde_json::to_vec(&("quma-queue-review-v1", scope, &context, &items))?;
    let digest = format!("{:x}", Sha256::digest(canonical));
    Ok(ReviewBatch {
        scope,
        digest,
        items,
    })
}

pub(crate) fn review_item(db: &Database, op: &PendingOperation) -> rusqlite::Result<ReviewItem> {
    let parsed = op
        .metadata
        .as_deref()
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(raw).ok());
    let installed = if op.item_type == "addon" {
        op.forge_addon_id
            .map(|id| db.get_addon_by_forge_id(id))
            .transpose()?
            .flatten()
            .map(|addon| InstalledState {
                local_id: addon.id,
                forge_id: Some(addon.forge_addon_id),
                forge_version_id: Some(addon.forge_version_id),
                version: addon.version,
                disabled: addon.disabled,
                source: "forge".into(),
                source_url: None,
                guid: None,
                group_id: None,
                parent_mod_id: Some(addon.parent_mod_id),
                mod_version_constraint: addon.mod_version_constraint,
            })
    } else {
        op.forge_mod_id
            .map(|id| installed_mod(db, id))
            .transpose()?
            .flatten()
    };
    let artifact = op
        .artifact_sha256
        .as_ref()
        .zip(op.artifact_size)
        .zip(op.archive_path.as_ref())
        .map(|((sha256, size), path)| ArtifactIdentity {
            sha256: sha256.clone(),
            size,
            path: path.clone(),
        });
    let known = match op.item_type.as_str() {
        "mod" => op.forge_mod_id.is_some(),
        "addon" => op.forge_addon_id.is_some(),
        _ => false,
    };
    let mut item = ReviewItem {
        row_id: op.id,
        subject_key: op.subject_key.clone(),
        name: op.mod_name.clone(),
        action: op.action.as_str().into(),
        item_type: op.item_type.clone(),
        source: op.source.clone(),
        source_url: op.source_url.clone(),
        origin: op.origin.clone(),
        policy: op.review_policy,
        forge_mod_id: op.forge_mod_id,
        forge_addon_id: op.forge_addon_id,
        installed,
        installed_identity_known: known,
        target_version_id: op.forge_version_id,
        target_version: super::extract_version_from_metadata(op.metadata.as_deref()),
        artifact,
        prerequisites: parsed
            .as_ref()
            .and_then(|m| m.get("dependencies"))
            .and_then(|value| serde_json::from_value::<Vec<Prerequisite>>(value.clone()).ok())
            .map(|mut deps| {
                deps.sort();
                deps.dedup();
                deps
            }),
        affected_subjects: (op.action != crate::db::users::QueueAction::Remove)
            .then(|| vec![op.subject_key.clone()]),
        metadata: parsed
            .as_ref()
            .map(canonical_metadata)
            .unwrap_or_else(|| op.metadata.clone().unwrap_or_default()),
        related_installed: related_installed(db, parsed.as_ref())?,
        blocked_reason: None,
        automatic_selected: false,
        last_claim: db.last_queue_claim(op.id)?,
        request_ids: db.linked_request_ids(op.id)?,
        reject_request_id: None,
    };
    let recipients_match = item.request_ids.is_empty()
        || db.linked_requests_match_target(
            op.id,
            item.forge_mod_id,
            item.target_version_id,
            item.target_version.as_deref(),
        )?;
    if recipients_match && item.request_ids.len() == 1 {
        item.reject_request_id = item.request_ids.first().copied();
    }
    item.blocked_reason = if db.queue_row_claimed(op.id)? {
        Some("Unresolved execution claim; reconcile before retrying or unstaging".into())
    } else if !recipients_match {
        Some("Linked request target or decision no longer matches; unstage and review".into())
    } else if db.automatic_retry_needs_review(op.id)? {
        Some("Prior automatic dependency evidence is incomplete; retained child outcomes must not be discarded. Unstage and re-stage with complete dependency pins.".into())
    } else {
        blocked_reason(&item, parsed.as_ref()).map(str::to_owned)
    };
    Ok(item)
}

fn blocked_reason(item: &ReviewItem, metadata: Option<&serde_json::Value>) -> Option<&'static str> {
    if item.action == "remove" {
        return Some("Removal effects are unverified; automatic removals deferred and protected cascade unconfirmed");
    }
    if !matches!(item.item_type.as_str(), "mod" | "addon") || item.source != "forge" {
        return Some(
            "Reviewed action unsupported: non-Forge identity is unproven; unstage explicitly",
        );
    }
    if item.item_type == "addon"
        && item
            .prerequisites
            .as_ref()
            .is_some_and(|deps| !deps.is_empty())
    {
        return Some("Add-on dependency relationships cannot yet be committed; unstage explicitly");
    }
    let Some(artifact) = &item.artifact else {
        return Some("Artifact identity unavailable; unstage and re-stage before review");
    };
    let valid_file = std::fs::symlink_metadata(&artifact.path)
        .is_ok_and(|file| file.is_file() && i64::try_from(file.len()).ok() == Some(artifact.size));
    if !valid_file {
        return Some("Captured artifact unavailable or changed; unstage and re-stage");
    }
    if !item.installed_identity_known {
        return Some("Legacy subject identity unresolved; installed state cannot be proven");
    }
    if item.target_version_id.is_none() || item.target_version.as_deref().is_none_or(str::is_empty)
    {
        return Some("Pinned target unavailable; unstage and re-stage");
    }
    if !matches!(item.source.as_str(), "forge" | "url" | "file") {
        return Some("Unknown artifact source");
    }
    if item.prerequisites.is_none() {
        return Some("Dependency set unresolved; legacy metadata is not a confirmed empty graph");
    }
    if item.item_type == "addon"
        && metadata
            .and_then(|m| m.get("parent_forge_mod_id"))
            .and_then(|id| id.as_i64())
            .is_none_or(|id| item.related_installed.get(&id).is_none_or(Option::is_none))
    {
        return Some("Add-on parent identity unavailable");
    }
    let expected_subject = if item.item_type == "addon" {
        format!("addon:forge:{}", item.forge_addon_id.unwrap_or_default())
    } else {
        format!("mod:forge:{}", item.forge_mod_id.unwrap_or_default())
    };
    if item.subject_key != expected_subject
        || !matches!(item.origin.as_str(), "web" | "cli" | "legacy")
    {
        return Some("Unsupported or inconsistent subject identity");
    }
    if item.action == "install" && item.installed.is_some() {
        return Some("Install target already exists; re-stage an update");
    }
    if item.action == "update" && item.installed.is_none() {
        return Some("Update target is not installed");
    }
    None
}

fn installed_mod(db: &Database, forge_id: i64) -> rusqlite::Result<Option<InstalledState>> {
    Ok(db.get_mod_by_forge_id(forge_id)?.map(|m| InstalledState {
        local_id: m.id,
        forge_id: m.forge_mod_id,
        forge_version_id: m.forge_version_id,
        version: m.version,
        disabled: m.disabled,
        source: m.source,
        source_url: m.source_url,
        guid: m.guid,
        group_id: m.group_id,
        parent_mod_id: None,
        mod_version_constraint: None,
    }))
}

fn related_installed(
    db: &Database,
    metadata: Option<&serde_json::Value>,
) -> rusqlite::Result<BTreeMap<i64, Option<InstalledState>>> {
    let mut ids = BTreeSet::new();
    if let Some(metadata) = metadata {
        for key in ["dependencies", "queued_for"] {
            if let Some(array) = metadata.get(key).and_then(|v| v.as_array()) {
                for value in array {
                    if let Some(id) = value
                        .as_i64()
                        .or_else(|| value.get("forge_mod_id").and_then(|v| v.as_i64()))
                    {
                        ids.insert(id);
                    }
                }
            }
        }
        if let Some(id) = metadata.get("parent_forge_mod_id").and_then(|v| v.as_i64()) {
            ids.insert(id);
        }
    }
    ids.into_iter()
        .map(|id| Ok((id, installed_mod(db, id)?)))
        .collect()
}

/// Recursively ordered maps even if serde_json's preserve_order is enabled later.
fn canonical_metadata(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::Object(map) => {
            let ordered: BTreeMap<_, _> = map
                .iter()
                .map(|(key, value)| (key, canonical_metadata(value)))
                .collect();
            format!(
                "{{{}}}",
                ordered
                    .into_iter()
                    .map(|(key, value)| format!(
                        "{}:{value}",
                        serde_json::to_string(key).expect("string serialization")
                    ))
                    .collect::<Vec<_>>()
                    .join(",")
            )
        }
        serde_json::Value::Array(values) => format!(
            "[{}]",
            values
                .iter()
                .map(canonical_metadata)
                .collect::<Vec<_>>()
                .join(",")
        ),
        scalar => scalar.to_string(),
    }
}
