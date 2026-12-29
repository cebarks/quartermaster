use anyhow::Result;

use super::common::CliContext;
use crate::queue::review::{
    apply_selection, review, ApplyContext, ApplyReport, ApplySelection, ReviewBatch, ReviewScope,
};
use std::io::{IsTerminal, Write};
use std::sync::Arc;

fn print_review(batch: &ReviewBatch) {
    println!(
        "\n{} [{}] — {}",
        batch.scope.title(),
        batch.scope.as_str(),
        batch.digest
    );
    if batch.scope == ReviewScope::Automatic {
        println!("  Separate scope; remains eligible for automatic lifecycle drain.");
    }
    if batch.items.is_empty() {
        println!("  No pending operations in this scope.");
    }
    for item in &batch.items {
        println!(
            "  #{} {} {}: {} -> {} ({}/{})",
            item.row_id,
            item.action,
            item.name,
            item.installed_version_label(),
            item.target_version_label(),
            item.source,
            item.origin
        );
        for target in item.removal_targets() {
            println!(
                "    remove {} — {} ({}, ID {})",
                target.name,
                target.state.version,
                target.identity.kind(),
                target.identity.id()
            );
        }
        if let Some(reason) = &item.blocked_reason {
            println!("    blocked: {reason}");
        } else {
            println!("    will run if this scope is confirmed and managed stop is verified");
        }
        match &item.prerequisites {
            Some(deps) => println!("    required changes / pinned prerequisites: {deps:?}"),
            None => println!("    required changes: unknown"),
        }
    }
}

fn print_report(report: &ApplyReport) {
    for (status, outcomes) in [
        ("applied", &report.applied),
        ("failed", &report.failed),
        ("blocked", &report.blocked),
        ("uncertain", &report.uncertain),
    ] {
        for outcome in outcomes {
            println!(
                "  #{row} {status}: {reason}",
                row = outcome.row_id,
                reason = outcome.reason
            );
        }
    }
}

/// Local operators need no fabricated web permissions. Never hold installation
/// exclusion while asking for input; the engine recaptures the exact digest.
pub async fn run(ctx: &CliContext) -> Result<()> {
    let interactive = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    // A dedicated handle to the SAME installation, never a copied/in-memory DB.
    let db = Arc::new(parking_lot::Mutex::new(crate::db::Database::open(
        &ctx.dirs.db_path(),
    )?));
    let apply = ApplyContext {
        config: &ctx.config,
        dirs: &ctx.dirs,
        forge: &ctx.forge,
        container_mgr: ctx.container_mgr.as_ref(),
        svm: None,
        db: db.clone(),
    };
    for outcome in db.lock().recent_queue_outcomes()? {
        println!(
            "Previous {} #{} {} — {}: {}",
            outcome.scope, outcome.row_id, outcome.name, outcome.status, outcome.reason
        );
    }
    let mut failed = false;
    for scope in [ReviewScope::Protected, ReviewScope::Automatic] {
        let batch = review(&db.lock(), scope)?;
        print_review(&batch);
        if !interactive || !batch.items.iter().any(|i| i.blocked_reason.is_none()) {
            continue;
        }
        print!(
            "Apply ONLY {} digest {}? [y/N] ",
            scope.as_str(),
            batch.digest
        );
        std::io::stdout().flush()?;
        let mut answer = String::new();
        if std::io::stdin().read_line(&mut answer)? == 0
            || !matches!(answer.trim().to_ascii_lowercase().as_str(), "yes" | "y")
        {
            println!("Skipped; no confirmation. Operations remain queued.");
            continue;
        }
        let result = match crate::server_transition::acquire(&ctx.dirs).await {
            Ok(guard) => {
                apply_selection(
                    &apply,
                    guard,
                    ApplySelection::Confirmed {
                        scope,
                        digest: batch.digest,
                    },
                )
                .await
            }
            Err(error) => Err(error),
        };
        match result {
            Ok(report) => {
                failed |= !report.failed.is_empty()
                    || !report.uncertain.is_empty()
                    || !report.blocked.is_empty();
                print_report(&report);
            }
            Err(error) => {
                eprintln!("Apply rejected: {error:#}. Refresh and make a fresh decision; no automatic retry.");
                print_review(&review(&db.lock(), scope)?);
                failed = true;
            }
        }
    }
    if !interactive {
        println!(
            "Noninteractive preview only; all scopes skipped. Piped input is not confirmation."
        );
    }
    println!(
        "{} operation(s) remain queued.",
        db.lock().list_pending_ops()?.len()
    );
    if failed {
        anyhow::bail!(
            "reviewed apply has failed, blocked, or uncertain work; inspect the reported outcomes"
        );
    }
    Ok(())
}

/// Explicit lifecycle selection: never consumes protected work.
pub async fn drain_automatic(ctx: &CliContext) -> Result<usize> {
    let guard = crate::server_transition::acquire(&ctx.dirs).await?;
    drain_automatic_under_transition(ctx, guard).await
}

pub async fn drain_automatic_under_transition(
    ctx: &CliContext,
    guard: Arc<crate::server_transition::TransitionGuard>,
) -> Result<usize> {
    let db = Arc::new(parking_lot::Mutex::new(crate::db::Database::open(
        &ctx.dirs.db_path(),
    )?));
    let apply = ApplyContext {
        config: &ctx.config,
        dirs: &ctx.dirs,
        forge: &ctx.forge,
        container_mgr: ctx.container_mgr.as_ref(),
        svm: None,
        db: db.clone(),
    };
    let report = apply_selection(&apply, guard, ApplySelection::AutomaticOnly).await?;
    print_report(&report);
    let failures: Vec<_> = report
        .failed
        .iter()
        .chain(&report.uncertain)
        .chain(
            report
                .blocked
                .iter()
                .filter(|item| !report.protected_remaining.contains(&item.row_id)),
        )
        .map(|item| format!("#{}: {}", item.row_id, item.reason))
        .collect();
    if !failures.is_empty() {
        anyhow::bail!("{} applied; automatic queue has failed, blocked or uncertain work (protected remainder retained): {}", report.applied.len(), failures.join("; "));
    }
    Ok(report.applied.len())
}
