use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::dirs::QumaDirs;

const MAX_CLIENTS: u32 = 16;

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(default)]
pub struct SyncStatus {
    pub state: String,
    pub reason: Option<String>,
    pub generation: Option<String>,
    pub desired_generation: Option<String>,
    pub source_revision: Option<i64>,
    pub applied_revision: Option<i64>,
    pub retry_secs: Option<u64>,
    pub pending_count: Option<u64>,
    pub pending_bytes: Option<u64>,
    pub retained_bytes: Option<u64>,
    pub pin_reasons: Vec<String>,
    pub fika_update_staged: Option<bool>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default)]
struct StatusRecord {
    state: String,
    reason: Option<String>,
    retry_secs: Option<u64>,
}

#[derive(Deserialize)]
struct DesiredRef {
    generation: String,
    certificate: String,
    lineage: String,
    revision: i64,
}

impl SyncStatus {
    /// Read durable worker state and lightweight generation selectors; never hash a tree here.
    pub fn read(dirs: &QumaDirs, index: u32) -> Self {
        if !valid_index(index) {
            return Self::unknown();
        }
        let record = read_record(&record_path(dirs, index));
        let view = super::read_view(dirs, index).ok().flatten();
        let desired = read_desired_ref(dirs);
        let selected = view.as_ref().and_then(|view| view.selected.as_ref());
        let same_selection = selected
            .zip(desired.as_ref())
            .is_some_and(|(selected, desired)| {
                selected.id == desired.generation
                    && selected.certificate == desired.certificate
                    && selected.lineage == desired.lineage
                    && selected.revision == desired.revision
            });
        let (state, reason) = match record.as_ref().map(|r| safe_state(&r.state)) {
            Some("blocked") => (
                "blocked",
                record
                    .as_ref()
                    .and_then(|r| r.reason.as_deref().and_then(safe_reason)),
            ),
            Some("retrying") => (
                "retrying",
                record
                    .as_ref()
                    .and_then(|r| r.reason.as_deref().and_then(safe_reason)),
            ),
            Some("applying") => ("applying", None),
            Some("waiting_for_server") => ("waiting_for_server", None),
            Some("waiting_for_publication") => ("waiting_for_publication", None),
            Some("waiting_for_stop") => (
                "waiting_for_stop",
                record
                    .as_ref()
                    .and_then(|r| r.reason.as_deref().and_then(safe_reason)),
            ),
            Some(_) if view.as_ref().is_some_and(|view| view.bootstrap.is_some()) => {
                ("blocked", Some("bootstrap_incomplete".to_owned()))
            }
            _ if view
                .as_ref()
                .is_some_and(|v| v.pending.is_some() || v.start_id.is_some()) =>
            {
                ("pending", None)
            }
            _ if selected
                .zip(desired.as_ref())
                .is_some_and(|(s, d)| s.lineage != d.lineage) =>
            {
                ("pending", Some("lineage_changed".to_owned()))
            }
            _ if same_selection && selected.is_some_and(|s| !super::tree(dirs, &s.id).is_dir()) => {
                ("blocked", Some("publication_incomplete".to_owned()))
            }
            Some(_) if same_selection => ("current", None),
            Some(_) if desired.is_some() => {
                let reason = selected
                    .zip(desired.as_ref())
                    .and_then(|(selected, desired)| {
                        (selected.lineage != desired.lineage).then(|| "lineage_changed".to_owned())
                    });
                ("pending", reason)
            }
            Some(_) => ("unknown", None),
            None if view.as_ref().is_some_and(|view| view.bootstrap.is_some()) => {
                ("blocked", Some("bootstrap_incomplete".to_owned()))
            }
            None if desired.is_some() && !same_selection => ("pending", None),
            None if same_selection => ("current", None),
            None => ("unknown", None),
        };

        let generation = selected.map(|selection| short_id(&selection.id));
        let desired_generation = desired
            .as_ref()
            .map(|desired| short_id(&desired.generation));
        let source_revision = desired.as_ref().map(|desired| desired.revision);
        let applied_revision = selected
            .zip(desired.as_ref())
            .filter(|(selected, desired)| selected.lineage == desired.lineage)
            .map(|(selected, _)| selected.revision);
        let mut pin_reasons = Vec::new();
        if selected.is_some() {
            pin_reasons.push("selected".to_owned());
        }
        if view.as_ref().is_some_and(|view| view.pending.is_some()) {
            pin_reasons.push("switch_pending".to_owned());
        }
        if view.as_ref().is_some_and(|view| view.start_id.is_some()) {
            pin_reasons.push("start_pending".to_owned());
        }
        if view.as_ref().is_some_and(|view| view.bootstrap.is_some()) {
            pin_reasons.push("bootstrap_incomplete".to_owned());
        }
        Self {
            state: state.to_owned(),
            reason,
            generation,
            desired_generation,
            source_revision,
            applied_revision,
            retry_secs: record.and_then(|r| r.retry_secs),
            pending_count: (state == "pending").then_some(1),
            pending_bytes: None,
            retained_bytes: None,
            pin_reasons,
            fika_update_staged: super::release::update_staged(dirs).ok(),
        }
    }

    fn unknown() -> Self {
        Self {
            state: "unknown".to_owned(),
            ..Self::default()
        }
    }
}

/// Persist a bounded, public-safe worker state without exposing paths or host identities.
/// Remove stale worker state after a lifecycle selection change. Call while holding
/// the client's lifecycle guard so a worker cannot race the new selection.
pub(crate) fn invalidate(dirs: &QumaDirs, index: u32) -> anyhow::Result<()> {
    anyhow::ensure!(valid_index(index), "client index out of range");
    match std::fs::remove_file(record_path(dirs, index)) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

pub fn record(
    dirs: &QumaDirs,
    index: u32,
    state: &str,
    reason: Option<&str>,
    retry_secs: Option<u64>,
) -> anyhow::Result<()> {
    anyhow::ensure!(valid_index(index), "client index out of range");
    let path = record_path(dirs, index);
    let value = StatusRecord {
        state: safe_state(state).to_owned(),
        reason: reason.and_then(safe_reason),
        retry_secs,
    };
    super::write_json(&path, &value)
}

fn record_path(dirs: &QumaDirs, index: u32) -> PathBuf {
    dirs.root
        .join("headless-policy")
        .join(format!("client-{index}"))
        .join("sync-status.json")
}

fn read_record(path: &std::path::Path) -> Option<StatusRecord> {
    super::read_json(path).ok().flatten()
}

fn read_desired_ref(dirs: &QumaDirs) -> Option<DesiredRef> {
    super::read_json(&super::policy(dirs).join("generations/current.json"))
        .ok()
        .flatten()
}

fn short_id(id: &str) -> String {
    if id.len() == 32 && id.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        id[..8].to_ascii_lowercase()
    } else {
        "unknown".to_owned()
    }
}

fn valid_index(index: u32) -> bool {
    (1..=MAX_CLIENTS).contains(&index)
}

fn safe_state(state: &str) -> &'static str {
    match state {
        "waiting_for_publication" => "waiting_for_publication",
        "waiting_for_server" => "waiting_for_server",
        "waiting_for_stop" => "waiting_for_stop",
        "pending" => "pending",
        "applying" => "applying",
        "current" => "current",
        "blocked" => "blocked",
        "retrying" => "retrying",
        _ => "unknown",
    }
}

fn safe_reason(reason: &str) -> Option<String> {
    const SAFE_REASONS: &[&str] = &[
        "lineage_changed",
        "bootstrap_incomplete",
        "publication_incomplete",
        "mount_unproven",
        "storage_pressure",
        "private_shadow",
        "fika_update_staged",
        "server_unavailable",
        "preparation_failed",
    ];
    SAFE_REASONS.contains(&reason).then(|| reason.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn b1_status_missing_record_is_unknown() {
        let temp = tempfile::tempdir().expect("tempdir");
        let status = SyncStatus::read(&QumaDirs::from_root(temp.path().to_path_buf()), 1);
        assert_eq!(status.state, "unknown");
        assert_eq!(status.reason, None);
    }

    #[test]
    fn b1_status_record_round_trips_only_safe_fields() {
        let temp = tempfile::tempdir().expect("tempdir");
        let dirs = QumaDirs::from_root(temp.path().to_path_buf());
        record(
            &dirs,
            2,
            "waiting_for_stop",
            Some("private_shadow"),
            Some(30),
        )
        .expect("record status");
        let status = SyncStatus::read(&dirs, 2);
        assert_eq!(status.state, "waiting_for_stop");
        assert_eq!(status.reason.as_deref(), Some("private_shadow"));
        assert_eq!(status.retry_secs, Some(30));
        assert!(status.generation.is_none());
    }

    #[test]
    fn b1_status_redacts_unknown_state_and_untrusted_reason() {
        let temp = tempfile::tempdir().expect("tempdir");
        let dirs = QumaDirs::from_root(temp.path().to_path_buf());
        record(
            &dirs,
            1,
            "../../etc/passwd",
            Some("/home/operator/token"),
            None,
        )
        .expect("record sanitized status");
        let status = SyncStatus::read(&dirs, 1);
        assert_eq!(status.state, "unknown");
        assert_eq!(status.reason, None);
    }

    #[test]
    fn b1_status_old_json_defaults_sync_fields() {
        let old: SyncStatus = serde_json::from_str(r#"{"state":"current"}"#).unwrap();
        assert_eq!(old.state, "current");
        assert_eq!(old.generation, None);
        assert!(old.pin_reasons.is_empty());
    }

    #[test]
    fn b1_status_public_reason_allowlist_rejects_paths_and_tokens() {
        assert_eq!(
            safe_reason("lineage_changed").as_deref(),
            Some("lineage_changed")
        );
        assert_eq!(safe_reason("/home/operator/token"), None);
        assert_eq!(safe_reason("attempt_12345"), None);
    }

    #[test]
    fn b1_status_foreign_lineage_is_pending_with_no_applied_revision() {
        let temp = tempfile::tempdir().expect("tempdir");
        let dirs = QumaDirs::from_root(temp.path().to_path_buf());
        let mut view = super::super::View::new(1);
        view.selected = Some(super::super::Selection {
            id: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
            certificate: "old-cert".into(),
            lineage: "old-lineage".into(),
            revision: 7,
        });
        super::super::save_view(&dirs, &view).expect("save view");
        let desired = serde_json::json!({
            "version": 1,
            "generation": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            "certificate": "new-cert",
            "lineage": "new-lineage",
            "revision": 7
        });
        super::super::write_json(
            &super::super::policy(&dirs).join("generations/current.json"),
            &desired,
        )
        .expect("save desired selector");
        record(&dirs, 1, "current", None, None).expect("save stale worker result");

        let status = SyncStatus::read(&dirs, 1);
        assert_eq!(status.state, "pending");
        assert_eq!(status.reason.as_deref(), Some("lineage_changed"));
        assert_eq!(status.generation.as_deref(), Some("aaaaaaaa"));
        assert_eq!(status.desired_generation.as_deref(), Some("bbbbbbbb"));
        assert_eq!(status.source_revision, Some(7));
        assert_eq!(status.applied_revision, None);
    }
}
