//! Durable runtime database maintenance commands.

use anyhow::Context as _;

use larkline_core::application::retention::DurableCleanupPolicy;
use larkline_core::ports::durable::{DurableMaintenancePort, OutboxRepository, TurnRepository};
use larkline_core::{AgentError, TurnId, TurnStatus};
use larkline_persistence::sqlite::{SqliteStore, import_legacy_state};

use crate::cli::{Cli, DbCommand, OutboxCommand, TurnOutcome, TurnsCommand};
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
            let (session_cutoff, outbox_cutoff, inbound_cutoff) =
                policy.cutoffs(chrono::Utc::now());
            if !policy.is_enabled() {
                println!(
                    "cleanup disabled: set preferences.sessionRetentionDays, preferences.outboxAuditRetentionDays or preferences.inboundDedupRetentionDays"
                );
                return Ok(());
            }
            let store = SqliteStore::open(&ctx.paths.runtime_db_file)
                .with_context(|| format!("open {}", ctx.paths.runtime_db_file.display()))?;
            let report = store
                .cleanup_before(
                    session_cutoff,
                    outbox_cutoff,
                    inbound_cutoff,
                    *delete_audit,
                    *dry_run,
                )
                .await
                .context("durable cleanup")?;
            let prefix = if report.dry_run { "dry-run" } else { "cleaned" };
            println!(
                "{prefix}: sessions={} top_level_sessions={} turns={} events={} messages={} interactions={} inbound={} outbox={} audit_deleted={} skipped_sessions={} orphan_rows_removed={}",
                report.sessions,
                report.top_level_sessions,
                report.turns,
                report.events,
                report.messages,
                report.interactions,
                report.inbound_messages,
                report.outbox,
                report.audit_deleted,
                report.skipped_sessions,
                report.orphan_rows_removed
            );
            Ok(())
        }
        DbCommand::Turns { command } => {
            let ctx = AppContext::load(cli)?;
            let store = SqliteStore::open(&ctx.paths.runtime_db_file)
                .with_context(|| format!("open {}", ctx.paths.runtime_db_file.display()))?;
            match command {
                TurnsCommand::List { status, limit } => {
                    let status = parse_turn_status(status)?;
                    let turns = store
                        .list_by_status(status, *limit)
                        .await
                        .context("list turns")?;
                    if turns.is_empty() {
                        println!("turns with status {status:?}: none");
                    } else {
                        for turn in turns {
                            println!(
                                "turn id={} status={:?} session={} agent_session={} sequence={} idempotency_key={} error={}",
                                turn.id.as_str(),
                                turn.status,
                                turn.session_id.as_str(),
                                turn.agent_session_id.as_str(),
                                turn.sequence,
                                turn.idempotency_key,
                                turn.error
                                    .as_ref()
                                    .map(|error| error.message.as_str())
                                    .unwrap_or("-")
                            );
                        }
                    }
                }
                TurnsCommand::Show { id } => {
                    let turn = TurnRepository::get(&store, &TurnId::new(id))
                        .await
                        .context("get turn")?
                        .ok_or_else(|| anyhow::anyhow!("turn `{id}` not found"))?;
                    println!(
                        "turn id={} status={:?} session={} agent_session={} sequence={} idempotency_key={} started_at={:?} completed_at={:?} error={}",
                        turn.id.as_str(),
                        turn.status,
                        turn.session_id.as_str(),
                        turn.agent_session_id.as_str(),
                        turn.sequence,
                        turn.idempotency_key,
                        turn.started_at,
                        turn.completed_at,
                        turn.error
                            .as_ref()
                            .map(|error| error.message.as_str())
                            .unwrap_or("-")
                    );
                }
                TurnsCommand::Resolve {
                    id,
                    outcome,
                    operator,
                    reason,
                } => {
                    let (next, error) = match outcome {
                        TurnOutcome::Failed => (
                            TurnStatus::Failed,
                            Some(AgentError::new(format!("reconciled failed: {reason}"))),
                        ),
                        TurnOutcome::Abandoned => (
                            TurnStatus::Cancelled,
                            Some(AgentError::new(format!("abandoned: {reason}"))),
                        ),
                        TurnOutcome::Reconciled => (TurnStatus::Completed, None),
                    };
                    if matches!(outcome, TurnOutcome::Reconciled) {
                        let final_id = format!("outbox-final-{id}");
                        if OutboxRepository::get(&store, &final_id)
                            .await
                            .context("check final reply outbox")?
                            .is_none()
                        {
                            anyhow::bail!(
                                "reconciled requires a final reply outbox entry (`{final_id}`); use failed or abandoned to close without a reply"
                            );
                        }
                    }
                    let resolved = store
                        .resolve_unknown(&TurnId::new(id), next, error.as_ref(), operator, reason)
                        .await
                        .context("resolve unknown turn")?;
                    if !resolved {
                        anyhow::bail!("no unknown turn `{id}` or transition rejected");
                    }
                    println!(
                        "resolved unknown turn `{id}` as {next:?} (operator={operator}, audit recorded)"
                    );
                }
                TurnsCommand::Audit { id } => {
                    let audits = store
                        .reconciliations(&TurnId::new(id))
                        .await
                        .context("list turn reconciliations")?;
                    if audits.is_empty() {
                        println!("turn `{id}` has no reconciliation audit rows");
                    } else {
                        for audit in audits {
                            println!(
                                "turn={} old={:?} new={:?} operator={} reason={} at={}",
                                audit.turn_id.as_str(),
                                audit.old_status,
                                audit.new_status,
                                audit.operator,
                                audit.reason,
                                audit.created_at
                            );
                        }
                    }
                }
            }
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

fn parse_turn_status(raw: &str) -> anyhow::Result<TurnStatus> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "created" => Ok(TurnStatus::Created),
        "queued" => Ok(TurnStatus::Queued),
        "starting" => Ok(TurnStatus::Starting),
        "running" => Ok(TurnStatus::Running),
        "waiting_for_permission" | "waiting-for-permission" => Ok(TurnStatus::WaitingForPermission),
        "waiting_for_user_input" | "waiting-for-user-input" => Ok(TurnStatus::WaitingForUserInput),
        "cancelling" => Ok(TurnStatus::Cancelling),
        "completed" => Ok(TurnStatus::Completed),
        "failed" => Ok(TurnStatus::Failed),
        "cancelled" => Ok(TurnStatus::Cancelled),
        "interrupted" => Ok(TurnStatus::Interrupted),
        "unknown" => Ok(TurnStatus::Unknown),
        other => anyhow::bail!("unknown turn status `{other}`"),
    }
}
