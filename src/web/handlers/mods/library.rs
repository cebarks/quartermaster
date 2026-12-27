//! Read-only library projections; installed state and staged intent stay separate.
use std::collections::HashMap;

use crate::db::{mods::InstalledMod, Database};

use super::ModListQuery;

pub(super) fn query_suffix(query: &ModListQuery) -> String {
    let mut url = reqwest::Url::parse("http://localhost/").expect("static URL is valid");
    for (name, value) in [
        ("q", &query.q),
        ("status", &query.status),
        ("sort", &query.sort),
        ("dir", &query.dir),
        ("group", &query.group),
    ] {
        if let Some(value) = value {
            url.query_pairs_mut().append_pair(name, value);
        }
    }
    url.query()
        .map(|query| format!("&{query}"))
        .unwrap_or_default()
}

pub(super) fn sort_suffix(query: &ModListQuery) -> String {
    query_suffix(&ModListQuery {
        tab: None,
        request_status: None,
        q: query.q.clone(),
        status: query.status.clone(),
        group: query.group.clone(),
        sort: None,
        dir: None,
    })
}

/// One bounded projection, not a full review/artifact hash per installed row.
/// Call only for queue managers: even target versions are protected batch data.
pub(super) fn staged_labels(db: &Database) -> rusqlite::Result<HashMap<i64, Vec<String>>> {
    let mut stmt = db.conn().prepare(
        "SELECT DISTINCT s.id,p.action,p.metadata,p.forge_version_id
         FROM installed_subjects s JOIN pending_operations p USING(subject_key)
         WHERE s.kind='mod' ORDER BY p.id",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, Option<String>>(2)?,
            row.get::<_, Option<i64>>(3)?,
        ))
    })?;
    let mut labels = HashMap::<i64, Vec<String>>::new();
    for row in rows {
        let (id, action, metadata, version_id) = row?;
        let metadata: serde_json::Value = metadata
            .and_then(|m| serde_json::from_str(&m).ok())
            .unwrap_or_default();
        let target = match action.as_str() {
            "remove" => "not installed".into(),
            "enable" => "enabled".into(),
            "disable" => "disabled".into(),
            _ => metadata["version"]
                .as_str()
                .map(str::to_owned)
                .or_else(|| version_id.map(|id| format!("version ID {id}")))
                .unwrap_or_else(|| "target unknown; review required".into()),
        };
        labels
            .entry(id)
            .or_default()
            .push(format!("Staged {action} → {target}"));
    }
    Ok(labels)
}

pub(super) fn filter_group(
    db: &Database,
    rows: &mut Vec<(InstalledMod, usize, i64)>,
    group: Option<&str>,
) -> rusqlite::Result<()> {
    if let Some(slug) = group.filter(|s| !s.is_empty() && *s != "edit") {
        let members = match db.get_group_by_slug(slug)? {
            Some(group) => db.get_mods_in_group(group.id)?,
            None => Vec::new(),
        };
        let ids: std::collections::HashSet<_> = members.into_iter().map(|m| m.id).collect();
        rows.retain(|(m, _, _)| ids.contains(&m.id));
    }
    Ok(())
}
