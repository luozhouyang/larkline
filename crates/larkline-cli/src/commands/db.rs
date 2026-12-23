//! Durable runtime database maintenance commands.

use anyhow::Context as _;

use larkline_core::application::retention::DurableCleanupPolicy;
use larkline_core::ports::durable::{DurableMaintenancePort, OutboxRepository};
use larkline_persistence::sqlite::{SqliteStore, import_legacy_state};

use crate::cli::{Cli, DbCommand, OutboxCommand};
use crate::context::AppContext;

pub async fn execute(cli: &Cli, command: &DbCommand) -> anyhow::Result<()> {
    match command {
        DbCommand::Import { dry_run } => {
            let ctx = AppContext::load(cli)?;
            let store = SqliteStore::open(&ctx.paths.runtime_db_file)
                .with_context(|| format!("open {}", ctx.paths.runtime_db_file.display()))?;
            let report = import_legacy_state(&store, &ctx.root_dir, ctx.profile_name(), *dry_run)
                .context("legacy state import")?;
            if report.dry_run {
                println!(
                    "dry-run: profile={} profiles={} workspaces={} conversations={} sessions={} agent_sessions={} issues={}",
                    report.profile_id,
                    report.profiles_planned,
                    report.workspaces_planned,
                    report.conversations_planned,
                    report.sessions_planned,
                    report.agent_sessions_planned,
                    report.validation.issues.len()
                );
            } else {
                println!(
                    "imported: profile={} profiles={} workspaces={} conversations={} sessions={} agent_sessions={}",
                    report.profile_id,
                    report.profiles_imported,
                    report.workspaces_imported,
                    report.conversations_imported,
                    report.sessions_imported,
                    report.agent_sessions_imported
                );
            }
            for warning in &report.warnings {
                eprintln!("warning: {warning}");
            }
            if !report.validation.is_ok() {
                anyhow::bail!("validation failed: {}", report.validation.issues.join("; "));
            }
            Ok(())
        }
        DbCommand::Outbox { command } => {
            let ctx = AppContext::load(cli)?;
            let store = SqliteStore::open(&ctx.paths.runtime_db_file)
                .with_context(|| format!("open {}", ctx.paths.runtime_db_file.display()))?;
            match command {
                OutboxCommand::List { limit } => {
                    let entries = store
                        .dead_letters(*limit)
                        .await
                        .context("list dead letters")?;
                    if entries.is_empty() {
                        println!("outbox dead letters: none");
                    } else {
                        for entry in entries {
                            println!(
                                "dead-letter id={} destination={} attempts={} error={}",
                                entry.id,
                                entry.destination,
                                entry.attempts,
                                entry.last_error.as_deref().unwrap_or("-")
                            );
                        }
                    }
                }
                OutboxCommand::Retry { id } => {
                    let requeued = store
                        .requeue_dead_letter(id, chrono::Utc::now())
                        .await
                        .context("requeue dead letter")?;
                    if !requeued {
                        anyhow::bail!("no dead-letter outbox entry `{id}`");
                    }
                    println!("requeued dead-letter outbox entry `{id}`");
                }
                OutboxCommand::Purge { id } => {
                    let purged = store
                        .purge_dead_letters(id.as_deref())
                        .await
                        .context("purge dead letters")?;
                    println!("purged {purged} dead-letter outbox entry(ies)");
                }
            }
            Ok(())
        }
        DbCommand::Cleanup {
            dry_run,
            delete_audit,
        } => {
            let ctx = AppContext::load(cli)?;
            let policy = ctx
                .profile()
                .map(DurableCleanupPolicy::from_profile)
                .unwrap_or_default();
            let (session_cutoff, outbox_cutoff) = policy.cutoffs(chrono::Utc::now());
            if session_cutoff.is_none() && outbox_cutoff.is_none() {
                println!(
                    "cleanup disabled: set preferences.sessionRetentionDays or preferences.outboxAuditRetentionDays"
                );
                return Ok(());
            }
            let store = SqliteStore::open(&ctx.paths.runtime_db_file)
                .with_context(|| format!("open {}", ctx.paths.runtime_db_file.display()))?;
            let report = store
                .cleanup_before(session_cutoff, outbox_cutoff, *delete_audit, *dry_run)
                .await
                .context("durable cleanup")?;
            let prefix = if report.dry_run { "dry-run" } else { "cleaned" };
            println!(
                "{prefix}: sessions={} turns={} events={} interactions={} outbox={} audit_deleted={}",
                report.sessions,
                report.turns,
                report.events,
                report.interactions,
                report.outbox,
                report.audit_deleted
            );
            Ok(())
        }
        DbCommand::Rollback => {
            let ctx = AppContext::load(cli)?;
            let path = &ctx.paths.runtime_db_file;
            if !path.exists() {
                println!(
                    "no durable database at {}; nothing to remove",
                    path.display()
                );
                return Ok(());
            }
            std::fs::remove_file(path).with_context(|| format!("remove {}", path.display()))?;
            println!(
                "removed {}; legacy file-backed state was never modified and remains active",
                path.display()
            );
            Ok(())
        }
    }
}
