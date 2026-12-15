use std::{collections::HashSet, io::Read, os::unix::fs::MetadataExt, path::Path};

use anyhow::{bail, Context, Result};
use rusqlite::OptionalExtension;

use super::common::CliContext;
use crate::db::mods::InstalledMod;
use crate::spt::mods::{detect_strip_prefix, list_entry_names};

/// Rebuild the `installed_files` index by re-downloading archives from Forge
/// and matching their contents against files on disk.
pub async fn run(dry_run: bool, ctx: &CliContext) -> Result<()> {
    let mods = ctx.db.list_mods()?;
    let mut needs_reindex = Vec::new();
    for installed in &mods {
        if installed.forge_mod_id.is_some()
            && installed.forge_version_id.is_some()
            && ctx.db.get_files_for_mod(installed.id)?.is_empty()
        {
            needs_reindex.push(installed);
        }
    }

    if needs_reindex.is_empty() {
        println!("All mods already have tracked files.");
        return Ok(());
    }

    println!(
        "{} mod(s) with no tracked files{}:",
        needs_reindex.len(),
        if dry_run { " (dry run)" } else { "" }
    );
    for m in &needs_reindex {
        println!("  {} (v{})", m.name, m.version);
    }
    println!();

    let mut indexed = 0;
    let mut skipped = Vec::new();

    for m in &needs_reindex {
        let (forge_mod_id, forge_version_id) = match (m.forge_mod_id, m.forge_version_id) {
            (Some(mid), Some(vid)) => (mid, vid),
            _ => continue,
        };

        print!("  {} ... ", m.name);
        let selected_layout = crate::spt::layout::detect_layout(&ctx.dirs.spt_server)?;
        let selected_spt = crate::spt::detect::read_spt_version(&ctx.dirs.spt_server)?;
        let selected_stamp = ctx.db.headless_publication()?.stamp;
        if ctx.db.certification_dirty_reason()?.is_some() {
            skipped.push((
                m.name.as_str(),
                "headless source publication is unresolved".into(),
            ));
            continue;
        }
        let expected_claims = read_claim_snapshot(ctx.db.conn())?;

        // Fetch the specific version to get the download link
        let versions = match ctx.forge.get_versions(forge_mod_id, None).await {
            Ok(v) => v,
            Err(e) => {
                println!("skip (API error: {e})");
                skipped.push((m.name.as_str(), format!("API error: {e}")));
                continue;
            }
        };

        let version = match versions.iter().find(|v| v.id == forge_version_id) {
            Some(v) => v,
            None => {
                println!("skip (version {} not found on Forge)", forge_version_id);
                skipped.push((m.name.as_str(), "version not found on Forge".into()));
                continue;
            }
        };

        if version.version != m.version {
            println!("skip (selected archive version does not match installed metadata)");
            skipped.push((
                m.name.as_str(),
                "selected archive version does not match installed metadata".into(),
            ));
            continue;
        }

        let link = match version.link.as_deref() {
            Some(l) => l,
            None => {
                println!("skip (no download link)");
                skipped.push((m.name.as_str(), "no download link".into()));
                continue;
            }
        };

        // Download to a tempdir
        let tmp_dir = tempfile::tempdir()?;
        let archive_path = tmp_dir.path().join("mod.archive");
        if let Err(e) = ctx.forge.download_file(link, &archive_path).await {
            println!("skip (download failed: {e})");
            skipped.push((m.name.as_str(), format!("download failed: {e}")));
            continue;
        }

        // A dry run is observational and must not create the installation lock.
        let result = if dry_run {
            reindex_mod_from_archive(&ctx.dirs, &archive_path, selected_layout)
        } else {
            let transition = match crate::server_transition::acquire(&ctx.dirs).await {
                Ok(transition) => transition,
                Err(error) => {
                    skipped.push((m.name.as_str(), format!("transition busy: {error}")));
                    continue;
                }
            };
            reindex_selected_owner(
                &ctx.db,
                &ctx.dirs,
                transition.as_ref(),
                m,
                &selected_spt.spt_version,
                selected_layout,
                selected_stamp,
                version.id,
                version.version.as_str(),
                expected_claims,
                &archive_path,
            )
        };
        match result {
            Ok(count) => {
                println!("{count} file(s)");
                indexed += 1;
            }
            Err(e) => {
                println!("skip (index error: {e})");
                skipped.push((m.name.as_str(), format!("index error: {e}")));
            }
        }
    }

    println!();
    if dry_run {
        println!(
            "Dry run complete: {indexed}/{} mod(s) would be reindexed.",
            needs_reindex.len()
        );
        println!("Run with --apply to commit changes.");
    } else {
        println!("Reindexed {indexed}/{} mod(s).", needs_reindex.len());
    }

    if !skipped.is_empty() {
        println!("\nSkipped:");
        for (name, reason) in &skipped {
            println!("  {name} — {reason}");
        }
    }

    Ok(())
}

/// Validate downloaded selection after HTTP, collect confined live facts without SQL,
/// then conditionally publish them in one short transaction.
#[allow(clippy::too_many_arguments)] // Keep the existing operation boundary and its explicit authority inputs.
fn reindex_selected_owner(
    db: &crate::db::Database,
    dirs: &crate::dirs::QumaDirs,
    transition: &crate::server_transition::TransitionGuard,
    selected: &InstalledMod,
    selected_spt_version: &str,
    selected_layout: crate::spt::layout::RuntimeLayout,
    selected_stamp: crate::headless::publication::Stamp,
    archive_id: i64,
    archive_version: &str,
    expected_claims: Vec<ClaimSnapshot>,
    archive_path: &Path,
) -> Result<usize> {
    transition.validate(dirs)?;
    if db.certification_dirty_reason()?.is_some()
        || db.headless_publication()?.stamp != selected_stamp
    {
        bail!("source publication changed or is unresolved during archive download");
    }
    let current = db
        .get_mod(selected.id)?
        .context("selected installed mod no longer exists")?;
    let claims = read_claim_snapshot(db.conn())?;
    if !same_mod_identity(&current, selected)
        || archive_id != selected.forge_version_id.unwrap_or_default()
        || archive_version != selected.version
        || current.disabled
        || claims != expected_claims
        || claims.iter().any(|claim| claim.0 == Some(selected.id))
    {
        bail!("selected mod identity or file claims changed during archive download");
    }
    let layout = crate::spt::layout::detect_layout(&dirs.spt_server)?;
    let version = crate::spt::detect::read_spt_version(&dirs.spt_server)?;
    if version.spt_version != selected_spt_version || layout != selected_layout {
        bail!("SPT version or layout changed during archive download");
    }

    let archive_paths = archive_reindex_paths(archive_path, layout)?;
    for path in &archive_paths {
        if expected_claims.iter().any(|claim| claim.2 == *path) {
            bail!("archive path is already claimed by a mod or addon: {path}");
        }
    }
    let file_facts = collect_reindex_facts(dirs, archive_path, layout)?;
    transition.validate(dirs)?;
    let current_spt = crate::spt::detect::read_spt_version(&dirs.spt_server)?;
    if current_spt.spt_version != selected_spt_version
        || crate::spt::layout::detect_layout(&dirs.spt_server)? != layout
    {
        bail!("SPT version or layout changed while indexing files");
    }

    let tx = db.begin_transaction()?;
    let (stamp, dirty) = transaction_publication_state(&tx)?;
    if dirty || stamp != selected_stamp {
        bail!("source publication changed or is unresolved while indexing files");
    }
    let tx_owner = read_mod_from_transaction(&tx, selected.id)?
        .context("selected installed mod no longer exists")?;
    let current_claims = read_claim_snapshot(&tx)?;
    if !same_mod_identity(&tx_owner, selected)
        || tx_owner.disabled
        || current_claims != expected_claims
        || current_claims
            .iter()
            .any(|claim| claim.0 == Some(selected.id))
    {
        bail!("selected owner or file claims changed while indexing files");
    }
    for (path, hash, size) in &file_facts {
        let claimed: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM installed_files WHERE file_path = ?1)",
            [path],
            |row| row.get::<_, bool>(0),
        )?;
        if claimed {
            bail!("file path is already claimed by a mod or addon: {path}");
        }
        tx.execute(
            "INSERT INTO installed_files (mod_id, file_path, file_hash, file_size) VALUES (?1, ?2, ?3, ?4)",
            rusqlite::params![selected.id, path, hash, size],
        )?;
    }
    tx.commit()?;
    Ok(file_facts.len())
}

fn reindex_mod_from_archive(
    dirs: &crate::dirs::QumaDirs,
    archive_path: &Path,
    layout: crate::spt::layout::RuntimeLayout,
) -> Result<usize> {
    let facts = collect_reindex_facts(dirs, archive_path, layout)?;
    Ok(facts.len())
}

type ClaimSnapshot = (
    Option<i64>,
    Option<i64>,
    String,
    Option<String>,
    Option<i64>,
    String,
    bool,
);

fn same_mod_identity(left: &InstalledMod, right: &InstalledMod) -> bool {
    left.id == right.id
        && left.forge_mod_id == right.forge_mod_id
        && left.forge_version_id == right.forge_version_id
        && left.name == right.name
        && left.slug == right.slug
        && left.version == right.version
        && left.installed_at == right.installed_at
        && left.updated_at == right.updated_at
        && left.disabled == right.disabled
        && left.source == right.source
        && left.source_url == right.source_url
        && left.group_id == right.group_id
        && left.guid == right.guid
}

fn read_mod_from_transaction(
    tx: &rusqlite::Transaction<'_>,
    mod_id: i64,
) -> rusqlite::Result<Option<InstalledMod>> {
    tx.query_row(
        "SELECT id, forge_mod_id, forge_version_id, name, slug, version, installed_at, updated_at, disabled, source, source_url, group_id, guid FROM installed_mods WHERE id = ?1",
        [mod_id],
        |row| Ok(InstalledMod {
            id: row.get(0)?, forge_mod_id: row.get(1)?, forge_version_id: row.get(2)?,
            name: row.get(3)?, slug: row.get(4)?, version: row.get(5)?, installed_at: row.get(6)?,
            updated_at: row.get(7)?, disabled: row.get::<_, i64>(8)? != 0, source: row.get(9)?,
            source_url: row.get(10)?, group_id: row.get(11)?, guid: row.get(12)?,
        }),
    ).optional()
}

fn read_claim_snapshot(connection: &rusqlite::Connection) -> rusqlite::Result<Vec<ClaimSnapshot>> {
    let mut statement = connection.prepare(
        "SELECT mod_id, addon_id, file_path, file_hash, file_size, source,
                EXISTS(SELECT 1 FROM pending_file_rehashes p WHERE p.file_id = installed_files.id)
         FROM installed_files ORDER BY file_path, mod_id, addon_id, id",
    )?;
    let rows = statement.query_map([], |row| {
        Ok((
            row.get(0)?,
            row.get(1)?,
            row.get(2)?,
            row.get(3)?,
            row.get(4)?,
            row.get(5)?,
            row.get::<_, i64>(6)? != 0,
        ))
    })?;
    rows.collect()
}

fn transaction_publication_state(
    tx: &rusqlite::Transaction<'_>,
) -> rusqlite::Result<(crate::headless::publication::Stamp, bool)> {
    let (lineage, revision, active_id, active_kind): (String, i64, Option<String>, Option<String>) = tx.query_row(
        "SELECT lineage, revision, active_id, active_kind FROM headless_publication WHERE id = 1",
        [], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
    )?;
    let unresolved: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM headless_publication_intents WHERE phase <> 'sealed') OR EXISTS(SELECT 1 FROM pending_updates)",
        [], |row| row.get::<_, i64>(0),
    )? != 0;
    Ok((
        crate::headless::publication::Stamp { lineage, revision },
        unresolved || active_id.is_some() || active_kind.is_some(),
    ))
}

fn effective_source_path(
    dirs: &crate::dirs::QumaDirs,
    relative: &Path,
) -> Result<(
    std::path::PathBuf,
    crate::headless::publication::SourceLayer,
)> {
    use crate::headless::publication::SourceLayer;
    let layers = if dirs.is_legacy() {
        vec![(dirs.spt_server.clone(), SourceLayer::Installed)]
    } else {
        vec![
            (dirs.runtime_upper(), SourceLayer::RuntimeUpper),
            (dirs.mod_overlay(), SourceLayer::ModOverlay),
            (dirs.spt_server.clone(), SourceLayer::Installed),
        ]
    };
    if !dirs.is_legacy() {
        for (root, _) in layers.iter().take(2) {
            reject_overlay_mask(root, relative)?;
        }
    }
    match std::fs::symlink_metadata(dirs.disabled_dir().join(relative)) {
        Ok(_) => bail!(
            "disabled-stash file masks reindex candidate: {}",
            relative.display()
        ),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    let db_path = dirs.db_path();
    let db_name = db_path
        .file_name()
        .context("database path has no filename")?
        .to_string_lossy()
        .into_owned();
    let protected = [
        db_path,
        dirs.db_path().with_file_name(format!("{db_name}-wal")),
        dirs.db_path().with_file_name(format!("{db_name}-shm")),
    ];
    let mut protected_ids = Vec::new();
    for path in &protected {
        match std::fs::symlink_metadata(path) {
            Ok(metadata) if metadata.is_file() && !metadata.file_type().is_symlink() => {
                protected_ids.push((metadata.dev(), metadata.ino()));
            }
            Ok(_) => bail!("unsafe protected database path: {}", path.display()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    let mut existing = Vec::new();
    for (root, layer) in layers {
        let path = root.join(relative);
        match std::fs::symlink_metadata(&path) {
            Ok(meta) => {
                if !meta.is_file()
                    || meta.nlink() != 1
                    || protected_ids.contains(&(meta.dev(), meta.ino()))
                {
                    bail!(
                        "unsafe or protected effective file candidate: {}",
                        relative.display()
                    );
                }
                existing.push((root, layer));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    if existing.len() != 1 {
        bail!(
            "missing, shadowed or masked effective file candidate: {}",
            relative.display()
        );
    }
    Ok(existing.remove(0))
}

fn reject_overlay_mask(root: &Path, relative: &Path) -> Result<()> {
    let mut parent = root.to_path_buf();
    for component in relative.components() {
        match std::fs::symlink_metadata(&parent) {
            Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {
                if has_overlay_opaque_xattr(&parent)? {
                    bail!(
                        "effective file is hidden by opaque overlay directory: {}",
                        relative.display()
                    );
                }
            }
            Ok(_) => bail!("unsafe overlay ancestor for {}", relative.display()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error.into()),
        }
        for marker in [
            parent.join(".wh..wh..opq"),
            parent.join(format!(".wh.{}", component.as_os_str().to_string_lossy())),
        ] {
            match std::fs::symlink_metadata(marker) {
                Ok(_) => bail!(
                    "effective file is hidden by overlay mask: {}",
                    relative.display()
                ),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
        parent.push(component.as_os_str());
    }
    Ok(())
}

fn has_overlay_opaque_xattr(directory: &Path) -> Result<bool> {
    use std::{ffi::CString, os::unix::ffi::OsStrExt};
    let path = CString::new(directory.as_os_str().as_bytes())?;
    let mut value = [0u8; 8];
    // SAFETY: both C strings are NUL-terminated and `value` is writable for its declared size.
    let length = unsafe {
        libc::getxattr(
            path.as_ptr(),
            c"user.overlay.opaque".as_ptr(),
            value.as_mut_ptr().cast(),
            value.len(),
        )
    };
    if length >= 0 {
        return Ok(length > 0);
    }
    let error = std::io::Error::last_os_error();
    if matches!(
        error.raw_os_error(),
        Some(libc::ENODATA) | Some(libc::ENOTSUP)
    ) {
        Ok(false)
    } else {
        Err(error.into())
    }
}

fn compare_and_hash(left: &mut impl Read, right: &mut impl Read) -> Result<(bool, String, i64)> {
    let mut left_buffer = [0; 16 * 1024];
    let mut right_buffer = [0; 16 * 1024];
    let mut hasher = xxhash_rust::xxh3::Xxh3::new();
    let mut size = 0i64;
    loop {
        let left_count = left.read(&mut left_buffer)?;
        let right_count = right.read(&mut right_buffer)?;
        if left_count != right_count || left_buffer[..left_count] != right_buffer[..right_count] {
            return Ok((false, String::new(), 0));
        }
        if left_count == 0 {
            break;
        }
        hasher.update(&right_buffer[..right_count]);
        size = size
            .checked_add(right_count as i64)
            .context("file size exceeds SQLite range")?;
    }
    Ok((true, format!("{:032x}", hasher.digest128()), size))
}

fn archive_reindex_paths(
    archive_path: &Path,
    layout: crate::spt::layout::RuntimeLayout,
) -> Result<HashSet<String>> {
    let prefix = detect_strip_prefix(archive_path)?;
    let mut paths = HashSet::new();
    for name in list_entry_names(archive_path)? {
        let effective = if !prefix.is_empty() && name.starts_with(&prefix) {
            &name[prefix.len()..]
        } else {
            &name
        };
        if effective.ends_with('/') || effective.is_empty() {
            continue;
        }
        if crate::spt::layout::server_mod_suffix(effective).is_some()
            || effective.starts_with("BepInEx/plugins/")
        {
            let normalized = crate::spt::scoped::relative_path(&layout.mod_path(effective))?;
            let path = normalized.to_string_lossy().into_owned();
            if !paths.insert(path.clone()) {
                bail!("archive contains duplicate effective file path: {path}");
            }
        }
    }
    if paths.is_empty() {
        bail!("archive contains no recognizable mod files");
    }
    Ok(paths)
}

fn collect_reindex_facts(
    dirs: &crate::dirs::QumaDirs,
    archive_path: &Path,
    layout: crate::spt::layout::RuntimeLayout,
) -> Result<Vec<(String, String, i64)>> {
    let paths = archive_reindex_paths(archive_path, layout)?;
    let stage = tempfile::tempdir()?;
    let extracted = crate::spt::mods::extract_mod_for_layout(archive_path, stage.path(), layout)?;
    let extracted_paths: HashSet<_> = extracted
        .into_iter()
        .map(|file| file.path)
        .filter(|path| {
            crate::spt::layout::server_mod_suffix(path).is_some()
                || path.starts_with("BepInEx/plugins/")
        })
        .collect();
    if extracted_paths != paths {
        bail!("archive effective paths could not be validated consistently");
    }
    let staged = crate::spt::scoped::ScopedDir::open(stage.path())?;
    let mut facts = Vec::with_capacity(paths.len());
    for path in paths {
        let relative = Path::new(&path);
        let source_path = effective_source_path(dirs, relative)?;
        let source_root = source_path.0;
        let mut archive_file = staged.read_file_no_alias(relative)?;
        let mut installed_file = crate::spt::scoped::ScopedDir::open(&source_root)?
            .read_file_no_alias(relative)
            .with_context(|| format!("failed to read effective file {path}"))?;
        let (matches, hash, size) = compare_and_hash(&mut archive_file, &mut installed_file)?;
        if !matches {
            bail!("effective installed file does not match selected archive: {path}");
        }
        facts.push((path, hash, size));
    }
    facts.sort_by(|left, right| left.0.cmp(&right.0));
    Ok(facts)
}

pub async fn run_deps(apply: bool, ctx: &CliContext) -> Result<()> {
    let mods = ctx.db.list_mods()?;
    let forge_mods: Vec<&InstalledMod> = mods.iter().filter(|m| m.forge_mod_id.is_some()).collect();

    if forge_mods.is_empty() {
        println!("No Forge-installed mods found.");
        return Ok(());
    }

    println!(
        "Resolving dependencies for {} mod(s){}...",
        forge_mods.len(),
        if !apply { " (dry run)" } else { "" }
    );

    let mut total_edges = 0u64;
    for m in &forge_mods {
        let forge_mod_id = m.forge_mod_id.expect("filtered above");
        let version = &m.version;
        let dep_nodes = match ctx
            .forge
            .get_dependencies(
                &[(&forge_mod_id.to_string(), version)],
                &ctx.spt_info.spt_version,
            )
            .await
        {
            Ok(nodes) => nodes,
            Err(e) => {
                println!("  {} — failed to resolve: {e}", m.name);
                continue;
            }
        };
        let edge_count = count_dep_nodes(&dep_nodes);
        if edge_count > 0 {
            println!("  {} — {} dependency edge(s)", m.name, edge_count);
            total_edges += edge_count as u64;
            if apply {
                let guard = crate::server_transition::acquire(&ctx.dirs).await?;
                let prepared = crate::server_transition::prepare_update(
                    guard,
                    &ctx.config,
                    &ctx.dirs,
                    ctx.container_mgr.as_ref(),
                    None,
                )
                .await?;
                crate::cli::install::record_dependency_edges_from_tree_prepared(
                    &prepared, &ctx.db, &ctx.dirs, m.id, &dep_nodes,
                )?;
            }
        }
    }

    if total_edges == 0 {
        println!("\nNo dependency edges found.");
    } else if apply {
        println!("\nRecorded {total_edges} dependency edge(s).");
    } else {
        println!("\nWould record {total_edges} edge(s). Run with --apply to commit.");
    }
    Ok(())
}

fn count_dep_nodes(nodes: &[crate::forge::models::DependencyNode]) -> usize {
    nodes
        .iter()
        .filter(|node| !node.conflict)
        .map(|node| 1 + count_dep_nodes(&node.dependencies))
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server_transition::TransitionGuard;
    use std::{io::Write, path::PathBuf};
    use tempfile::TempDir;
    use zip::{write::SimpleFileOptions, ZipWriter};

    fn fixture(current: bool) -> (TempDir, crate::dirs::QumaDirs, crate::db::Database, PathBuf) {
        let temp = TempDir::new().unwrap();
        let dirs = if current {
            crate::dirs::QumaDirs::from_root(temp.path().to_path_buf())
        } else {
            crate::dirs::QumaDirs::from_legacy(temp.path().to_path_buf())
        };
        let runtime = if current { "SPT_Runtime" } else { "SPT" };
        let root = &dirs.spt_server;
        std::fs::create_dir_all(root.join(runtime).join("SPT_Data/configs")).unwrap();
        std::fs::write(
            root.join(runtime).join("SPT.Server.deps.json"),
            r#"{"libraries":{"SPT.Server/3.10.0":"serviceable"}}"#,
        )
        .unwrap();
        std::fs::write(
            root.join(runtime).join("SPT_Data/configs/core.json"),
            r#"{"compatibleTarkovVersion":"0.16.0"}"#,
        )
        .unwrap();
        let relative = format!("{runtime}/user/mods/Owner/package.json");
        std::fs::create_dir_all(root.join(&relative).parent().unwrap()).unwrap();
        std::fs::write(root.join(&relative), b"installed bytes").unwrap();
        let archive_path = temp.path().join("owner.zip");
        let file = std::fs::File::create(&archive_path).unwrap();
        let mut zip = ZipWriter::new(file);
        zip.start_file(
            "SPT/user/mods/Owner/package.json",
            SimpleFileOptions::default(),
        )
        .unwrap();
        zip.write_all(b"installed bytes").unwrap();
        zip.finish().unwrap();
        std::fs::create_dir_all(dirs.db_path().parent().unwrap()).unwrap();
        let db = crate::db::Database::open(&dirs.db_path()).unwrap();
        db.insert_mod(
            Some(41),
            Some(42),
            "Owner",
            None,
            "1.0",
            "forge",
            None,
            None,
        )
        .unwrap();
        (temp, dirs, db, archive_path)
    }

    #[tokio::test(flavor = "current_thread")]
    async fn run_refuses_owner_change_while_archive_download_is_paused() {
        use wiremock::{
            matchers::{method, path},
            Mock, MockServer, ResponseTemplate,
        };

        let temp = TempDir::new().unwrap();
        let dirs = crate::dirs::QumaDirs::from_legacy(temp.path().to_path_buf());
        let runtime = dirs.spt_server.join("SPT");
        std::fs::create_dir_all(runtime.join("SPT_Data/configs")).unwrap();
        std::fs::create_dir_all(runtime.join("user/mods/Owner")).unwrap();
        std::fs::write(
            runtime.join("SPT.Server.deps.json"),
            r#"{"libraries":{"SPT.Server/3.10.0":"serviceable"}}"#,
        )
        .unwrap();
        std::fs::write(
            runtime.join("SPT_Data/configs/core.json"),
            r#"{"compatibleTarkovVersion":"0.16.0"}"#,
        )
        .unwrap();
        std::fs::write(
            runtime.join("user/mods/Owner/package.json"),
            b"archive bytes",
        )
        .unwrap();
        let archive_path = temp.path().join("selected.zip");
        let mut zip = ZipWriter::new(std::fs::File::create(&archive_path).unwrap());
        zip.start_file(
            "SPT/user/mods/Owner/package.json",
            SimpleFileOptions::default(),
        )
        .unwrap();
        zip.write_all(b"archive bytes").unwrap();
        zip.finish().unwrap();
        let archive_bytes = std::fs::read(&archive_path).unwrap();
        let db = crate::db::Database::open(&dirs.db_path()).unwrap();
        db.insert_mod(
            Some(41),
            Some(42),
            "Owner",
            None,
            "1.0",
            "forge",
            None,
            None,
        )
        .unwrap();
        let selected_id = db.list_mods().unwrap()[0].id;
        db.conn()
            .execute(
                "UPDATE installed_mods SET source_url = 'old-owner' WHERE id = ?1",
                [selected_id],
            )
            .unwrap();

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/mod/41/versions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": [{ "id": 42, "version": "1.0", "link": format!("{}/archive", server.uri()) }],
                "links": { "next": null }
            })))
            .mount(&server).await;
        Mock::given(method("GET"))
            .and(path("/archive"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_bytes(archive_bytes)
                    .set_delay(std::time::Duration::from_millis(250)),
            )
            .mount(&server)
            .await;
        let ctx = CliContext {
            dirs: dirs.clone(),
            spt_info: crate::spt::detect::SptInfo {
                root: dirs.spt_server.clone(),
                spt_version: "3.10.0".into(),
                tarkov_version: "0.16.0".into(),
            },
            config: crate::config::Config::default(),
            db,
            forge: crate::forge::client::ForgeClient::with_base_url(server.uri()).unwrap(),
            container_mgr: None,
        };

        let local = tokio::task::LocalSet::new();
        local
            .run_until(async move {
                let running = tokio::task::spawn_local(async move { run(false, &ctx).await });
                tokio::time::timeout(std::time::Duration::from_secs(2), async {
                    loop {
                        if server
                            .received_requests()
                            .await
                            .unwrap_or_default()
                            .iter()
                            .any(|r| r.url.path() == "/archive")
                        {
                            break;
                        }
                        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                    }
                })
                .await
                .expect("archive request did not reach local mock");
                let concurrent_db = crate::db::Database::open(&dirs.db_path()).unwrap();
                concurrent_db
                    .conn()
                    .execute(
                        "UPDATE installed_mods SET source_url = 'new-owner' WHERE id = ?1",
                        [selected_id],
                    )
                    .unwrap();
                running.await.unwrap().unwrap();
                assert!(
                    concurrent_db
                        .get_files_for_mod(selected_id)
                        .unwrap()
                        .is_empty(),
                    "stale downloaded archive must not publish claims"
                );
            })
            .await;
    }

    #[tokio::test]
    async fn run_dry_run_is_read_only_and_matching_mod_overlay_owner_indexes() {
        use wiremock::{
            matchers::{method, path},
            Mock, MockServer, ResponseTemplate,
        };

        let temp = TempDir::new().unwrap();
        let dirs = crate::dirs::QumaDirs::from_root(temp.path().to_path_buf());
        let runtime = dirs.spt_server.join("SPT_Runtime");
        std::fs::create_dir_all(runtime.join("SPT_Data/configs")).unwrap();
        std::fs::create_dir_all(runtime.join("user/mods/Owner")).unwrap();
        std::fs::write(
            runtime.join("SPT.Server.deps.json"),
            r#"{"libraries":{"SPT.Server/4.0.0":"serviceable"}}"#,
        )
        .unwrap();
        std::fs::write(
            runtime.join("SPT_Data/configs/core.json"),
            r#"{"compatibleTarkovVersion":"0.16.0"}"#,
        )
        .unwrap();
        let relative = "SPT_Runtime/user/mods/Owner/package.json";
        let overlay_file = dirs.mod_overlay().join(relative);
        std::fs::create_dir_all(overlay_file.parent().unwrap()).unwrap();
        std::fs::write(&overlay_file, b"overlay archive bytes").unwrap();
        let archive_path = temp.path().join("selected.zip");
        let mut zip = ZipWriter::new(std::fs::File::create(&archive_path).unwrap());
        zip.start_file(
            "SPT/user/mods/Owner/package.json",
            SimpleFileOptions::default(),
        )
        .unwrap();
        zip.write_all(b"overlay archive bytes").unwrap();
        zip.finish().unwrap();
        let archive_bytes = std::fs::read(archive_path).unwrap();
        let db = crate::db::Database::open(&dirs.db_path()).unwrap();
        db.insert_mod(
            Some(41),
            Some(42),
            "Owner",
            None,
            "1.0",
            "forge",
            None,
            None,
        )
        .unwrap();
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/mod/41/versions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": [{ "id": 42, "version": "1.0", "link": format!("{}/archive", server.uri()) }],
                "links": { "next": null }
            })))
            .mount(&server).await;
        Mock::given(method("GET"))
            .and(path("/archive"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(archive_bytes))
            .mount(&server)
            .await;
        let ctx = CliContext {
            dirs: dirs.clone(),
            spt_info: crate::spt::detect::SptInfo {
                root: dirs.spt_server.clone(),
                spt_version: "4.0.0".into(),
                tarkov_version: "0.16.0".into(),
            },
            config: crate::config::Config::default(),
            db,
            forge: crate::forge::client::ForgeClient::with_base_url(server.uri()).unwrap(),
            container_mgr: None,
        };

        assert!(run(true, &ctx).await.is_ok());
        assert!(ctx
            .db
            .get_files_for_mod(ctx.db.list_mods().unwrap()[0].id)
            .unwrap()
            .is_empty());
        assert!(!dirs.root.join(".quma-server-transition.lock").exists());
        assert!(run(false, &ctx).await.is_ok());
        let mod_id = ctx.db.list_mods().unwrap()[0].id;
        let files = ctx.db.get_files_for_mod(mod_id).unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].file_path, relative);
        assert_eq!(
            files[0].file_size,
            Some(b"overlay archive bytes".len() as i64)
        );
    }

    #[test]
    fn reindex_requires_clean_source_and_records_confined_file_facts_for_both_layouts() {
        for current in [false, true] {
            let (_temp, dirs, db, archive) = fixture(current);
            let selected = db.list_mods().unwrap().remove(0);
            let transition = TransitionGuard::try_acquire(&dirs).unwrap();
            let layout = crate::spt::layout::detect_layout(&dirs.spt_server).unwrap();
            let result = reindex_selected_owner(
                &db,
                &dirs,
                &transition,
                &selected,
                "3.10.0",
                layout,
                db.headless_publication().unwrap().stamp,
                42,
                "1.0",
                read_claim_snapshot(db.conn()).unwrap(),
                &archive,
            );
            assert!(result.is_ok(), "{result:?}");
            let files = db.get_files_for_mod(selected.id).unwrap();
            assert_eq!(files.len(), 1);
            assert_eq!(files[0].file_size, Some(15));
        }
    }

    #[test]
    fn reindex_refuses_dirty_publication_without_adding_claims() {
        let (_temp, dirs, db, archive) = fixture(false);
        let selected = db.list_mods().unwrap().remove(0);
        let stamp = db.headless_publication().unwrap().stamp;
        db.conn()
            .execute(
                "UPDATE headless_publication SET active_id = 'dirty-reindex-test', active_kind = 'source' WHERE id = 1",
                [],
            )
            .unwrap();
        let transition = TransitionGuard::try_acquire(&dirs).unwrap();
        let layout = crate::spt::layout::detect_layout(&dirs.spt_server).unwrap();
        assert!(reindex_selected_owner(
            &db,
            &dirs,
            &transition,
            &selected,
            "3.10.0",
            layout,
            stamp,
            42,
            "1.0",
            read_claim_snapshot(db.conn()).unwrap(),
            &archive,
        )
        .is_err());
        assert!(db.get_files_for_mod(selected.id).unwrap().is_empty());
    }
}
