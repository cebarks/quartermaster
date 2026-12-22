use crate::headless::publication::{
    BootFence, MetadataOwner, MetadataState, RetirementWitness, SourceState, Stamp, WriteIntent,
};
use rusqlite::{params, OptionalExtension};
use std::path::Path;

use super::Database;

#[derive(Debug)]
struct PublicationDbError(String);
impl std::fmt::Display for PublicationDbError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}
impl std::error::Error for PublicationDbError {}

fn conflict(message: &str) -> rusqlite::Error {
    rusqlite::Error::ToSqlConversionFailure(Box::new(PublicationDbError(message.into())))
}

#[derive(Debug, Clone)]
pub(crate) struct PublicationIntentRecord {
    pub id: String,
    pub lineage: String,
    pub predecessor_revision: i64,
    pub predecessor_active_id: Option<String>,
    pub predecessor_active_kind: Option<String>,
    pub target_id: String,
    pub target_kind: String,
    pub before_facts: String,
    pub affected_facts: String,
    pub metadata_before: String,
    pub metadata_after: String,
    pub boot_requirement: Option<String>,
    pub stage_path: String,
    pub final_path: String,
    pub stage_identity: String,
    pub receipt_identity: String,
    pub receipt_sha256: String,
    pub final_facts: Option<String>,
    pub retirements: String,
    pub phase: String,
}

fn json_error(error: serde_json::Error) -> rusqlite::Error {
    rusqlite::Error::ToSqlConversionFailure(Box::new(error))
}

fn encode_fence(fence: &Option<BootFence>) -> rusqlite::Result<Option<String>> {
    fence
        .as_ref()
        .map(serde_json::to_string)
        .transpose()
        .map_err(json_error)
}

fn decode_fence(value: Option<String>) -> rusqlite::Result<Option<BootFence>> {
    value
        .map(|value| serde_json::from_str(&value).map_err(json_error))
        .transpose()
}

fn owner_id(conn: &rusqlite::Connection, owner: &MetadataOwner) -> rusqlite::Result<Option<i64>> {
    let id = match owner.kind.as_str() {
        "mod" => {
            if let Some(id) = owner.id {
                conn.query_row(
                    "SELECT id FROM installed_mods WHERE id = ?1",
                    params![id],
                    |row| row.get(0),
                )
                .optional()?
            } else if let Some(forge_id) = owner.forge_id {
                conn.query_row(
                    "SELECT id FROM installed_mods WHERE forge_mod_id = ?1",
                    params![forge_id],
                    |row| row.get(0),
                )
                .optional()?
            } else {
                conn.query_row(
                    "SELECT id FROM installed_mods WHERE name = ?1 AND version = ?2 AND source = ?3",
                    params![owner.name, owner.version, owner.source],
                    |row| row.get(0),
                )
                .optional()?
            }
        }
        "addon" => {
            if let Some(id) = owner.id {
                conn.query_row(
                    "SELECT id FROM installed_addons WHERE id = ?1",
                    params![id],
                    |row| row.get(0),
                )
                .optional()?
            } else {
                conn.query_row(
                    "SELECT id FROM installed_addons WHERE forge_addon_id = ?1",
                    params![owner.forge_id],
                    |row| row.get(0),
                )
                .optional()?
            }
        }
        _ => return Err(conflict("unknown publication metadata owner kind")),
    };
    Ok(id)
}

fn validate_owner_metadata(
    conn: &rusqlite::Connection,
    owner: &MetadataOwner,
) -> rusqlite::Result<()> {
    let Some(id) = owner_id(conn, owner)? else {
        return Err(conflict("publication metadata owner is missing"));
    };
    if owner.id.is_some_and(|expected| expected != id) {
        return Err(conflict("publication metadata owner ID changed"));
    }
    let actual_files: Vec<(String, Option<String>, Option<i64>, String)> = match owner.kind.as_str()
    {
        "mod" => {
            type ModRow = (
                Option<i64>,
                Option<i64>,
                String,
                Option<String>,
                String,
                i64,
                String,
                Option<String>,
                Option<String>,
                Option<i64>,
            );
            let actual: ModRow = conn.query_row(
                "SELECT forge_mod_id, forge_version_id, name, slug, version, disabled, source, source_url, guid, group_id FROM installed_mods WHERE id = ?1",
                params![id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?, row.get(6)?, row.get(7)?, row.get(8)?, row.get(9)?)),
            )?;
            if actual.0 != owner.forge_id
                || actual.1 != owner.forge_version_id
                || actual.2 != owner.name
                || actual.3 != owner.slug
                || actual.4 != owner.version
                || (actual.5 != 0) != owner.disabled
                || actual.6 != owner.source.clone().unwrap_or_default()
                || actual.7 != owner.source_url
                || actual.8 != owner.guid
                || actual.9 != owner.group_id
            {
                return Err(conflict("publication metadata mod row changed"));
            }
            let mut stmt = conn.prepare("SELECT file_path, file_hash, file_size, source FROM installed_files WHERE mod_id = ?1 ORDER BY file_path")?;
            let rows = stmt.query_map(params![id], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        }
        "addon" => {
            type AddonRow = (
                i64,
                i64,
                Option<i64>,
                String,
                Option<String>,
                String,
                Option<String>,
                i64,
            );
            let actual: AddonRow = conn.query_row(
                "SELECT forge_addon_id, parent_mod_id, forge_version_id, name, slug, version, mod_version_constraint, disabled FROM installed_addons WHERE id = ?1",
                params![id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?, row.get(6)?, row.get(7)?)),
            )?;
            let parent_matches = if let Some(parent_id) = owner.parent_mod_id {
                actual.1 == parent_id
            } else if let Some(parent_forge_id) = owner.parent_forge_id {
                conn.query_row(
                    "SELECT forge_mod_id FROM installed_mods WHERE id = ?1",
                    params![actual.1],
                    |row| row.get::<_, Option<i64>>(0),
                )? == Some(parent_forge_id)
            } else {
                false
            };
            if actual.0 != owner.forge_id.unwrap_or_default()
                || !parent_matches
                || actual.2 != owner.forge_version_id
                || actual.3 != owner.name
                || actual.4 != owner.slug
                || actual.5 != owner.version
                || actual.6 != owner.mod_version_constraint
                || (actual.7 != 0) != owner.disabled
            {
                return Err(conflict("publication metadata addon row changed"));
            }
            let mut stmt = conn.prepare("SELECT file_path, file_hash, file_size, source FROM installed_files WHERE addon_id = ?1 ORDER BY file_path")?;
            let rows = stmt.query_map(params![id], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        }
        _ => return Err(conflict("unknown publication metadata owner kind")),
    };
    if actual_files.len() != owner.files.len()
        || actual_files
            .iter()
            .zip(&owner.files)
            .any(|(actual, expected)| {
                actual.0 != expected.path
                    || actual.1 != expected.hash
                    || actual.2 != expected.size
                    || actual.3 != expected.source
            })
    {
        return Err(conflict("publication metadata file claims changed"));
    }
    Ok(())
}

fn canonical_owner_key(owner: &MetadataOwner) -> String {
    match owner.kind.as_str() {
        "addon" => format!("addon:forge:{}", owner.forge_id.unwrap_or_default()),
        "mod" => owner.forge_id.map_or_else(
            || {
                format!(
                    "mod:name:{}:{}:{}",
                    owner.name,
                    owner.version,
                    owner.source.as_deref().unwrap_or_default()
                )
            },
            |forge_id| format!("mod:forge:{forge_id}"),
        ),
        _ => format!("unknown:{}:{:?}", owner.kind, owner.id),
    }
}

fn actual_owner_keys(
    conn: &rusqlite::Connection,
) -> rusqlite::Result<std::collections::BTreeSet<String>> {
    let mut keys = std::collections::BTreeSet::new();
    let mut mods = conn.prepare(
        "SELECT id, forge_mod_id, name, version, source FROM installed_mods ORDER BY id",
    )?;
    for row in mods.query_map([], |row| {
        Ok(MetadataOwner {
            kind: "mod".into(),
            id: Some(row.get(0)?),
            forge_id: row.get(1)?,
            forge_version_id: None,
            parent_mod_id: None,
            parent_forge_id: None,
            name: row.get(2)?,
            slug: None,
            version: row.get(3)?,
            disabled: false,
            source: Some(row.get(4)?),
            source_url: None,
            guid: None,
            group_id: None,
            mod_version_constraint: None,
            files: Vec::new(),
        })
    })? {
        keys.insert(canonical_owner_key(&row?));
    }
    let mut addons = conn.prepare("SELECT id, forge_addon_id FROM installed_addons ORDER BY id")?;
    for row in addons.query_map([], |row| {
        Ok(MetadataOwner {
            kind: "addon".into(),
            id: Some(row.get(0)?),
            forge_id: Some(row.get(1)?),
            forge_version_id: None,
            parent_mod_id: None,
            parent_forge_id: None,
            name: String::new(),
            slug: None,
            version: String::new(),
            disabled: false,
            source: None,
            source_url: None,
            guid: None,
            group_id: None,
            mod_version_constraint: None,
            files: Vec::new(),
        })
    })? {
        keys.insert(canonical_owner_key(&row?));
    }
    Ok(keys)
}

fn validate_metadata_state(
    conn: &rusqlite::Connection,
    state: &MetadataState,
) -> rusqlite::Result<()> {
    match state {
        MetadataState::Unchecked | MetadataState::Unrelated => Ok(()),
        MetadataState::Absent(owner) => {
            if owner_id(conn, owner)?.is_some() {
                Err(conflict("publication metadata owner unexpectedly exists"))
            } else {
                Ok(())
            }
        }
        MetadataState::Present(owner) => validate_owner_metadata(conn, owner),
        MetadataState::Owners(owners) => {
            let mut expected = std::collections::BTreeSet::new();
            for owner in owners {
                validate_owner_metadata(conn, owner)?;
                if !expected.insert(canonical_owner_key(owner)) {
                    return Err(conflict(
                        "publication metadata owner set contains duplicates",
                    ));
                }
            }
            if expected != actual_owner_keys(conn)? {
                return Err(conflict("publication metadata owner set changed"));
            }
            Ok(())
        }
    }
}

impl Database {
    pub(crate) fn publication_work_needed(&self) -> rusqlite::Result<bool> {
        self.conn
            .query_row(
                "SELECT EXISTS(
                    SELECT 1 FROM headless_publication WHERE id = 1
                      AND (active_id IS NOT NULL OR active_kind IS NOT NULL)
                ) OR EXISTS(
                    SELECT 1 FROM headless_publication_intents WHERE phase <> 'sealed'
                )",
                [],
                |row| row.get::<_, i64>(0),
            )
            .map(|value| value != 0)
    }

    pub(crate) fn certification_dirty_reason(&self) -> rusqlite::Result<Option<&'static str>> {
        let state = self.headless_publication()?;
        let unsealed: bool = self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM headless_publication_intents WHERE phase <> 'sealed')",
            [],
            |row| row.get::<_, i64>(0),
        )? != 0;
        let pending: bool =
            self.conn
                .query_row("SELECT EXISTS(SELECT 1 FROM pending_updates)", [], |row| {
                    row.get::<_, i64>(0)
                })?
                != 0;
        if state.active.is_some() || state.active_kind.is_some() {
            return Ok(Some("active publication blocks source certification"));
        }
        if unsealed {
            return Ok(Some(
                "unsealed publication intent blocks source certification",
            ));
        }
        if pending {
            return Ok(Some("pending update blocks source certification"));
        }
        Ok(None)
    }

    pub(crate) fn headless_retirements_since(
        &self,
        lineage: &str,
        after_revision: i64,
        through_revision: i64,
    ) -> rusqlite::Result<Vec<crate::headless::provisioning::inventory::RetirementEvidence>> {
        let mut statement = self.conn.prepare(
            "SELECT lineage, source_path, prior_sha256, sealed_revision, role, reason
             FROM headless_retirements
             WHERE lineage = ?1 AND sealed_revision > ?2 AND sealed_revision <= ?3
             ORDER BY sealed_revision, source_path, prior_sha256, role, reason",
        )?;
        let rows =
            statement.query_map(params![lineage, after_revision, through_revision], |row| {
                Ok(
                    crate::headless::provisioning::inventory::RetirementEvidence {
                        lineage: row.get(0)?,
                        path: row.get(1)?,
                        sha256: row.get(2)?,
                        sealed_revision: row.get(3)?,
                        role: row.get(4)?,
                        reason: row.get(5)?,
                    },
                )
            })?;
        rows.collect()
    }

    pub(crate) fn headless_publication(&self) -> rusqlite::Result<SourceState> {
        let state = self.conn.query_row(
            "SELECT lineage, revision, active_id, active_kind, boot_fence,
                    pending_fika_id, activated_fika_id
             FROM headless_publication WHERE id = 1",
            [],
            |row| {
                let lineage: String = row.get(0)?;
                let revision: i64 = row.get(1)?;
                let active: Option<String> = row.get(2)?;
                let active_kind: Option<String> = row.get(3)?;
                let fence: Option<String> = row.get(4)?;
                Ok(SourceState {
                    stamp: Stamp { lineage, revision },
                    active,
                    active_kind,
                    fence: decode_fence(fence)?,
                    pending_fika_id: row.get(5)?,
                    activated_fika_id: row.get(6)?,
                })
            },
        )?;
        if state.active.is_some() != state.active_kind.is_some() {
            return Err(conflict("orphaned active publication state"));
        }
        if let (Some(active), Some(active_kind)) = (&state.active, &state.active_kind) {
            let exists: bool = self.conn.query_row(
                "SELECT EXISTS(
                    SELECT 1 FROM headless_publication_intents
                    WHERE id = ?1 AND phase = 'active'
                      AND target_id = ?1 AND target_kind = ?2
                )",
                params![active, active_kind],
                |row| row.get::<_, i64>(0),
            )? != 0;
            if !exists {
                return Err(conflict("orphaned active publication state"));
            }
        }
        Ok(state)
    }

    pub(crate) fn begin_publication_intent(
        &self,
        intent: &WriteIntent,
        stage_path: &Path,
        final_path: &Path,
        stage_identity: &str,
        receipt_identity: &str,
        receipt_sha256: &str,
    ) -> rusqlite::Result<()> {
        let current = self.headless_publication()?;
        if let Some(predecessor) = &intent.predecessor {
            if predecessor != &current.stamp {
                return Err(conflict(
                    "publication predecessor does not match current stamp",
                ));
            }
        }
        let dirty: Option<String> = self
            .conn
            .query_row(
                "SELECT id FROM headless_publication_intents WHERE phase <> 'sealed' LIMIT 1",
                [],
                |row| row.get(0),
            )
            .optional()?;
        if dirty.is_some() {
            return Err(conflict(
                "publication already has an unresolved write intent",
            ));
        }
        let fence = match (&current.fence, &intent.boot_requirement) {
            (Some(existing), Some(requested)) if existing != requested => {
                return Err(conflict("publication would replace a pending boot fence"))
            }
            (Some(existing), _) => Some(existing.clone()),
            (None, requested) => requested.clone(),
        };
        let before = serde_json::to_string(&intent.before).map_err(json_error)?;
        let affected = serde_json::to_string(&intent.affected).map_err(json_error)?;
        let metadata_before = serde_json::to_string(&intent.metadata.before).map_err(json_error)?;
        let metadata_after = serde_json::to_string(&intent.metadata.after).map_err(json_error)?;
        validate_metadata_state(&self.conn, &intent.metadata.before)?;
        let boot_requirement = encode_fence(&fence)?;
        let tx = self.conn.unchecked_transaction()?;
        let changed = tx.execute(
            "UPDATE headless_publication
             SET active_id = ?1, active_kind = ?2, boot_fence = COALESCE(boot_fence, ?3)
             WHERE id = 1 AND lineage = ?4 AND revision = ?5
               AND active_id IS ?6 AND active_kind IS ?7",
            params![
                intent.target_id,
                intent.target_kind,
                boot_requirement,
                current.stamp.lineage,
                current.stamp.revision,
                current.active,
                current.active_kind,
            ],
        )?;
        if changed != 1 {
            return Err(conflict(
                "publication predecessor changed while beginning write",
            ));
        }
        tx.execute(
            "INSERT INTO headless_publication_intents
             (id, lineage, predecessor_revision, predecessor_active_id, predecessor_active_kind,
              target_id, target_kind, before_facts, affected_facts, metadata_before, metadata_after,
              boot_requirement, stage_path, final_path, stage_identity, receipt_identity, receipt_sha256,
              retirements, phase)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, 'active')",
            params![
                intent.id,
                current.stamp.lineage,
                current.stamp.revision,
                current.active,
                current.active_kind,
                intent.target_id,
                intent.target_kind,
                before,
                affected,
                metadata_before,
                metadata_after,
                boot_requirement,
                stage_path.to_string_lossy(),
                final_path.to_string_lossy(),
                stage_identity,
                receipt_identity,
                receipt_sha256,
                serde_json::to_string(&intent.retirements).map_err(json_error)?,
            ],
        )?;
        if let Some(pending) = &intent.pending_update {
            let item_type = match pending.item_type.as_str() {
                "mod" if pending.forge_addon_id.is_none() => "mod",
                "addon" if pending.forge_addon_id.is_some() => "addon",
                _ => return Err(conflict("pending update intent has invalid owner type")),
            };
            tx.execute(
                "INSERT INTO pending_updates
                 (mod_db_id, version_id, version_str, new_file_paths, old_file_paths,
                  item_type, forge_addon_id, publication_id)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    pending.owner_id,
                    pending.version_id,
                    pending.version,
                    pending.new_file_paths,
                    pending.old_file_paths,
                    item_type,
                    pending.forge_addon_id,
                    intent.id,
                ],
            )?;
        }
        tx.commit()
    }

    pub(crate) fn validate_publication_metadata(&self, metadata: &str) -> rusqlite::Result<()> {
        let state: MetadataState = serde_json::from_str(metadata).map_err(json_error)?;
        validate_metadata_state(&self.conn, &state)
    }

    pub(crate) fn list_publication_intent_ids(&self) -> rusqlite::Result<Vec<String>> {
        let mut statement = self.conn.prepare(
            "SELECT id FROM headless_publication_intents WHERE phase <> 'sealed' ORDER BY id",
        )?;
        let rows = statement.query_map([], |row| row.get(0))?;
        rows.collect()
    }

    pub(crate) fn publication_intent(
        &self,
        id: &str,
    ) -> rusqlite::Result<Option<PublicationIntentRecord>> {
        self.conn
            .query_row(
                "SELECT id, lineage, predecessor_revision, predecessor_active_id,
                        predecessor_active_kind, target_id, target_kind, before_facts,
                        affected_facts, metadata_before, metadata_after, boot_requirement,
                        stage_path, final_path, stage_identity, receipt_identity, receipt_sha256,
                        final_facts, retirements, phase
                 FROM headless_publication_intents WHERE id = ?1",
                params![id],
                |row| {
                    Ok(PublicationIntentRecord {
                        id: row.get(0)?,
                        lineage: row.get(1)?,
                        predecessor_revision: row.get(2)?,
                        predecessor_active_id: row.get(3)?,
                        predecessor_active_kind: row.get(4)?,
                        target_id: row.get(5)?,
                        target_kind: row.get(6)?,
                        before_facts: row.get(7)?,
                        affected_facts: row.get(8)?,
                        metadata_before: row.get(9)?,
                        metadata_after: row.get(10)?,
                        boot_requirement: row.get(11)?,
                        stage_path: row.get(12)?,
                        final_path: row.get(13)?,
                        stage_identity: row.get(14)?,
                        receipt_identity: row.get(15)?,
                        receipt_sha256: row.get(16)?,
                        final_facts: row.get(17)?,
                        retirements: row.get(18)?,
                        phase: row.get(19)?,
                    })
                },
            )
            .optional()
    }

    pub(crate) fn seal_publication_intent(
        &self,
        expected: &PublicationIntentRecord,
        final_facts: &str,
        retirements_json: &str,
        resolved_metadata: &MetadataState,
    ) -> rusqlite::Result<Stamp> {
        let retirements: Vec<RetirementWitness> =
            serde_json::from_str(retirements_json).map_err(json_error)?;
        let tx = self.conn.unchecked_transaction()?;
        let intent = tx.query_row(
            "SELECT lineage, predecessor_revision, target_id, target_kind, phase,
                    metadata_before, metadata_after
             FROM headless_publication_intents WHERE id = ?1",
            params![expected.id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, String>(5)?,
                    row.get::<_, String>(6)?,
                ))
            },
        )?;
        if intent.0 != expected.lineage
            || intent.1 != expected.predecessor_revision
            || intent.2 != expected.target_id
            || intent.3 != expected.target_kind
            || intent.4 != expected.phase
            || intent.5 != expected.metadata_before
            || intent.6 != expected.metadata_after
            || intent.4 != "active"
        {
            return Err(conflict(
                "publication intent changed after evidence validation",
            ));
        }
        validate_metadata_state(&tx, resolved_metadata)?;
        if matches!(resolved_metadata, MetadataState::Unchecked) {
            let current_revision: i64 = tx.query_row(
                "SELECT revision FROM headless_publication WHERE id = 1",
                [],
                |row| row.get(0),
            )?;
            if current_revision != intent.1 {
                return Err(conflict(
                    "publication metadata evidence is required for a changed source revision",
                ));
            }
        }
        let changed = tx.execute(
            "UPDATE headless_publication
             SET revision = revision + 1, active_id = NULL, active_kind = NULL
             WHERE id = 1 AND lineage = ?1 AND revision >= ?2
               AND active_id = ?3 AND active_kind = ?4",
            params![intent.0, intent.1, intent.2, intent.3],
        )?;
        if changed != 1 {
            return Err(conflict("publication active intent is stale"));
        }
        let state: (String, i64) = tx.query_row(
            "SELECT lineage, revision FROM headless_publication WHERE id = 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        let stored = tx.execute(
            "UPDATE headless_publication_intents
             SET final_facts = ?1, phase = 'sealed'
             WHERE id = ?2 AND lineage = ?3 AND predecessor_revision = ?4
               AND predecessor_active_id IS ?5 AND predecessor_active_kind IS ?6
               AND target_id = ?7 AND target_kind = ?8 AND before_facts = ?9
               AND affected_facts = ?10 AND metadata_before = ?11 AND metadata_after = ?12
               AND boot_requirement IS ?13 AND stage_path = ?14 AND final_path = ?15
               AND stage_identity = ?16 AND receipt_identity = ?17 AND receipt_sha256 = ?18
               AND retirements = ?19 AND phase = 'active' AND final_facts IS ?20",
            params![
                final_facts,
                expected.id,
                expected.lineage,
                expected.predecessor_revision,
                expected.predecessor_active_id,
                expected.predecessor_active_kind,
                expected.target_id,
                expected.target_kind,
                expected.before_facts,
                expected.affected_facts,
                expected.metadata_before,
                expected.metadata_after,
                expected.boot_requirement,
                expected.stage_path,
                expected.final_path,
                expected.stage_identity,
                expected.receipt_identity,
                expected.receipt_sha256,
                expected.retirements,
                expected.final_facts,
            ],
        )?;
        if stored != 1 {
            return Err(conflict(
                "publication receipt or authority changed before sealing",
            ));
        }
        for witness in retirements {
            tx.execute(
                "INSERT OR IGNORE INTO headless_retirements
                 (lineage, source_path, prior_sha256, sealed_revision, role, reason)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    state.0,
                    witness.source_path,
                    witness.prior_sha256,
                    state.1,
                    witness.role,
                    witness.reason,
                ],
            )?;
        }
        tx.commit()?;
        Ok(Stamp {
            lineage: state.0,
            revision: state.1,
        })
    }

    pub(crate) fn register_pending_fika(
        &self,
        expected: &Stamp,
        expected_pending: Option<&str>,
        write_id: &str,
    ) -> rusqlite::Result<bool> {
        let changed = self.conn.execute(
            "UPDATE headless_publication SET pending_fika_id = ?1
             WHERE id = 1 AND lineage = ?2 AND revision = ?3
               AND pending_fika_id IS ?4 AND active_id IS NULL AND active_kind IS NULL",
            params![
                write_id,
                expected.lineage,
                expected.revision,
                expected_pending
            ],
        )?;
        Ok(changed == 1)
    }

    pub(crate) fn seal_fika_activation(
        &self,
        expected: &Stamp,
        write_id: &str,
    ) -> rusqlite::Result<Option<Stamp>> {
        let tx = self.conn.unchecked_transaction()?;
        let current = tx.query_row(
            "SELECT lineage, revision, pending_fika_id, activated_fika_id,
                    active_id, active_kind, boot_fence
             FROM headless_publication WHERE id = 1",
            [],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, Option<String>>(4)?,
                    row.get::<_, Option<String>>(5)?,
                    row.get::<_, Option<String>>(6)?,
                ))
            },
        )?;
        if current.0 != expected.lineage || current.1 != expected.revision {
            return Err(conflict("Fika activation source stamp changed"));
        }
        if current.2.is_none() && current.3.as_deref() == Some(write_id) {
            tx.commit()?;
            return Ok(None);
        }
        if current.2.as_deref() != Some(write_id) || current.4.is_some() || current.5.is_some() {
            return Err(conflict(
                "Fika activation no longer owns the pending candidate",
            ));
        }
        let stopped = serde_json::to_string(&BootFence::Stopped).map_err(json_error)?;
        let changed = tx.execute(
            "UPDATE headless_publication
             SET revision = revision + 1, activated_fika_id = ?1,
                 pending_fika_id = NULL, boot_fence = COALESCE(boot_fence, ?2)
             WHERE id = 1 AND lineage = ?3 AND revision = ?4
               AND pending_fika_id = ?1 AND activated_fika_id IS ?5
               AND active_id IS NULL AND active_kind IS NULL",
            params![
                write_id,
                stopped,
                expected.lineage,
                expected.revision,
                current.3
            ],
        )?;
        if changed != 1 {
            return Err(conflict("Fika activation compare-and-swap failed"));
        }
        let (lineage, revision) = tx.query_row(
            "SELECT lineage, revision FROM headless_publication WHERE id = 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        tx.commit()?;
        Ok(Some(Stamp { lineage, revision }))
    }

    pub(crate) fn clear_boot_fence(
        &self,
        stamp: &Stamp,
        fence: &BootFence,
    ) -> rusqlite::Result<bool> {
        let encoded = serde_json::to_string(fence).map_err(json_error)?;
        let changed = self.conn.execute(
            "UPDATE headless_publication SET boot_fence = NULL
             WHERE id = 1 AND lineage = ?1 AND revision = ?2
               AND active_id IS NULL AND active_kind IS NULL AND boot_fence = ?3",
            params![stamp.lineage, stamp.revision, encoded],
        )?;
        Ok(changed == 1)
    }
}
