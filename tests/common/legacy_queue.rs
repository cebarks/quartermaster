use spt_quartermaster::db::Database;

/// Seed a pre-existing cross-policy graph (from before the new writer checks).
/// Restore both admission triggers before exercising any production consumer.
pub fn with_preexisting_links(db: &Database, seed: impl FnOnce()) {
    let tx = db.conn().unchecked_transaction().unwrap();
    let mut definitions = Vec::new();
    for name in ["pending_policy_link_insert", "pending_policy_link_update"] {
        let sql: String = db
            .conn()
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type='trigger' AND name=?1",
                [name],
                |r| r.get(0),
            )
            .unwrap();
        definitions.push(sql);
        db.conn()
            .execute_batch(&format!("DROP TRIGGER {name}"))
            .unwrap();
    }
    seed();
    for sql in definitions {
        db.conn().execute_batch(&sql).unwrap();
    }
    tx.commit().unwrap();
}
