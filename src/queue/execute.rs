//! Shared reviewed and lifecycle execution under installation and durable DB ownership.
use super::{
    review::{ReviewItem, ReviewScope},
    verified::{Evidence, VerifiedArchive},
};
use crate::{
    config::Config,
    container::ContainerManager,
    db::{queue_claims::Claim, Database},
    dirs::QumaDirs,
    forge::client::ForgeClient,
    server_transition::{self, PreparedUpdate, TransitionGuard},
};
use anyhow::{bail, Context, Result};
use std::{collections::BTreeSet, sync::Arc};

pub struct ApplyContext<'a> {
    pub config: &'a Config,
    pub dirs: &'a QumaDirs,
    /// Retained for the shared contract; execution never accesses Forge.
    #[allow(dead_code)]
    pub forge: &'a ForgeClient,
    pub container_mgr: Option<&'a ContainerManager>,
    pub svm: Option<&'a Arc<parking_lot::RwLock<Option<crate::svm::SvmManager>>>>,
    pub db: Arc<parking_lot::Mutex<Database>>,
}

pub enum ApplySelection {
    Confirmed { scope: ReviewScope, digest: String },
    AutomaticOnly,
}

#[derive(Debug, Default)]
pub struct ApplyReport {
    pub applied: Vec<ItemOutcome>,
    pub failed: Vec<ItemOutcome>,
    pub blocked: Vec<ItemOutcome>,
    pub uncertain: Vec<ItemOutcome>,
    /// Policy classification, never inferred from operator-controlled display text.
    pub protected_remaining: BTreeSet<i64>,
}

#[derive(Debug)]
pub struct ItemOutcome {
    pub row_id: i64,
    pub reason: String,
}

impl ItemOutcome {
    fn new(item: &ReviewItem, reason: impl Into<String>) -> Self {
        Self {
            row_id: item.row_id,
            reason: format!("{}: {}", item.name, reason.into()),
        }
    }
}

async fn prepare(ctx: &ApplyContext<'_>, guard: Arc<TransitionGuard>) -> Result<PreparedUpdate> {
    // Explicitly prohibit prepare_update's unmanaged HTTP fallback.
    if ctx
        .config
        .server_container
        .as_deref()
        .is_none_or(str::is_empty)
        || ctx.container_mgr.is_none()
    {
        bail!("confirmed execution requires configured managed container and Podman manager");
    }
    server_transition::prepare_update(
        guard,
        ctx.config,
        ctx.dirs,
        ctx.container_mgr,
        ctx.svm.cloned(),
    )
    .await
}

pub async fn apply_selection(
    ctx: &ApplyContext<'_>,
    guard: Arc<TransitionGuard>,
    selection: ApplySelection,
) -> Result<ApplyReport> {
    apply_selection_with_prepared(ctx, guard, selection, None).await
}

/// Notify adapters only after admission, private-byte verification and preparation.
/// The notification cannot change the claimed selection or authorize mutations.
pub async fn apply_selection_with_prepared(
    ctx: &ApplyContext<'_>,
    guard: Arc<TransitionGuard>,
    selection: ApplySelection,
    on_prepared: Option<Box<dyn FnOnce() + Send>>,
) -> Result<ApplyReport> {
    guard.validate(ctx.dirs)?;
    let automatic = matches!(selection, ApplySelection::AutomaticOnly);
    let db = ctx.db.clone();
    let admission_guard = guard.clone();
    let dirs = ctx.dirs.clone();
    let (claims, report) = tokio::task::spawn_blocking(move || {
        let db = db.lock();
        admission_guard.validate(&dirs)?;
        if let Some(reason) = db.certification_dirty_reason()? {
            bail!("queue Apply refused: {reason}; reconcile before retrying");
        }
        match selection {
            ApplySelection::AutomaticOnly => db.claim_automatic(),
            ApplySelection::Confirmed { scope, digest } => {
                let (batch, claims) = db.claim_review(scope, &digest)?;
                let mut report = ApplyReport::default();
                for item in &batch.items {
                    if let Some(reason) = &item.blocked_reason {
                        report.blocked.push(ItemOutcome::new(item, reason.clone()));
                    }
                }
                Ok((claims, report))
            }
        }
    })
    .await??;
    let mut report = report;
    let removals = if automatic {
        ctx.db
            .lock()
            .list_pending_ops()?
            .into_iter()
            .filter(|op| {
                op.review_policy == crate::db::queue_review::ReviewPolicy::CliAutomatic
                    && op.action == crate::db::users::QueueAction::Remove
            })
            .collect::<Vec<_>>()
    } else {
        Vec::new()
    };
    // Empty automatic use must not inspect/stop/unmount a running installation.
    if automatic && claims.is_empty() && removals.is_empty() {
        return Ok(report);
    }
    // Verify every archive into a private snapshot BEFORE any managed overlay or live write.
    let dirs = ctx.dirs.clone();
    let (claims, snapshots) = tokio::task::spawn_blocking(move || {
        let snapshots = claims
            .iter()
            .map(|c| {
                if matches!(c.item.action.as_str(), "remove" | "enable" | "disable") {
                    Ok(None)
                } else {
                    VerifiedArchive::capture(&dirs, &c.item).map(Some)
                }
            })
            .collect::<Vec<_>>();
        (claims, snapshots)
    })
    .await?;
    if !automatic {
        if let Some(error) = snapshots.iter().find_map(|result| result.as_ref().err()) {
            finish_unstarted(
                ctx,
                &claims,
                "failed",
                &format!("artifact verification failed: {error:#}"),
            )
            .await?;
            report.failed.extend(claims.iter().map(|c| {
                ItemOutcome::new(
                    &c.item,
                    "batch artifact verification failed; no live writes",
                )
            }));
            return Ok(report);
        }
    }
    let mut verified_claims = Vec::new();
    let mut verified_snapshots = Vec::new();
    for (claim, snapshot) in claims.into_iter().zip(snapshots) {
        match snapshot {
            Ok(snapshot) => {
                verified_claims.push(claim);
                verified_snapshots.push(snapshot);
            }
            Err(error) => {
                let reason = format!("artifact verification failed before live writes: {error:#}");
                finish_unstarted(ctx, std::slice::from_ref(&claim), "failed", &reason).await?;
                report.failed.push(ItemOutcome::new(&claim.item, reason));
            }
        }
    }
    let claims = verified_claims;
    let snapshots = verified_snapshots;
    if automatic && claims.is_empty() && removals.is_empty() {
        return Ok(report);
    }
    let preparation = if automatic {
        server_transition::prepare_update(
            guard.clone(),
            ctx.config,
            ctx.dirs,
            ctx.container_mgr,
            ctx.svm.cloned(),
        )
        .await
    } else {
        prepare(ctx, guard.clone()).await
    };
    let prepared = match preparation {
        Ok(prepared) => prepared,
        Err(error) => {
            finish_unstarted(
                ctx,
                &claims,
                "failed",
                "managed-stop preparation failed; no live writes",
            )
            .await?;
            return Err(error);
        }
    };
    if !claims.is_empty() || !removals.is_empty() {
        if let Some(notify) = on_prepared {
            notify();
        }
    }
    let db = ctx.db.clone();
    let dirs = ctx.dirs.clone();
    let config = ctx.config.clone();
    tokio::task::spawn_blocking(move || {
        let mut report = execute_claims(&db, &dirs, &config, &prepared, claims, snapshots, report)?;
        if automatic {
            for op in removals {
                if let Some(reason) = db.lock().unresolved_removal_reason(op.id)? {
                    report.uncertain.push(ItemOutcome {
                        row_id: op.id,
                        reason: format!("{}: {reason}", op.mod_name),
                    });
                    continue;
                }
                let result = {
                    let _svm = prepared.svm().map(|svm| svm.write());
                    let db = db.lock();
                    super::removal::apply_automatic(
                        &prepared,
                        &db,
                        &dirs,
                        &config,
                        guard.clone(),
                        &op,
                    )
                };
                let outcome = ItemOutcome {
                    row_id: op.id,
                    reason: match &result {
                        Ok(()) => format!("{}: removal committed", op.mod_name),
                        Err(error) => format!("{}: {error:#}", op.mod_name),
                    },
                };
                let unresolved = if result.is_err() {
                    db.lock().unresolved_removal_reason(op.id)?
                } else {
                    None
                };
                if result.is_ok() {
                    report.applied.push(outcome);
                } else if let Some(reason) = unresolved {
                    report.uncertain.push(ItemOutcome {
                        row_id: op.id,
                        reason: format!("{}: {reason}", op.mod_name),
                    });
                } else {
                    db.lock().record_blocked_removal(op.id, &outcome.reason)?;
                    report.blocked.push(outcome);
                }
            }
        }
        Ok(report)
    })
    .await?
}

async fn finish_unstarted(
    ctx: &ApplyContext<'_>,
    claims: &[Claim],
    status: &str,
    reason: &str,
) -> Result<()> {
    let db = ctx.db.clone();
    let ids: Vec<_> = claims.iter().map(|c| (c.attempt, c.item.row_id)).collect();
    let status = status.to_owned();
    let reason = reason.to_owned();
    tokio::task::spawn_blocking(move || {
        let db=db.lock(); let tx=db.begin_transaction()?;
        for (attempt,row) in ids {
            db.conn().execute("UPDATE queue_claims SET status=?3,reason=?4 WHERE attempt_id=?1 AND row_id=?2 AND status='claimed'",rusqlite::params![attempt,row,status,reason])?;
        }
        tx.commit()?; Ok::<_,anyhow::Error>(())
    }).await?
}

fn execute_claims(
    db: &Arc<parking_lot::Mutex<Database>>,
    dirs: &QumaDirs,
    config: &Config,
    prepared: &PreparedUpdate,
    claims: Vec<Claim>,
    snapshots: Vec<Option<VerifiedArchive>>,
    mut report: ApplyReport,
) -> Result<ApplyReport> {
    let mut applied = BTreeSet::new();
    for (claim, snapshot) in claims.into_iter().zip(snapshots) {
        tracing::info!(row_id = claim.item.row_id, mod_name = %claim.item.name, action = %claim.item.action, "applying claimed queue operation");
        if !claim.required_rows.iter().all(|id| applied.contains(id)) {
            db.lock()
                .set_queue_claim(&claim, "blocked", "prerequisite did not complete", None)?;
            report.blocked.push(ItemOutcome::new(
                &claim.item,
                "prerequisite did not complete",
            ));
            continue;
        }
        let Some(snapshot) = snapshot else {
            let result = {
                let _svm = prepared.svm().map(|svm| svm.write());
                let db = db.lock();
                super::lifecycle::execute(&db, dirs, config, prepared, &claim)
            };
            match result {
                Ok(()) => {
                    applied.insert(claim.item.row_id);
                    report.applied.push(ItemOutcome::new(
                        &claim.item,
                        "confirmed installed-state operation completed",
                    ));
                }
                Err(error) => {
                    let outcome = ItemOutcome::new(&claim.item, error.to_string());
                    if db.lock().queue_row_claimed(claim.item.row_id)? {
                        report.uncertain.push(outcome);
                    } else {
                        report.failed.push(outcome);
                    }
                }
            }
            continue;
        };
        let evidence_result = {
            let db = db.lock();
            snapshot.evidence(dirs, &db, &claim.item)
        };
        let mut evidence = match evidence_result {
            Ok(evidence) => evidence,
            Err(error) => {
                db.lock().set_queue_claim(
                    &claim,
                    "failed",
                    &format!("preflight failed: {error:#}"),
                    None,
                )?;
                report.failed.push(ItemOutcome::new(
                    &claim.item,
                    format!("preflight failed: {error:#}"),
                ));
                continue;
            }
        };
        db.lock().set_queue_claim(
            &claim,
            "started",
            "filesystem operation intended",
            Some(&serde_json::to_string(&evidence)?),
        )?;
        // All errors after intention are uncertain: primitives can partially write before failing.
        let result = (|| {
            prepared.validate(dirs)?;
            let _svm = prepared.svm().map(|svm| svm.write());
            let db = db.lock();
            let installed_id = mutate(&db, dirs, config, prepared, &claim.item, &snapshot)?;
            evidence.installed_id = Some(installed_id);
            db.set_queue_claim(
                &claim,
                "started",
                "installed identity recorded; completion pending",
                Some(&serde_json::to_string(&evidence)?),
            )?;
            evidence.prove(&db, dirs, &claim.item)?;
            db.finalize_queue_claim(&claim)
        })();
        match result {
            Ok(()) => {
                applied.insert(claim.item.row_id);
                report.applied.push(ItemOutcome::new(
                    &claim.item,
                    "installed target and frozen edges committed",
                ));
            }
            Err(error) => {
                let reason = format!("completion uncertain; reconcile before retrying: {error:#}");
                db.lock()
                    .set_queue_claim(&claim, "uncertain", &reason, None)?;
                report.uncertain.push(ItemOutcome::new(&claim.item, reason));
            }
        }
        // Never unlink mutable producer paths. Private snapshots are owned by TempDir;
        // staged originals remain until immutable admission/cleanup ownership lands.
    }
    Ok(report)
}

fn mutate(
    db: &Database,
    dirs: &QumaDirs,
    config: &Config,
    prepared: &PreparedUpdate,
    item: &ReviewItem,
    snapshot: &VerifiedArchive,
) -> Result<i64> {
    item.validate_required_mods(db)?;
    if item.item_type == "addon" {
        return mutate_addon(db, dirs, config, prepared, item, snapshot);
    }
    let source =
        crate::ops::ModSource::parse(&item.source).context("unsupported claimed source")?;
    match item.action.as_str() {
        "install" => {
            if item
                .forge_mod_id
                .map(|id| db.get_mod_by_forge_id(id))
                .transpose()?
                .flatten()
                .is_some()
            {
                bail!("install subject appeared after claim");
            }
            crate::ops::install_reviewed_mod(
                prepared,
                &crate::ops::InstallRequest {
                    db,
                    dirs,
                    config,
                    forge_mod_id: item.forge_mod_id,
                    version_id: item.target_version_id,
                    name: &item.name,
                    slug: None,
                    version: item.target_version.as_deref().unwrap_or("unknown"),
                    archive_path: &snapshot.path,
                    source,
                    source_url: item.source_url.as_deref(),
                    guid: None,
                },
            )
        }
        "update" => {
            let old = item
                .installed
                .as_ref()
                .context("missing installed identity")?;
            if old.forge_id != item.forge_mod_id
                || super::review::installed_local(db, old.local_id)?.as_ref() != Some(old)
            {
                bail!("update subject changed after claim");
            }
            // The started claim owns this exact subject; the direct API would
            // correctly refuse a caller without that queue authority.
            crate::ops::update_reviewed_mod(
                prepared,
                db,
                dirs,
                config,
                old.local_id,
                item.target_version_id,
                item.target_version.as_deref().context("missing target")?,
                &snapshot.path,
                (item.source == "url")
                    .then_some(item.source_url.as_deref())
                    .flatten(),
            )?;
            Ok(old.local_id)
        }
        _ => bail!("unsupported claimed action"),
    }
}

pub(crate) fn automatic_blocker(item: &ReviewItem) -> Option<String> {
    let reason = if item.artifact.is_none() {
        "Captured artifact unavailable; unstage and re-stage"
    } else if !matches!(item.action.as_str(), "install" | "update")
        || !matches!(item.source.as_str(), "forge" | "url" | "file")
    {
        "Unsupported automatic operation"
    } else if item.source == "forge"
        && (item.target_version_id.is_none()
            || item.target_version.as_deref().is_none_or(str::is_empty))
    {
        "Pinned Forge target unavailable"
    } else if item.item_type == "addon"
        && (item.forge_addon_id.is_none() || item.source != "forge" || item.addon_parent().is_err())
    {
        "Add-on parent or Forge identity unavailable"
    } else if item.item_type == "mod" && item.source == "forge" && item.forge_mod_id.is_none() {
        "Forge mod identity unavailable"
    } else if item.source != "forge"
        && (item.item_type != "mod" || item.action != "install" || item.forge_mod_id.is_some())
    {
        "Only captured new local/URL installs have a provable automatic identity"
    } else if item.action == "update" && item.installed.is_none() {
        "Update target is not installed"
    } else if item.action == "install" && item.installed.is_some() {
        "Install target already exists; unstage or re-stage an update"
    } else if !matches!(item.item_type.as_str(), "mod" | "addon") {
        "Unknown item type"
    } else {
        return None;
    };
    Some(reason.into())
}

fn mutate_addon(
    db: &Database,
    dirs: &QumaDirs,
    config: &Config,
    prepared: &PreparedUpdate,
    item: &ReviewItem,
    snapshot: &VerifiedArchive,
) -> Result<i64> {
    let parent = item.addon_parent()?;
    if super::review::installed_local(db, parent.local_id)?.as_ref() != Some(parent) {
        bail!("addon parent changed after claim");
    }
    let metadata: serde_json::Value = serde_json::from_str(&item.metadata)?;
    if item.prerequisites.is_some() {
        super::review::validate_addon_prerequisites(db, &metadata)?;
    }
    match item.action.as_str() {
        "install" => {
            if db
                .get_addon_by_forge_id(item.forge_addon_id.context("missing addon id")?)?
                .is_some()
            {
                bail!("addon appeared after claim");
            }
            crate::ops::install_reviewed_addon(
                prepared,
                &crate::ops::InstallAddonRequest {
                    db,
                    dirs,
                    config,
                    forge_addon_id: item.forge_addon_id,
                    parent_mod_id: parent.local_id,
                    version_id: item.target_version_id,
                    name: &item.name,
                    slug: None,
                    version: item.target_version.as_deref().context("missing target")?,
                    mod_version_constraint: metadata
                        .get("mod_version_constraint")
                        .and_then(|v| v.as_str()),
                    archive_path: &snapshot.path,
                    source: crate::ops::ModSource::Forge,
                    source_url: item.source_url.as_deref(),
                },
            )
        }
        "update" => {
            let old = item.installed.as_ref().context("missing installed addon")?;
            let current = super::review::installed_addon(
                db,
                item.forge_addon_id.context("missing addon id")?,
            )?;
            if current.as_ref() != Some(old) || old.parent_mod_id != Some(parent.local_id) {
                bail!("addon changed after claim");
            }
            crate::ops::update_reviewed_addon(
                prepared,
                db,
                dirs,
                config,
                old.local_id,
                item.target_version_id.context("missing version id")?,
                item.target_version.as_deref().context("missing target")?,
                metadata
                    .get("mod_version_constraint")
                    .and_then(|v| v.as_str()),
                &snapshot.path,
            )?;
            Ok(old.local_id)
        }
        _ => bail!("unsupported addon action"),
    }
}

/// Production recovery entry point. No file reinstall, expiry, or automatic retry.
#[allow(dead_code)] // Public library entry point; startup reuses its already-prepared capability.
pub async fn reconcile_claims(
    ctx: &ApplyContext<'_>,
    guard: Arc<TransitionGuard>,
) -> Result<ApplyReport> {
    let prepared = prepare(ctx, guard).await?;
    let db = ctx.db.clone();
    let dirs = ctx.dirs.clone();
    tokio::task::spawn_blocking(move || {
        let _svm = prepared.svm().map(|svm| svm.write());
        let db = db.lock();
        reconcile_prepared(&db, &dirs, &prepared)
    })
    .await?
}

/// Caller already owns the DB/SVM guards. Reuse the verified transition rather
/// than acquiring exclusion recursively during startup/lifecycle repair.
pub(crate) fn reconcile_prepared(
    db: &Database,
    dirs: &QumaDirs,
    prepared: &PreparedUpdate,
) -> Result<ApplyReport> {
    prepared.validate(dirs)?;
    let claims = db.active_queue_claims()?;
    if !claims.is_empty() && !prepared.managed_stop_verified() {
        bail!("reviewed claim recovery requires verified managed stop; ownership retained");
    }
    crate::ops::recover_pending_updates(prepared, db, dirs)?;
    let mut report = ApplyReport::default();
    for claim in claims {
        let result = (|| {
            if claim.status == "claimed" {
                bail!("no persisted filesystem intention; operator reconciliation required");
            }
            for row in &claim.required_rows {
                let done: bool = db.conn().query_row(
                    "SELECT status='applied' FROM queue_claims WHERE attempt_id=?1 AND row_id=?2",
                    rusqlite::params![claim.attempt, row],
                    |r| r.get(0),
                )?;
                if !done {
                    bail!("frozen prerequisite remains unresolved");
                }
            }
            let evidence: Evidence = serde_json::from_str(
                claim
                    .evidence
                    .as_deref()
                    .context("missing frozen file evidence")?,
            )?;
            evidence.prove(db, dirs, &claim.item)?;
            db.finalize_queue_claim(&claim)
        })();
        match result {
            Ok(()) => report.applied.push(ItemOutcome::new(
                &claim.item,
                "reconciled installed target and recorded relationships without reinstall",
            )),
            Err(error) => {
                let reason = format!("recovery uncertain: {error:#}");
                db.set_queue_claim(&claim, "uncertain", &reason, None)?;
                report.uncertain.push(ItemOutcome::new(&claim.item, reason));
            }
        }
    }
    Ok(report)
}
