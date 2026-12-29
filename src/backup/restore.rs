//! Installation transaction boundary for reversible Restore.
//! Reservation of immutable publication happens before this transaction; the
//! transaction is committed only by RestoreFiles after its file publication.

use anyhow::{ensure, Result};

use crate::{db::Database, dirs::QumaDirs, server_transition::TransitionGuard};

pub(super) fn begin_restore<'a>(
    db: &'a Database,
    dirs: &QumaDirs,
    guard: &TransitionGuard,
) -> Result<rusqlite::Transaction<'a>> {
    guard.validate(dirs)?;
    if !dirs.is_legacy() && dirs.spt_overlay().is_mounted()? {
        anyhow::bail!(
            "runtime is mounted; stop the server and explicitly unmount before restoring"
        );
    }
    let tx =
        rusqlite::Transaction::new_unchecked(db.conn(), rusqlite::TransactionBehavior::Immediate)?;
    let unsettled: bool = db.conn().query_row(
        "SELECT EXISTS(SELECT 1 FROM queue_claims WHERE status IN ('claimed','started','uncertain'))
         OR EXISTS(SELECT 1 FROM queue_removals WHERE status IN ('reserved','uncertain'))
         OR EXISTS(SELECT 1 FROM pending_updates)", [], |row| row.get(0),
    )?;
    ensure!(
        !unsettled,
        "unsettled installation work; reconcile claims, removals and updates before restoring"
    );
    Ok(tx)
}
