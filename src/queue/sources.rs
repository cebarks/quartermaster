//! URL and add-on preparation uses the same leased draft/publication boundary.
use super::{
    stage::{PreparedReuse, StageDraft, StageReceipt, TargetState},
    StagedOp,
};
use crate::{
    db::{
        queue_review::ReviewPolicy,
        users::{InsertPendingOp, QueueAction},
        Database,
    },
    dirs::QumaDirs,
    forge::client::ForgeClient,
};
use anyhow::{bail, Context, Result};
use parking_lot::Mutex;
use std::sync::Arc;

pub(crate) fn project_source(url: &str) -> Result<String> {
    let mut parsed = reqwest::Url::parse(url)?;
    anyhow::ensure!(
        matches!(parsed.scheme(), "http" | "https"),
        "unsupported URL scheme"
    );
    if let Some(release) = crate::github::parse_release_url(url) {
        return Ok(format!(
            "https://github.com/{}/{}",
            release.owner.to_lowercase(),
            release.repo.to_lowercase()
        ));
    }
    parsed.set_fragment(None);
    Ok(parsed.to_string())
}

pub struct UrlStageRequest<'a> {
    pub url: &'a str,
    pub name: &'a str,
    pub version: &'a str,
    pub installed_id: Option<i64>,
    pub queued_by: Option<&'a str>,
}

pub async fn stage_url(
    forge: &ForgeClient,
    db: &Arc<Mutex<Database>>,
    dirs: &QumaDirs,
    req: &UrlStageRequest<'_>,
) -> Result<StageReceipt> {
    stage_url_target(forge, db, dirs, req, None).await
}

/// Keep a provider-selected URL bound to the previously validated installed root.
pub(crate) async fn stage_url_target(
    forge: &ForgeClient,
    db: &Arc<Mutex<Database>>,
    dirs: &QumaDirs,
    req: &UrlStageRequest<'_>,
    expected: Option<&super::review::InstalledState>,
) -> Result<StageReceipt> {
    let project = project_source(req.url)?;
    let mut metadata =
        serde_json::json!({"version":req.version,"dependencies":[],"project_source":project});
    if let Some(id) = req.installed_id {
        let installed = super::review::installed_local(&db.lock(), id)?
            .context("update subject disappeared")?;
        anyhow::ensure!(
            expected.is_none_or(|old| *old == installed),
            "installed update target changed before preparation; refresh selection"
        );
        anyhow::ensure!(
            installed.forge_id.is_none() && installed.source == "url",
            "not a URL update subject"
        );
        // A release asset can move to a CDN. The installed project's identity
        // is distinct from the immutable download URL supplied by its provider.
        metadata["project_source"] = project_source(
            installed
                .source_url
                .as_deref()
                .context("missing installed source")?,
        )?
        .into();
        metadata["local_mod_id"] = id.into();
        metadata["installed_target"] = serde_json::to_value(installed)?;
    }
    stage_other(
        forge,
        db,
        dirs,
        OtherRequest {
            action: if req.installed_id.is_some() {
                QueueAction::Update
            } else {
                QueueAction::Install
            },
            addon_id: None,
            version_id: None,
            name: req.name,
            url: req.url,
            metadata,
            queued_by: req.queued_by,
            mod_dependencies: vec![],
        },
    )
    .await
}

pub(super) struct OtherRequest<'a> {
    pub action: QueueAction,
    pub addon_id: Option<i64>,
    pub version_id: Option<i64>,
    pub name: &'a str,
    pub url: &'a str,
    pub metadata: serde_json::Value,
    pub queued_by: Option<&'a str>,
    pub mod_dependencies: Vec<crate::forge::models::DependencyNode>,
}

pub(super) async fn stage_other(
    forge: &ForgeClient,
    db: &Arc<Mutex<Database>>,
    dirs: &QumaDirs,
    req: OtherRequest<'_>,
) -> Result<StageReceipt> {
    std::fs::create_dir_all(dirs.queue_dir())?;
    let archive = super::reserve_queue_archive(
        &dirs
            .queue_dir()
            .join(format!("source.{}", super::archive_extension(req.url))),
    )?;
    let mut downloaded = vec![archive.clone()];
    let result = async {
        let (mut ops, reused) = if let Some(id) = req.addon_id {
            let graph = serde_json::from_value(req.metadata["dependency_graph"].clone())?;
            super::prepare_dependencies(
                forge,
                db,
                dirs,
                &req.mod_dependencies,
                &graph,
                super::DependencyOwner::Addon(id),
                &mut downloaded,
            )
            .await?
        } else {
            (vec![], vec![])
        };
        let op = StagedOp {
            action: req.action,
            forge_mod_id: None,
            forge_addon_id: req.addon_id,
            forge_version_id: req.version_id,
            mod_name: req.name.into(),
            metadata: req.metadata.to_string(),
            item_type: if req.addon_id.is_some() {
                "addon"
            } else {
                "mod"
            },
            source: if req.addon_id.is_some() {
                "forge"
            } else {
                "url"
            },
            archive_path: archive.clone(),
            source_url: req.url.into(),
        };
        let subject = crate::db::queue_admission::staged_subject(&pending(&op, req.queued_by))?;
        let existing = {
            let db = db.lock();
            db.pending_for_policy(&subject, op.action, ReviewPolicy::ReviewRequired)?;
            db.list_pending_ops()?
                .into_iter()
                .find(|old| old.subject_key == subject)
        };
        let retained_root = existing.map(PreparedReuse::capture_archive).transpose()?;
        forge.download_file(req.url, &archive).await?;
        ops.push(op);
        let artifacts = ops
            .iter()
            .map(|op| op.archive_path.capture_artifact())
            .collect::<std::io::Result<Vec<_>>>()?;
        let draft = StageDraft {
            ops,
            artifacts,
            reused,
            retained_root,
            queued_by: req.queued_by.map(str::to_owned),
        };
        let _guard = crate::server_transition::acquire(dirs).await?;
        super::stage::commit_staged(&db.lock(), &draft, None)
    }
    .await;
    super::cleanup_prepared(db, &downloaded);
    result
}

fn pending<'a>(op: &'a StagedOp, queued_by: Option<&'a str>) -> InsertPendingOp<'a> {
    InsertPendingOp {
        origin: "web",
        review_policy: ReviewPolicy::ReviewRequired,
        action: op.action,
        forge_mod_id: op.forge_mod_id,
        forge_addon_id: op.forge_addon_id,
        forge_version_id: op.forge_version_id,
        mod_name: &op.mod_name,
        metadata: Some(&op.metadata),
        queued_by,
        item_type: op.item_type,
        archive_path: op.archive_path.to_str(),
        source: op.source,
        source_url: Some(&op.source_url),
    }
}

pub(super) fn commit_other(db: &Database, draft: &StageDraft) -> Result<StageReceipt> {
    anyhow::ensure!(
        !draft.ops.is_empty() && draft.ops.len() == draft.artifacts.len(),
        "invalid source draft"
    );
    let op = draft.ops.last().context("missing source root")?;
    let metadata: serde_json::Value = serde_json::from_str(&op.metadata)?;
    if op.source == "url" {
        let subject = crate::db::queue_admission::staged_subject(&pending(op, None))?;
        for old in db.list_pending_ops()?.into_iter().filter(|old| {
            old.source == "url" && old.mod_name == op.mod_name && old.subject_key != subject
        }) {
            let old_metadata: serde_json::Value =
                serde_json::from_str(old.metadata.as_deref().unwrap_or("{}")).unwrap_or_default();
            let project = old_metadata
                .get("project_source")
                .and_then(|value| value.as_str())
                .map(str::to_owned)
                .or_else(|| {
                    old.source_url
                        .as_deref()
                        .and_then(|url| project_source(url).ok())
                });
            anyhow::ensure!(
                project.as_deref()
                    != metadata
                        .get("project_source")
                        .and_then(|value| value.as_str()),
                "existing URL work has an incompatible or legacy subject; unstage it explicitly"
            );
        }
    }
    let current = if let Some(addon) = op.forge_addon_id {
        let parent_id = metadata["parent_forge_mod_id"]
            .as_i64()
            .context("missing parent")?;
        db.pending_for_policy(
            &format!("mod:forge:{parent_id}"),
            QueueAction::Install,
            ReviewPolicy::ReviewRequired,
        )?;
        anyhow::ensure!(
            !db.list_pending_ops()?
                .iter()
                .any(|p| p.forge_mod_id == Some(parent_id)),
            "parent has pending work"
        );
        let parent = super::review::installed_mod(db, parent_id)?.context("parent disappeared")?;
        anyhow::ensure!(
            Some(&serde_json::to_value(parent)?) == metadata.get("parent_target"),
            "parent changed during preparation"
        );
        super::review::installed_addon(db, addon)?
    } else if let Some(id) = metadata["local_mod_id"].as_i64() {
        super::review::installed_local(db, id)?
    } else {
        crate::ops::ensure_url_install_name_available(db, &op.mod_name)?;
        None
    };
    match op.action {
        QueueAction::Install => anyhow::ensure!(current.is_none(), "target already installed"),
        QueueAction::Update => {
            anyhow::ensure!(current.is_some(), "update subject disappeared");
            anyhow::ensure!(
                metadata.get("installed_target") == Some(&serde_json::to_value(current)?),
                "installed target changed during preparation"
            );
        }
        _ => bail!("unsupported source action"),
    }
    super::stage::validate_prerequisites(db, draft)?;
    super::review::validate_addon_prerequisites(db, &metadata)?;
    let mut inserted = 0;
    for (dep, artifact) in draft.ops[..draft.ops.len() - 1]
        .iter()
        .zip(&draft.artifacts)
    {
        anyhow::ensure!(
            dep.item_type == "mod" && dep.source == "forge" && dep.action == QueueAction::Install,
            "invalid prerequisite operation"
        );
        anyhow::ensure!(
            db.get_mod_by_forge_id(dep.forge_mod_id.context("missing prerequisite id")?)?
                .is_none(),
            "prerequisite installed during preparation"
        );
        db.admit_forge_install_captured(&pending(dep, draft.queued_by.as_deref()), artifact, None)?;
        inserted += 1;
    }
    for reused in &draft.reused {
        reused.validate(db)?;
        db.link_pending_addon_dependency(
            reused.op.forge_mod_id.context("missing reused id")?,
            reused
                .op
                .forge_version_id
                .context("missing reused version")?,
            op.forge_addon_id.context("missing addon owner")?,
        )?;
    }
    let id = db.admit_forge_install_captured(
        &pending(op, draft.queued_by.as_deref()),
        draft.artifacts.last().context("missing root artifact")?,
        draft.retained_root.as_ref(),
    )?;
    Ok(StageReceipt {
        roots: vec![id],
        linked: draft.retained_root.is_some(),
        inserted: inserted + usize::from(draft.retained_root.is_none()),
        target_state: TargetState::AwaitingInstallation,
        version_id: op.forge_version_id,
        version: super::extract_version_from_metadata(Some(&op.metadata))
            .context("missing target version")?,
    })
}
