use anyhow::Result;

use super::common::CliContext;

pub fn run(mod_ref: Option<&str>, list: bool, ctx: &CliContext) -> Result<()> {
    if list {
        return list_backups(mod_ref, ctx);
    }

    let transition = crate::server_transition::TransitionGuard::try_acquire(&ctx.dirs)?;
    transition.validate(&ctx.dirs)?;
    let db = ctx.db.open_worker_from(&ctx.dirs.db_path())?;
    ensure_clean_capture_source(&db)?;

    match mod_ref {
        Some(r) => {
            let installed = resolve_installed_mod_in_db(r, &db)?;
            let backup_id =
                crate::backup::backup_mod(&db, &ctx.dirs, &ctx.config, installed.id, "manual")?;
            let backup = db
                .get_backup(backup_id)?
                .ok_or_else(|| anyhow::anyhow!("backup record not found after creation"))?;
            println!(
                "Backed up {} v{} (backup #{})",
                installed.name, installed.version, backup.id
            );
        }
        None => {
            let backup_id = crate::backup::backup_full(&db, &ctx.dirs, &ctx.config)?;
            let backup = db
                .get_backup(backup_id)?
                .ok_or_else(|| anyhow::anyhow!("backup record not found after creation"))?;
            let mods = db.list_mods()?;
            println!(
                "Full backup created (backup #{}, {} mods)",
                backup.id,
                mods.len()
            );
        }
    }
    Ok(())
}

fn resolve_installed_mod_in_db(
    mod_ref: &str,
    db: &crate::db::Database,
) -> Result<crate::db::mods::InstalledMod> {
    if let Ok(forge_id) = mod_ref.parse::<i64>() {
        if let Some(installed) = db.get_mod_by_forge_id(forge_id)? {
            return Ok(installed);
        }
    }
    if let Some(installed) = db.get_mod_by_name_or_slug(mod_ref)? {
        return Ok(installed);
    }
    anyhow::bail!(
        "mod '{}' is not installed. Run `quma list` to see installed mods.",
        mod_ref
    )
}

fn ensure_clean_capture_source(db: &crate::db::Database) -> Result<()> {
    if let Some(reason) = db.certification_dirty_reason()? {
        anyhow::bail!("cannot capture backup from dirty source: {reason}");
    }
    Ok(())
}

fn list_backups(mod_ref: Option<&str>, ctx: &CliContext) -> Result<()> {
    let backups = match mod_ref {
        Some(r) => {
            let installed = super::common::resolve_installed_mod(r, ctx)?;
            let forge_mod_id = installed.forge_mod_id.ok_or_else(|| {
                anyhow::anyhow!("backups are not supported for mods installed from URLs or files")
            })?;
            ctx.db.list_backups_for_mod(forge_mod_id)?
        }
        None => ctx.db.list_all_backups()?,
    };

    if backups.is_empty() {
        println!("No backups found.");
        return Ok(());
    }

    println!(
        "{:<6} {:<6} {:<20} {:<12} {:<14} {:<10}",
        "ID", "Type", "Mod", "Version", "Trigger", "Date"
    );
    println!("{}", "-".repeat(70));

    for b in &backups {
        println!(
            "{:<6} {:<6} {:<20} {:<12} {:<14} {:<10}",
            b.id,
            b.backup_type,
            b.mod_name.as_deref().unwrap_or("-"),
            b.mod_version.as_deref().unwrap_or("-"),
            b.trigger,
            b.created_at.get(..10).unwrap_or(&b.created_at),
        );
    }
    Ok(())
}
