use crate::headless::publication::{BootFence, SourceState, Stamp, WriteIntent};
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
    pub affected_facts: String,
    pub boot_requirement: Option<String>,
    pub stage_path: String,
    pub final_path: String,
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

impl Database {
    pub(crate) fn publication_work_needed(&self) -> rusqlite::Result<bool> {
        self.conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM headless_publication_intents WHERE phase <> 'sealed')",
                [],
                |row| row.get::<_, i64>(0),
            )
            .map(|value| value != 0)
    }

    pub(crate) fn headless_publication(&self) -> rusqlite::Result<SourceState> {
        self.conn.query_row(
            "SELECT lineage, revision, active_id, boot_fence, pending_fika_id, activated_fika_id
             FROM headless_publication WHERE id = 1",
            [],
            |row| {
                let lineage: String = row.get(0)?;
                let revision: i64 = row.get(1)?;
                let active: Option<String> = row.get(2)?;
                let fence: Option<String> = row.get(3)?;
                Ok(SourceState {
                    stamp: Stamp { lineage, revision },
                    active,
                    fence: decode_fence(fence)?,
                    pending_fika_id: row.get(4)?,
                    activated_fika_id: row.get(5)?,
                })
            },
        )
    }

    pub(crate) fn begin_publication_intent(
        &self,
        intent: &WriteIntent,
        stage_path: &Path,
        final_path: &Path,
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
        let affected = serde_json::to_string(&intent.affected).map_err(json_error)?;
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
                current.active.as_ref().map(|_| "source"),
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
              target_id, target_kind, affected_facts, boot_requirement, stage_path, final_path, phase)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, 'active')",
            params![
                intent.id,
                current.stamp.lineage,
                current.stamp.revision,
                current.active,
                current.active.as_ref().map(|_| "source"),
                intent.target_id,
                intent.target_kind,
                affected,
                boot_requirement,
                stage_path.to_string_lossy(),
                final_path.to_string_lossy(),
            ],
        )?;
        tx.commit()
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
                        predecessor_active_kind, target_id, target_kind, affected_facts,
                        boot_requirement, stage_path, final_path, phase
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
                        affected_facts: row.get(7)?,
                        boot_requirement: row.get(8)?,
                        stage_path: row.get(9)?,
                        final_path: row.get(10)?,
                        phase: row.get(11)?,
                    })
                },
            )
            .optional()
    }

    pub(crate) fn seal_publication_intent(&self, id: &str) -> rusqlite::Result<Stamp> {
        let tx = self.conn.unchecked_transaction()?;
        let intent = tx.query_row(
            "SELECT lineage, predecessor_revision, target_id, target_kind, phase
             FROM headless_publication_intents WHERE id = ?1",
            params![id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                ))
            },
        )?;
        if intent.4 != "active" {
            return Err(conflict("publication intent is not active"));
        }
        let changed = tx.execute(
            "UPDATE headless_publication
             SET revision = revision + 1, active_id = ?1, active_kind = ?2
             WHERE id = 1 AND lineage = ?3 AND revision = ?4 AND active_id = ?1 AND active_kind = ?2",
            params![intent.2, intent.3, intent.0, intent.1],
        )?;
        if changed != 1 {
            return Err(conflict("publication active intent is stale"));
        }
        let state: (String, i64) = tx.query_row(
            "SELECT lineage, revision FROM headless_publication WHERE id = 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        tx.execute(
            "UPDATE headless_publication_intents SET phase = 'sealed' WHERE id = ?1",
            params![id],
        )?;
        tx.execute(
            "DELETE FROM headless_publication_intents WHERE id = ?1 AND phase = 'sealed'",
            params![id],
        )?;
        tx.commit()?;
        Ok(Stamp {
            lineage: state.0,
            revision: state.1,
        })
    }

    pub(crate) fn clear_boot_fence(
        &self,
        stamp: &Stamp,
        fence: &BootFence,
    ) -> rusqlite::Result<bool> {
        let encoded = serde_json::to_string(fence).map_err(json_error)?;
        let changed = self.conn.execute(
            "UPDATE headless_publication SET boot_fence = NULL
             WHERE id = 1 AND lineage = ?1 AND revision = ?2 AND boot_fence = ?3",
            params![stamp.lineage, stamp.revision, encoded],
        )?;
        Ok(changed == 1)
    }
}
