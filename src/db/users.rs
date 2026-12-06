use rusqlite::{params, OptionalExtension};
use std::fmt;

use super::Database;

#[derive(Debug, Clone)]
pub struct User {
    pub id: i64,
    pub username: String,
    pub spt_profile_id: Option<String>,
    pub password_hash: Option<String>,
    pub role: String,
    pub disabled: bool,
    pub created_at: String,
    pub password_changed_at: Option<String>,
    #[allow(dead_code)] // filtered in SQL, not accessed in Rust
    pub is_headless: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeleteUserResult {
    Deleted,
    NotFound,
    LastAdmin,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeleteInviteResult {
    Deleted,
    NotFound,
    AlreadyUsed,
}

#[derive(Debug, Clone)]
#[allow(dead_code)] // SQL row model
pub struct InviteCode {
    pub id: i64,
    pub code: String,
    pub created_by: Option<i64>,
    pub used_by: Option<i64>,
    pub created_at: String,
    pub used_at: Option<String>,
    pub expires_at: Option<String>,
    pub max_uses: Option<i64>,
    pub use_count: i64,
}

#[derive(Debug, Clone)]
pub struct InviteCodeWithUsers {
    pub invite: InviteCode,
    pub created_by_username: Option<String>,
    pub used_by_username: Option<String>,
}

#[derive(Debug, Clone)]
#[allow(dead_code)] // SQL row model
pub struct ResetToken {
    pub id: i64,
    pub user_id: i64,
    pub token: String,
    pub expires_at: String,
    pub created_at: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueueAction {
    Install,
    Update,
    Remove,
    Enable,
    Disable,
}

impl QueueAction {
    pub fn as_str(&self) -> &'static str {
        match self {
            QueueAction::Install => "install",
            QueueAction::Update => "update",
            QueueAction::Remove => "remove",
            QueueAction::Enable => "enable",
            QueueAction::Disable => "disable",
        }
    }
}

impl TryFrom<String> for QueueAction {
    type Error = String;

    fn try_from(s: String) -> Result<Self, Self::Error> {
        match s.as_str() {
            "install" => Ok(QueueAction::Install),
            "update" => Ok(QueueAction::Update),
            "remove" => Ok(QueueAction::Remove),
            "enable" => Ok(QueueAction::Enable),
            "disable" => Ok(QueueAction::Disable),
            other => Err(format!("unknown queue action: {other}")),
        }
    }
}

impl fmt::Display for QueueAction {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone)]
#[allow(dead_code)] // SQL row model
pub struct PendingOperation {
    pub id: i64,
    pub action: QueueAction,
    pub forge_mod_id: Option<i64>, // NULL for addon ops
    pub forge_version_id: Option<i64>,
    pub mod_name: String, // addon name for addon ops
    pub metadata: Option<String>,
    pub queued_at: String,
    pub queued_by: Option<String>,
    pub item_type: String,           // "mod" or "addon"
    pub forge_addon_id: Option<i64>, // set for addon ops
    pub archive_path: Option<String>,
    pub source: String,
    pub source_url: Option<String>,
    pub origin: String,
    pub review_policy: super::queue_review::ReviewPolicy,
    pub subject_key: String,
    pub artifact_sha256: Option<String>,
    pub artifact_size: Option<i64>,
}

/// Parameters for inserting a pending queue operation.
pub struct InsertPendingOp<'a> {
    pub action: QueueAction,
    pub forge_mod_id: Option<i64>,
    pub forge_version_id: Option<i64>,
    pub mod_name: &'a str,
    pub metadata: Option<&'a str>,
    pub queued_by: Option<&'a str>,
    pub item_type: &'a str, // "mod" or "addon"
    pub forge_addon_id: Option<i64>,
    pub archive_path: Option<&'a str>,
    pub source: &'a str, // "forge", "url", "file"
    pub source_url: Option<&'a str>,
    pub origin: &'a str,
    pub review_policy: super::queue_review::ReviewPolicy,
}

impl Database {
    // ── User CRUD ─────────────────────────────────────────────────────

    pub fn insert_user(
        &self,
        username: &str,
        spt_profile_id: Option<&str>,
        password_hash: Option<&str>,
        role: &str,
        is_headless: bool,
    ) -> rusqlite::Result<i64> {
        self.conn.execute(
            "INSERT INTO users (username, spt_profile_id, password_hash, role, is_headless) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![username, spt_profile_id, password_hash, role, is_headless],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn get_user_by_username(&self, username: &str) -> rusqlite::Result<Option<User>> {
        self.conn
            .query_row(
                "SELECT id, username, spt_profile_id, password_hash, role, disabled, created_at, password_changed_at, is_headless
                 FROM users WHERE username = ?1",
                params![username],
                row_to_user,
            )
            .optional()
    }

    pub fn list_users(&self) -> rusqlite::Result<Vec<User>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, username, spt_profile_id, password_hash, role, disabled, created_at, password_changed_at, is_headless
             FROM users ORDER BY username",
        )?;
        let rows = stmt.query_map([], row_to_user)?;
        rows.collect()
    }

    pub fn has_user_manager(&self) -> rusqlite::Result<bool> {
        Ok(self
            .count_users_with_permission(crate::db::rbac::Permission::UsersManage.as_str(), None)?
            > 0)
    }

    pub fn get_user_by_id(&self, id: i64) -> rusqlite::Result<Option<User>> {
        self.conn
            .query_row(
                "SELECT id, username, spt_profile_id, password_hash, role, disabled, created_at, password_changed_at, is_headless
                 FROM users WHERE id = ?1",
                params![id],
                row_to_user,
            )
            .optional()
    }

    pub fn get_user_by_spt_profile_id(&self, profile_id: &str) -> rusqlite::Result<Option<User>> {
        self.conn
            .query_row(
                "SELECT id, username, spt_profile_id, password_hash, role, disabled, created_at, password_changed_at, is_headless
                 FROM users WHERE spt_profile_id = ?1",
                params![profile_id],
                row_to_user,
            )
            .optional()
    }

    pub fn update_user_role(&self, user_id: i64, new_role: &str) -> rusqlite::Result<usize> {
        // Permission-based last-admin guard: if current user has a role with
        // users.manage, ensure at least one OTHER enabled user also has it.
        let current_has_manage: bool = self.conn.query_row(
            "SELECT COUNT(*) FROM users u
             JOIN roles r ON u.role = r.name
             JOIN role_permissions rp ON r.id = rp.role_id
             WHERE u.id = ?1 AND rp.permission = 'users.manage' AND u.disabled = 0",
            params![user_id],
            |row| Ok(row.get::<_, i64>(0)? > 0),
        )?;

        if current_has_manage {
            // Check the NEW role still has users.manage, OR other users do
            let new_role_has_manage: bool = self.conn.query_row(
                "SELECT COUNT(*) FROM roles r
                 JOIN role_permissions rp ON r.id = rp.role_id
                 WHERE r.name = ?1 AND rp.permission = 'users.manage'",
                params![new_role],
                |row| Ok(row.get::<_, i64>(0)? > 0),
            )?;

            if !new_role_has_manage {
                let others_with_manage =
                    self.count_users_with_permission("users.manage", Some(user_id))?;
                if others_with_manage == 0 {
                    return Ok(0); // Would remove last user with users.manage
                }
            }
        }

        self.conn.execute(
            "UPDATE users SET role = ?1 WHERE id = ?2",
            params![new_role, user_id],
        )
    }

    pub fn set_user_disabled(&self, user_id: i64, disabled: bool) -> rusqlite::Result<usize> {
        if disabled {
            let others = self.count_users_with_permission("users.manage", Some(user_id))?;
            if others == 0 {
                // Check if THIS user has users.manage — if so, can't disable last one
                let has_manage: bool = self.conn.query_row(
                    "SELECT COUNT(*) FROM users u
                     JOIN roles r ON u.role = r.name
                     JOIN role_permissions rp ON r.id = rp.role_id
                     WHERE u.id = ?1 AND rp.permission = 'users.manage' AND u.disabled = 0",
                    params![user_id],
                    |row| Ok(row.get::<_, i64>(0)? > 0),
                )?;
                if has_manage {
                    return Ok(0); // Would disable last user with users.manage
                }
            }
            self.conn.execute(
                "UPDATE users SET disabled = 1 WHERE id = ?1",
                params![user_id],
            )
        } else {
            self.conn.execute(
                "UPDATE users SET disabled = 0 WHERE id = ?1",
                params![user_id],
            )
        }
    }

    pub fn update_user_password(
        &self,
        user_id: i64,
        password_hash: &str,
    ) -> rusqlite::Result<usize> {
        let now = chrono::Utc::now().to_rfc3339();
        self.conn.execute(
            "UPDATE users SET password_hash = ?1, password_changed_at = ?3 WHERE id = ?2",
            params![password_hash, user_id, now],
        )
    }

    pub fn update_user_spt_profile_id(
        &self,
        user_id: i64,
        spt_profile_id: Option<&str>,
    ) -> rusqlite::Result<usize> {
        self.conn.execute(
            "UPDATE users SET spt_profile_id = ?1 WHERE id = ?2",
            params![spt_profile_id, user_id],
        )
    }

    #[cfg(test)]
    pub fn count_admins(&self) -> rusqlite::Result<i64> {
        self.conn.query_row(
            "SELECT COUNT(*) FROM users WHERE role = 'admin' AND disabled = 0",
            [],
            |row| row.get(0),
        )
    }

    pub fn delete_user(&self, user_id: i64) -> rusqlite::Result<DeleteUserResult> {
        let Some(user) = self.get_user_by_id(user_id)? else {
            return Ok(DeleteUserResult::NotFound);
        };

        if !user.disabled {
            let others = self.count_users_with_permission("users.manage", Some(user_id))?;
            let has_manage: bool = self.conn.query_row(
                "SELECT COUNT(*) FROM users u
                 JOIN roles r ON u.role = r.name
                 JOIN role_permissions rp ON r.id = rp.role_id
                 WHERE u.id = ?1 AND rp.permission = 'users.manage' AND u.disabled = 0",
                params![user_id],
                |row| Ok(row.get::<_, i64>(0)? > 0),
            )?;
            if has_manage && others == 0 {
                return Ok(DeleteUserResult::LastAdmin);
            }
        }

        self.conn
            .execute("DELETE FROM users WHERE id = ?1", params![user_id])?;
        Ok(DeleteUserResult::Deleted)
    }

    // ── Invite CRUD ───────────────────────────────────────────────────

    pub fn create_invite(
        &self,
        code: &str,
        created_by: Option<i64>,
        expires_at: Option<&str>,
        max_uses: Option<i64>,
    ) -> rusqlite::Result<i64> {
        self.conn.execute(
            "INSERT INTO invite_codes (code, created_by, expires_at, max_uses) VALUES (?1, ?2, ?3, ?4)",
            params![code, created_by, expires_at, max_uses],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn get_invite(&self, code: &str) -> rusqlite::Result<Option<InviteCode>> {
        self.conn
            .query_row(
                "SELECT id, code, created_by, used_by, created_at, used_at, expires_at, max_uses, use_count
                 FROM invite_codes WHERE code = ?1",
                params![code],
                row_to_invite_code,
            )
            .optional()
    }

    /// Attempt to use an invite code. Returns the number of rows affected (1 if
    /// successful, 0 if the code is exhausted or expired).
    pub fn use_invite(&self, code: &str, user_id: i64) -> rusqlite::Result<usize> {
        self.conn.execute(
            "UPDATE invite_codes SET used_by = ?1, used_at = datetime('now'), use_count = use_count + 1
             WHERE code = ?2
             AND (max_uses IS NULL OR use_count < max_uses)
             AND (expires_at IS NULL OR expires_at > datetime('now'))",
            params![user_id, code],
        )
    }

    pub fn list_invite_codes(&self) -> rusqlite::Result<Vec<InviteCodeWithUsers>> {
        let mut stmt = self.conn.prepare(
            "SELECT ic.id, ic.code, ic.created_by, ic.used_by, ic.created_at, ic.used_at, ic.expires_at,
                    ic.max_uses, ic.use_count,
                    u1.username AS created_by_username,
                    u2.username AS used_by_username
             FROM invite_codes ic
             LEFT JOIN users u1 ON ic.created_by = u1.id
             LEFT JOIN users u2 ON ic.used_by = u2.id
             ORDER BY ic.created_at DESC, ic.id DESC",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(InviteCodeWithUsers {
                invite: InviteCode {
                    id: row.get(0)?,
                    code: row.get(1)?,
                    created_by: row.get(2)?,
                    used_by: row.get(3)?,
                    created_at: row.get(4)?,
                    used_at: row.get(5)?,
                    expires_at: row.get(6)?,
                    max_uses: row.get(7)?,
                    use_count: row.get(8)?,
                },
                created_by_username: row.get(9)?,
                used_by_username: row.get(10)?,
            })
        })?;
        rows.collect()
    }

    pub fn delete_invite(&self, invite_id: i64) -> rusqlite::Result<DeleteInviteResult> {
        // Allow deletion of unused single-use codes (use_count = 0 and max_uses = 1)
        // and any multi-use/unlimited codes regardless of use_count.
        // Block deletion only for fully-consumed single-use codes.
        let affected = self.conn.execute(
            "DELETE FROM invite_codes WHERE id = ?1
             AND NOT (max_uses = 1 AND use_count >= 1)",
            params![invite_id],
        )?;
        if affected > 0 {
            return Ok(DeleteInviteResult::Deleted);
        }
        let exists: bool = self.conn.query_row(
            "SELECT COUNT(*) FROM invite_codes WHERE id = ?1",
            params![invite_id],
            |row| Ok(row.get::<_, i64>(0)? > 0),
        )?;
        if exists {
            Ok(DeleteInviteResult::AlreadyUsed)
        } else {
            Ok(DeleteInviteResult::NotFound)
        }
    }

    // ── Password Reset Token CRUD ────────────────────────────────────

    pub fn create_reset_token(
        &self,
        user_id: i64,
        token: &str,
        expires_at: &str,
    ) -> rusqlite::Result<i64> {
        self.conn.execute(
            "DELETE FROM password_reset_tokens WHERE user_id = ?1",
            params![user_id],
        )?;
        self.conn.execute(
            "INSERT INTO password_reset_tokens (user_id, token, expires_at) VALUES (?1, ?2, ?3)",
            params![user_id, token, expires_at],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn get_reset_token(&self, token: &str) -> rusqlite::Result<Option<ResetToken>> {
        self.conn
            .query_row(
                "SELECT id, user_id, token, expires_at, created_at
                 FROM password_reset_tokens WHERE token = ?1",
                params![token],
                |row| {
                    Ok(ResetToken {
                        id: row.get(0)?,
                        user_id: row.get(1)?,
                        token: row.get(2)?,
                        expires_at: row.get(3)?,
                        created_at: row.get(4)?,
                    })
                },
            )
            .optional()
    }

    pub fn delete_reset_token(&self, token: &str) -> rusqlite::Result<usize> {
        self.conn.execute(
            "DELETE FROM password_reset_tokens WHERE token = ?1",
            params![token],
        )
    }

    // ── Pending Operations CRUD ───────────────────────────────────────

    pub fn insert_pending_op(&self, op: &InsertPendingOp<'_>) -> rusqlite::Result<i64> {
        let artifact = op
            .archive_path
            .map(super::queue_review::capture_artifact)
            .transpose()
            .map_err(|err| rusqlite::Error::ToSqlConversionFailure(Box::new(err)))?;
        self.insert_pending_op_captured(op, artifact.as_ref())
    }

    /// Internal producer path: bytes captured before the short batch transaction,
    /// while the producer's archive lease remains held through commit.
    pub(crate) fn insert_pending_op_captured(
        &self,
        op: &InsertPendingOp<'_>,
        artifact: Option<&super::queue_review::CapturedArtifact>,
    ) -> rusqlite::Result<i64> {
        let subject = super::queue_admission::staged_subject(op)?;
        let tx = self
            .conn
            .is_autocommit()
            .then(|| {
                rusqlite::Transaction::new_unchecked(
                    &self.conn,
                    rusqlite::TransactionBehavior::Immediate,
                )
            })
            .transpose()?;
        let invalid = |error| rusqlite::Error::ToSqlConversionFailure(Box::new(error));
        match (op.archive_path, artifact) {
            (Some(path), Some(captured)) => captured
                .validate_path(std::path::Path::new(path))
                .map_err(invalid)?,
            (None, None) => {}
            _ => {
                return Err(invalid(std::io::Error::other(
                    "archive path and captured evidence disagree",
                )))
            }
        }
        let inserted=match self.conn.execute(
            "INSERT INTO pending_operations (action, forge_mod_id, forge_version_id, mod_name, metadata, queued_by, item_type, forge_addon_id, archive_path, source, source_url, origin, review_policy, artifact_sha256, artifact_size, subject_key)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)",
            params![
                op.action.as_str(),
                op.forge_mod_id,
                op.forge_version_id,
                op.mod_name,
                op.metadata,
                op.queued_by,
                op.item_type,
                op.forge_addon_id,
                op.archive_path,
                op.source,
                op.source_url,
                op.origin,
                op.review_policy.as_str(),
                artifact.map(|captured| &captured.sha256),
                artifact.map(|captured| captured.size),
                subject,
            ],
        ) {
            Ok(_) => Ok(self.conn.last_insert_rowid()),
            Err(rusqlite::Error::SqliteFailure(err, _))
                if err.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_UNIQUE =>
            {
                Err(rusqlite::Error::SqliteFailure(
                    err,
                    Some("Operation already queued".to_string()),
                ))
            }
            Err(e) => Err(e),
        }?;
        if let Some(tx) = tx {
            tx.commit()?;
        }
        Ok(inserted)
    }

    #[allow(dead_code)] // Observational query, not authorization for producer reuse.
    pub fn has_pending_op(&self, forge_mod_id: i64, action: QueueAction) -> rusqlite::Result<bool> {
        let count: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM pending_operations WHERE forge_mod_id = ?1 AND action = ?2 AND item_type = 'mod'",
            params![forge_mod_id, action.as_str()],
            |row| row.get(0),
        )?;
        Ok(count > 0)
    }

    #[allow(dead_code)] // Observational query; writers use pending_for_policy.
    pub fn has_pending_addon_op(
        &self,
        forge_addon_id: i64,
        action: QueueAction,
    ) -> rusqlite::Result<bool> {
        let count: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM pending_operations WHERE forge_addon_id = ?1 AND action = ?2 AND item_type = 'addon'",
            params![forge_addon_id, action.as_str()],
            |row| row.get(0),
        )?;
        Ok(count > 0)
    }

    #[allow(dead_code)] // Observational query; writers use pending_for_policy.
    pub fn has_pending_url_op(&self, url: &str, action: QueueAction) -> rusqlite::Result<bool> {
        let count: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM pending_operations WHERE source_url = ?1 AND action = ?2",
            params![url, action.as_str()],
            |row| row.get(0),
        )?;
        Ok(count > 0)
    }

    pub fn list_pending_ops(&self) -> rusqlite::Result<Vec<PendingOperation>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, action, forge_mod_id, forge_version_id, mod_name, metadata, queued_at, queued_by, item_type, forge_addon_id, archive_path, source, source_url, origin, review_policy, subject_key, artifact_sha256, artifact_size
             FROM pending_operations ORDER BY queued_at, id",
        )?;
        let rows = stmt.query_map([], row_to_pending_op)?;
        rows.collect()
    }

    pub fn delete_pending_op(&self, id: i64) -> rusqlite::Result<usize> {
        self.conn
            .execute("DELETE FROM pending_operations WHERE id = ?1", params![id])
    }

    /// Find pending ops whose metadata `queued_for` array contains the given parent forge_mod_id.
    /// Uses SQLite JSON functions (available since SQLite 3.38, which rusqlite bundles).
    pub fn list_dep_ops_for_parent(
        &self,
        parent_forge_mod_id: i64,
    ) -> rusqlite::Result<Vec<PendingOperation>> {
        let mut stmt = self.conn.prepare(
            "SELECT DISTINCT po.id, po.action, po.forge_mod_id, po.forge_version_id, po.mod_name,
                    po.metadata, po.queued_at, po.queued_by, po.item_type, po.forge_addon_id,
                    po.archive_path, po.source, po.source_url, po.origin, po.review_policy, po.subject_key, po.artifact_sha256, po.artifact_size
             FROM pending_operations po, json_each(po.metadata, '$.queued_for') je
             WHERE je.value = ?1
             ORDER BY po.queued_at",
        )?;
        let rows = stmt.query_map(params![parent_forge_mod_id], row_to_pending_op)?;
        rows.collect()
    }

    /// Update a pending op's metadata JSON in place.
    pub fn update_pending_op_metadata(&self, op_id: i64, metadata: &str) -> rusqlite::Result<()> {
        self.conn.execute(
            "UPDATE pending_operations SET metadata = ?1 WHERE id = ?2",
            params![metadata, op_id],
        )?;
        Ok(())
    }

    /// Look up a pending op by forge_mod_id and action.
    pub fn get_pending_op_by_forge_id(
        &self,
        forge_mod_id: i64,
        action: QueueAction,
    ) -> rusqlite::Result<Option<PendingOperation>> {
        self.conn
            .query_row(
                "SELECT id, action, forge_mod_id, forge_version_id, mod_name, metadata, queued_at, queued_by,
                        item_type, forge_addon_id, archive_path, source, source_url, origin, review_policy, subject_key, artifact_sha256, artifact_size
                 FROM pending_operations WHERE item_type = 'mod' AND forge_mod_id = ?1 AND action = ?2",
                params![forge_mod_id, action.as_str()],
                row_to_pending_op,
            )
            .optional()
    }

    #[cfg(test)]
    pub fn clear_pending_ops(&self) -> rusqlite::Result<usize> {
        self.conn.execute("DELETE FROM pending_operations", [])
    }
}

fn row_to_user(row: &rusqlite::Row<'_>) -> rusqlite::Result<User> {
    Ok(User {
        id: row.get(0)?,
        username: row.get(1)?,
        spt_profile_id: row.get(2)?,
        password_hash: row.get(3)?,
        role: row.get(4)?,
        disabled: row.get(5)?,
        created_at: row.get(6)?,
        password_changed_at: row.get(7)?,
        is_headless: row.get(8)?,
    })
}

fn row_to_invite_code(row: &rusqlite::Row<'_>) -> rusqlite::Result<InviteCode> {
    Ok(InviteCode {
        id: row.get(0)?,
        code: row.get(1)?,
        created_by: row.get(2)?,
        used_by: row.get(3)?,
        created_at: row.get(4)?,
        used_at: row.get(5)?,
        expires_at: row.get(6)?,
        max_uses: row.get(7)?,
        use_count: row.get(8)?,
    })
}

fn row_to_pending_op(row: &rusqlite::Row<'_>) -> rusqlite::Result<PendingOperation> {
    let action_str: String = row.get(1)?;
    let action = QueueAction::try_from(action_str).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(
            1,
            rusqlite::types::Type::Text,
            Box::new(std::io::Error::new(std::io::ErrorKind::InvalidData, e)),
        )
    })?;
    Ok(PendingOperation {
        id: row.get(0)?,
        action,
        forge_mod_id: row.get(2)?,
        forge_version_id: row.get(3)?,
        mod_name: row.get(4)?,
        metadata: row.get(5)?,
        queued_at: row.get(6)?,
        queued_by: row.get(7)?,
        item_type: row.get(8)?,
        forge_addon_id: row.get(9)?,
        archive_path: row.get(10)?,
        source: row.get(11)?,
        source_url: row.get(12)?,
        origin: row.get(13)?,
        review_policy: row.get(14)?,
        subject_key: row.get(15)?,
        artifact_sha256: row.get(16)?,
        artifact_size: row.get(17)?,
    })
}
