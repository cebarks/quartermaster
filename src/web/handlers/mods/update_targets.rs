use super::{AppState, Data, InstalledMod};
use crate::forge::models::{FikaCompat, ForgeVersion, UpdateEntry};
use anyhow::{ensure, Context, Result};
use std::collections::BTreeMap;

/// A selection hint, never authority: POST compares it with a server-resolved
/// candidate for the currently eligible installed root before preparation.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(super) struct OfferedTarget {
    pub local_id: i64,
    pub version_id: Option<i64>,
    pub version: String,
    #[serde(default)]
    pub source_url: Option<String>,
}

pub(super) struct Candidate {
    pub target: OfferedTarget,
    pub reason: String,
    pub fika: Option<String>,
    pub download_size: Option<i64>,
}
pub(super) type Candidates = BTreeMap<i64, Result<Option<Candidate>>>;

pub(super) fn eligible(state: &AppState, local: &InstalledMod) -> bool {
    state.config.read().update_disabled_mods || !local.disabled
}

pub(super) async fn offers(state: &Data<AppState>, installed: &[InstalledMod]) -> Candidates {
    collect(state, installed, true).await
}
pub(super) async fn resolve(state: &Data<AppState>, installed: &[InstalledMod]) -> Candidates {
    collect(state, installed, false).await
}
async fn collect(state: &Data<AppState>, installed: &[InstalledMod], cached: bool) -> Candidates {
    let locals: Vec<_> = installed.iter().filter(|m| eligible(state, m)).collect();
    let check_list: Vec<_> = locals
        .iter()
        .filter_map(|m| m.forge_mod_id.map(|id| (id, m.version.clone())))
        .collect();
    let updates = if check_list.is_empty() {
        Ok(Vec::new())
    } else {
        let data = if cached {
            state.update_cache.get()
        } else {
            None
        };
        match data {
            Some(data) => Ok(data.updates),
            None => state
                .forge
                .check_updates(&check_list, &state.spt_info.spt_version)
                .await
                .map(|data| {
                    if cached {
                        state.update_cache.set(data.clone());
                    }
                    data.updates
                }),
        }
    };
    let mut candidates = BTreeMap::new();
    for local in locals {
        let result = if local.forge_mod_id.is_some() {
            match &updates {
                Ok(updates) => forge_candidate(local, updates),
                Err(error) => Err(anyhow::anyhow!("{error:#}")),
            }
        } else {
            github_candidate(state, local).await
        };
        candidates.insert(local.id, result);
    }
    candidates
}

fn forge_candidate(local: &InstalledMod, updates: &[UpdateEntry]) -> Result<Option<Candidate>> {
    let mut matches = updates
        .iter()
        .filter(|u| Some(u.current_version.mod_id) == local.forge_mod_id);
    let Some(first) = matches.next() else {
        return Ok(None);
    };
    ensure!(
        first.current_version.version == local.version,
        "installed version changed; refresh selection"
    );
    ensure!(
        matches.all(|u| u.current_version.version == local.version
            && u.recommended_version.id == first.recommended_version.id
            && u.recommended_version.version == first.recommended_version.version),
        "ambiguous recommendation; refresh selection"
    );
    let recommended = &first.recommended_version;
    if recommended.version == local.version {
        return Ok(None);
    }
    Ok(Some(Candidate {
        target: OfferedTarget {
            local_id: local.id,
            version_id: Some(recommended.id),
            version: recommended.version.clone(),
            source_url: None,
        },
        reason: first.update_reason.clone(),
        fika: recommended.fika_compatibility.as_ref().map(|f| {
            match f {
                FikaCompat::Compatible => "compatible",
                FikaCompat::Incompatible => "incompatible",
                FikaCompat::Unknown => "unknown",
            }
            .to_owned()
        }),
        download_size: recommended.content_length.map(|s| s as i64),
    }))
}
async fn github_candidate(state: &AppState, local: &InstalledMod) -> Result<Option<Candidate>> {
    let Some(reference) = local
        .source_url
        .as_deref()
        .and_then(crate::github::parse_release_url)
    else {
        return Ok(None);
    };
    let release = state.github.resolve_cached(&reference).await?;
    if release.version == crate::github::normalize_version(&local.version) {
        return Ok(None);
    }
    Ok(Some(Candidate {
        target: OfferedTarget {
            local_id: local.id,
            version_id: None,
            version: release.version,
            source_url: Some(release.download_url),
        },
        reason: "newer_release_on_github".into(),
        fika: None,
        download_size: None,
    }))
}

pub(super) async fn forge_version(
    state: &AppState,
    local: &InstalledMod,
    target: &OfferedTarget,
) -> Result<ForgeVersion> {
    ensure!(
        target.local_id == local.id,
        "selected root changed; refresh selection"
    );
    let versions = state
        .forge
        .get_versions(
            local.forge_mod_id.context("missing Forge identity")?,
            Some(&state.spt_info.spt_version),
        )
        .await?;
    versions
        .into_iter()
        .find(|v| Some(v.id) == target.version_id && v.version == target.version)
        .context("offered target is no longer compatible or available; refresh selection")
}

pub(super) async fn direct(
    state: &Data<AppState>,
    local: &InstalledMod,
) -> Result<Option<Candidate>> {
    if let Some(id) = local.forge_mod_id {
        let versions = state
            .forge
            .get_versions(id, Some(&state.spt_info.spt_version))
            .await?;
        let version = versions
            .into_iter()
            .max_by_key(|v| v.id)
            .context("no compatible update available")?;
        if version.version == local.version {
            return Ok(None);
        }
        Ok(Some(Candidate {
            target: OfferedTarget {
                local_id: local.id,
                version_id: Some(version.id),
                version: version.version,
                source_url: None,
            },
            reason: String::new(),
            fika: None,
            download_size: None,
        }))
    } else {
        github_candidate(state, local).await
    }
}

pub(super) async fn stage(
    state: &Data<AppState>,
    local: &InstalledMod,
    candidate: &Candidate,
    username: &str,
) -> Result<(String, super::FlashType, bool)> {
    let allow_disabled = state.config.read().update_disabled_mods;
    let snapshot = crate::queue::review::installed_local(&state.db.lock(), local.id)?
        .context("installed root disappeared; refresh selection")?;
    ensure!(
        (allow_disabled || !snapshot.disabled)
            && snapshot.disabled == local.disabled
            && snapshot.forge_id == local.forge_mod_id
            && snapshot.forge_version_id == local.forge_version_id
            && snapshot.version == local.version
            && snapshot.source == local.source
            && snapshot.source_url == local.source_url,
        "installed root or eligibility changed; refresh selection"
    );
    if let Some(forge_id) = local.forge_mod_id {
        let metadata = serde_json::json!({"installed_target":snapshot}).to_string();
        let version = forge_version(state, local, &candidate.target).await?;
        let req = crate::queue::StageRequest {
            forge_mod_id: forge_id,
            version_id: version.id,
            mod_name: &local.name,
            slug: local.slug.as_deref(),
            queued_by: Some(username),
            metadata: Some(&metadata),
        };
        let result = crate::queue::stage_update_target(
            &state.forge,
            &state.db,
            &state.dirs,
            &req,
            Some(&version),
        )
        .await?;
        let pending = result.target_state == crate::queue::stage::TargetState::AwaitingInstallation;
        let (message, kind) =
            super::staged_mod_feedback(&local.name, super::QueueAction::Update, Ok(result));
        Ok((message, kind, pending))
    } else {
        let receipt = crate::queue::sources::stage_url_target(
            &state.forge,
            &state.db,
            &state.dirs,
            &crate::queue::UrlStageRequest {
                url: candidate
                    .target
                    .source_url
                    .as_deref()
                    .context("missing verified download")?,
                name: &local.name,
                version: &candidate.target.version,
                installed_id: Some(local.id),
                queued_by: Some(username),
            },
            Some(&snapshot),
        )
        .await?;
        Ok((
            format!(
                "{}: {} update to {}; awaiting reviewed Apply",
                local.name,
                if receipt.linked {
                    "already staged"
                } else {
                    "staged"
                },
                super::selected_target(&receipt.version, receipt.version_id)
            ),
            super::FlashType::Success,
            !receipt.roots.is_empty(),
        ))
    }
}

pub(super) fn parse_selection(raw: Option<&str>) -> Result<Option<BTreeMap<i64, OfferedTarget>>> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let targets: Vec<OfferedTarget> =
        serde_json::from_str(raw).context("invalid update selection; refresh")?;
    let mut selected = BTreeMap::new();
    for target in targets {
        if let Some(old) = selected.insert(target.local_id, target.clone()) {
            ensure!(
                old == target,
                "conflicting selections for one root; refresh"
            );
        }
    }
    Ok(Some(selected))
}
