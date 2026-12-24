//! Durable runtime database maintenance commands.

use anyhow::Context as _;

use larkline_core::application::retention::DurableCleanupPolicy;
use larkline_core::domain::durable::OutboxStatus;
use larkline_core::ports::durable::{
    CleanupReport, DurableMaintenancePort, DurableTransactionPort, InteractionRepository,
    OutboxRepository, TurnRepository, TurnTransition,
};
use larkline_core::{AgentError, TurnId, TurnStatus};
use larkline_persistence::sqlite::{SqliteStore, import_legacy_state};

use crate::cli::{Cli, DbCommand, InteractionsCommand, OutboxCommand, TurnOutcome, TurnsCommand};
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
                OutboxCommand::List { limit, status } => {
                    if let Some(status) = status {
                        let filter = if status == "all" {
                            None
                        } else {
                            Some(parse_outbox_status(status)?)
                        };
                        let entries = store
                            .recent(filter, *limit)
                            .await
                            .context("list outbox entries")?;
                        if entries.is_empty() {
                            println!("outbox entries: none");
                        } else {
                            for entry in entries {
                                println!(
                                    "outbox id={} status={:?} destination={} attempts={} aggregate={} error={}",
                                    entry.id,
                                    entry.status,
                                    entry.destination,
                                    entry.attempts,
                                    entry.aggregate_id,
                                    entry.last_error.as_deref().unwrap_or("-")
                                );
                            }
                        }
                    } else {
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
                }
                OutboxCommand::Show { id } => {
                    let entry = OutboxRepository::get(&store, id)
                        .await
                        .context("get outbox entry")?
                        .ok_or_else(|| anyhow::anyhow!("outbox entry `{id}` not found"))?;
                    println!(
                        "outbox id={} status={:?} profile={} aggregate={} version={} destination={} attempts={} next_attempt_at={:?} last_error={} created_at={} sent_at={:?}",
                        entry.id,
                        entry.status,
                        entry.profile_id.as_str(),
                        entry.aggregate_id,
                        entry.aggregate_version,
                        entry.destination,
                        entry.attempts,
                        entry.next_attempt_at,
                        entry.last_error.as_deref().unwrap_or("-"),
                        entry.created_at,
                        entry.sent_at
                    );
                    println!(
                        "payload: {}",
                        serde_json::to_string(&entry.payload).context("encode outbox payload")?
                    );
                }
                OutboxCommand::Retry {
                    id,
                    operator,
                    reason,
                } => {
                    let requeued = store
                        .requeue_dead_letter(id, chrono::Utc::now())
                        .await
                        .context("requeue dead letter")?;
                    if !requeued {
                        anyhow::bail!("no dead-letter outbox entry `{id}`");
                    }
                    store
                        .record_outbox_operation(id, "retry", operator, reason)
                        .context("record outbox retry audit")?;
                    println!(
                        "requeued dead-letter outbox entry `{id}` (operator={operator}, audit recorded)"
                    );
                }
                OutboxCommand::Purge {
                    id,
                    operator,
                    reason,
                } => {
                    let purged = store
                        .purge_dead_letters(id.as_deref())
                        .await
                        .context("purge dead letters")?;
                    let audit_id = id.as_deref().unwrap_or("*");
                    store
                        .record_outbox_operation(
                            audit_id,
                            "purge",
                            operator,
                            &format!("{reason} (purged={purged})"),
                        )
                        .context("record outbox purge audit")?;
                    println!("purged {purged} dead-letter outbox entry(ies)");
                }
                OutboxCommand::Audit { id } => {
                    let rows = store
                        .outbox_operations(id)
                        .context("list outbox operations")?;
                    if rows.is_empty() {
                        println!("outbox `{id}` has no operator audit rows");
                    } else {
                        for row in rows {
                            println!(
                                "outbox={id} action={} operator={} reason={} at={}",
                                row.action, row.operator, row.reason, row.created_at
                            );
                        }
                    }
                }
            }
            Ok(())
        }
        DbCommand::Interactions { command } => {
            let ctx = AppContext::load(cli)?;
            let store = SqliteStore::open(&ctx.paths.runtime_db_file)
                .with_context(|| format!("open {}", ctx.paths.runtime_db_file.display()))?;
            match command {
                InteractionsCommand::List {
                    limit,
                    all,
                    status,
                    since,
                    offset,
                } => {
                    let filtered = *all || status.is_some() || since.is_some() || *offset > 0;
                    let interactions = if filtered {
                        let parsed_status = status
                            .as_deref()
                            .map(parse_interaction_status)
                            .transpose()?;
                        let parsed_since = since
                            .as_deref()
                            .map(|raw| {
                                chrono::DateTime::parse_from_rfc3339(raw)
                                    .map(|value| value.with_timezone(&chrono::Utc))
                                    .with_context(|| format!("parse --since `{raw}`"))
                            })
                            .transpose()?;
                        InteractionRepository::list_filtered(
                            &store,
                            parsed_status,
                            parsed_since,
                            *limit,
                            *offset,
                        )
                        .await
                        .context("list interactions")?
                    } else {
                        let mut interactions = InteractionRepository::list_pending(&store)
                            .await
                            .context("list pending interactions")?;
                        interactions.truncate(*limit);
                        interactions
                    };
                    if interactions.is_empty() {
                        println!("interactions: none");
                    } else {
                        for interaction in interactions {
                            println!(
                                "interaction id={} status={:?} turn={} session={} requested_at={} expires_at={:?} responded_at={:?} kind={}",
                                interaction.id.as_str(),
                                interaction.status,
                                interaction.turn_id.as_str(),
                                interaction.session_id.as_str(),
                                interaction.requested_at,
                                interaction.expires_at,
                                interaction.responded_at,
                                match &interaction.payload {
                                    larkline_kernel::domain::InteractionPayload::Permission(_) =>
                                        "permission",
                                    larkline_kernel::domain::InteractionPayload::Question(_) =>
                                        "question",
                                }
                            );
                        }
                    }
                }
                InteractionsCommand::Show { id } => {
                    let interaction = InteractionRepository::get(
                        &store,
                        &larkline_kernel::domain::InteractionId::new(id),
                    )
                    .await
                    .context("get interaction")?
                    .ok_or_else(|| anyhow::anyhow!("interaction `{id}` not found"))?;
                    println!(
                        "interaction id={} status={:?} turn={} session={} agent_session={} provider={} requested_at={} expires_at={:?} responded_at={:?} responder={}",
                        interaction.id.as_str(),
                        interaction.status,
                        interaction.turn_id.as_str(),
                        interaction.session_id.as_str(),
                        interaction.agent_session_id.as_str(),
                        interaction.provider_id.as_str(),
                        interaction.requested_at,
                        interaction.expires_at,
                        interaction.responded_at,
                        interaction.responder_user_id.as_deref().unwrap_or("-")
                    );
                    println!(
                        "payload: {}",
                        serde_json::to_string(&interaction.payload)
                            .context("encode interaction payload")?
                    );
                    if let Some(response) = interaction.response.as_ref() {
                        println!(
                            "response: {}",
                            serde_json::to_string(response)
                                .context("encode interaction response")?
                        );
                    }
                }
                InteractionsCommand::Cancel {
                    id,
                    operator,
                    reason,
                } => {
                    use larkline_kernel::domain::{
                        InteractionId, InteractionResponse, InteractionStatus,
                    };
                    let interaction_id = InteractionId::new(id);
                    let interaction = InteractionRepository::get(&store, &interaction_id)
                        .await
                        .context("get interaction")?
                        .ok_or_else(|| anyhow::anyhow!("interaction `{id}` not found"))?;
                    if interaction.status.is_terminal() {
                        anyhow::bail!("interaction `{id}` is already {:?}", interaction.status);
                    }
                    let turn = TurnRepository::get(&store, &interaction.turn_id)
                        .await
                        .context("get interaction turn")?
                        .ok_or_else(|| {
                            anyhow::anyhow!("turn `{}` not found", interaction.turn_id.as_str())
                        })?;
                    let transition = match turn.status {
                        TurnStatus::WaitingForPermission | TurnStatus::WaitingForUserInput => {
                            Some(TurnTransition {
                                turn_id: turn.id.clone(),
                                expected: turn.status,
                                next: TurnStatus::Running,
                                error: None,
                            })
                        }
                        _ => None,
                    };
                    let response = InteractionResponse::Cancelled {
                        reason: format!("cancelled by {operator}: {reason}"),
                    };
                    let result = store
                        .resolve_interaction_with_turn_transition(
                            &interaction_id,
                            InteractionStatus::Cancelled,
                            Some(operator),
                            Some(&response),
                            chrono::Utc::now(),
                            transition.as_ref(),
                        )
                        .await
                        .context("cancel interaction")?;
                    if !result.changed {
                        anyhow::bail!("interaction `{id}` could not be cancelled");
                    }
                    let old_status = format!("{:?}", interaction.status).to_lowercase();
                    store
                        .record_interaction_operation(
                            id,
                            "cancel",
                            operator,
                            reason,
                            Some(&old_status),
                            Some("cancelled"),
                        )
                        .context("record interaction cancel audit")?;
                    println!(
                        "cancelled interaction `{id}` (operator={operator}, turn_updated={})",
                        result.turn_updated
                    );
                }
                InteractionsCommand::Audit { id } => {
                    let rows = store
                        .interaction_operations(id)
                        .context("list interaction operations")?;
                    if rows.is_empty() {
                        println!("interaction `{id}` has no operator audit rows");
                    } else {
                        for row in rows {
                            println!(
                                "interaction={id} action={} operator={} reason={} old={} new={} at={}",
                                row.action,
                                row.operator,
                                row.reason,
                                row.old_status.as_deref().unwrap_or("-"),
                                row.new_status.as_deref().unwrap_or("-"),
                                row.created_at
                            );
                        }
                    }
                }
            }
            Ok(())
        }
        DbCommand::Cleanup {
            dry_run,
            delete_audit,
            all_profiles,
        } => {
            let ctx = AppContext::load(cli)?;
            if *all_profiles {
                let mut profiles: std::collections::BTreeSet<String> =
                    ctx.root.profiles.keys().cloned().collect();
                profiles.insert(ctx.profile_name().to_string());
                if let Ok(entries) = std::fs::read_dir(ctx.root_dir.join("profiles")) {
                    for entry in entries.flatten() {
                        if entry.path().is_dir()
                            && let Ok(name) = entry.file_name().into_string()
                        {
                            profiles.insert(name);
                        }
                    }
                }
                for profile in profiles {
                    let paths = larkline_persistence::paths::AppPaths::resolve(
                        ctx.root_dir.clone(),
                        &profile,
                    )?;
                    if !paths.runtime_db_file.exists() {
                        println!("profile {profile}: skipped (no durable database)");
                        continue;
                    }
                    let store = SqliteStore::open(&paths.runtime_db_file)?;
                    let profile_config = ctx.root.profile(&profile).cloned().or_else(|| {
                        store
                            .list_profile_configs()
                            .ok()?
                            .into_iter()
                            .find(|record| record.id == profile)
                            .and_then(|record| serde_json::from_value(record.config).ok())
                    });
                    let policy = profile_config
                        .as_ref()
                        .map(DurableCleanupPolicy::from_profile)
                        .unwrap_or_default();
                    if !policy.is_enabled() {
                        println!("profile {profile}: cleanup disabled");
                        continue;
                    }
                    match cleanup_store(&store, &policy, *delete_audit, *dry_run).await? {
                        Some(report) => print_cleanup(Some(&profile), &report),
                        None => {
                            println!("profile {profile}: skipped (maintenance lease held)")
                        }
                    }
                }
                return Ok(());
            }
            let policy = ctx
                .profile()
                .map(DurableCleanupPolicy::from_profile)
                .unwrap_or_default();
            if !policy.is_enabled() {
                println!(
                    "cleanup disabled: set preferences.sessionRetentionDays, preferences.outboxAuditRetentionDays or preferences.inboundDedupRetentionDays"
                );
                return Ok(());
            }
            let store = SqliteStore::open(&ctx.paths.runtime_db_file)
                .with_context(|| format!("open {}", ctx.paths.runtime_db_file.display()))?;
            match cleanup_store(&store, &policy, *delete_audit, *dry_run).await? {
                Some(report) => print_cleanup(None, &report),
                None => println!("cleanup skipped: maintenance lease held"),
            }
            Ok(())
        }
        DbCommand::Verify => {
            let ctx = AppContext::load(cli)?;
            let store = SqliteStore::open(&ctx.paths.runtime_db_file)
                .with_context(|| format!("open {}", ctx.paths.runtime_db_file.display()))?;
            let report = store
                .verify_integrity_sync()
                .context("verify durable store")?;
            println!(
                "verify: ok={} schema_ok={} schema={}/{} missing={} missing_indexes={} quick_check_ok={} quick_check={} orphan_events={} orphan_turns={} orphan_messages={} orphan_interactions={} orphan_turn_origins={} orphan_turn_reconciliations={} orphan_turn_final_replies={} orphan_outbox_operations={} orphan_interaction_operations={}",
                report.is_ok(),
                report.schema_ok,
                report.schema_version,
                report.expected_schema_version,
                if report.missing_tables.is_empty() {
                    "-".to_string()
                } else {
                    report.missing_tables.join(",")
                },
                if report.missing_indexes.is_empty() {
                    "-".to_string()
                } else {
                    report.missing_indexes.join(",")
                },
                report.quick_check_ok,
                report.quick_check,
                report.orphan_events,
                report.orphan_turns,
                report.orphan_messages,
                report.orphan_interactions,
                report.orphan_turn_origins,
                report.orphan_turn_reconciliations,
                report.orphan_turn_final_replies,
                report.orphan_outbox_operations,
                report.orphan_interaction_operations
            );
            if !report.is_ok() {
                anyhow::bail!("durable store integrity check failed");
            }
            Ok(())
        }
        DbCommand::Repair { dry_run, vacuum } => {
            let ctx = AppContext::load(cli)?;
            let store = SqliteStore::open(&ctx.paths.runtime_db_file)
                .with_context(|| format!("open {}", ctx.paths.runtime_db_file.display()))?;
            let owner = format!("cli-repair-{}", std::process::id());
            let leased = if *dry_run {
                false
            } else {
                if !store
                    .acquire_maintenance_lease(&owner, 300)
                    .await
                    .context("acquire maintenance lease")?
                {
                    anyhow::bail!("maintenance lease is held by another process/task");
                }
                true
            };
            let outcome = (|| -> anyhow::Result<()> {
                let before = store
                    .verify_integrity_sync()
                    .context("verify durable store")?;
                let report = store
                    .repair_integrity_sync(*dry_run)
                    .context("repair durable store")?;
                println!(
                    "repair: dry_run={} orphan_rows_removed={} indexes_restored={} analyze_done={} orphans_before={} missing_indexes_before={}",
                    report.dry_run,
                    report.orphan_rows_removed,
                    report.indexes_restored,
                    report.analyze_done,
                    before.orphan_total(),
                    before.missing_indexes.len()
                );
                if !dry_run {
                    let checkpoint = store
                        .wal_checkpoint_sync()
                        .context("checkpoint durable store WAL");
                    let vacuum_result = if *vacuum {
                        Some(store.vacuum_sync().context("vacuum durable store"))
                    } else {
                        None
                    };
                    let after = store
                        .verify_integrity_sync()
                        .context("verify repaired durable store")?;
                    println!(
                        "repair verify: ok={} orphans={} missing_indexes={} wal_checkpoint={} vacuum={}",
                        after.is_ok(),
                        after.orphan_total(),
                        after.missing_indexes.len(),
                        if checkpoint.is_ok() { "ok" } else { "error" },
                        match &vacuum_result {
                            Some(Ok(())) => "ok",
                            Some(Err(_)) => "error",
                            None => "skipped",
                        }
                    );
                    if let Some(result) = vacuum_result {
                        result?;
                    }
                    if !after.is_ok() {
                        anyhow::bail!("durable store still fails integrity check after repair");
                    }
                }
                Ok(())
            })();
            if leased {
                let _ = store.release_maintenance_lease(&owner).await;
            }
            outcome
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

async fn cleanup_store(
    store: &SqliteStore,
    policy: &DurableCleanupPolicy,
    delete_audit: bool,
    dry_run: bool,
) -> anyhow::Result<Option<CleanupReport>> {
    let owner = format!("cli-{}", std::process::id());
    if !dry_run
        && !store
            .acquire_maintenance_lease(&owner, 300)
            .await
            .context("acquire maintenance lease")?
    {
        return Ok(None);
    }
    let (session_cutoff, outbox_cutoff, inbound_cutoff) = policy.cutoffs(chrono::Utc::now());
    let result = store
        .cleanup_before(
            session_cutoff,
            outbox_cutoff,
            inbound_cutoff,
            delete_audit,
            dry_run,
        )
        .await;
    if !dry_run {
        let _ = store.release_maintenance_lease(&owner).await;
        let summary = match &result {
            Ok(report) => format!(
                "deleted={} sessions={} turns={} events={} messages={} outbox={}",
                report.sessions
                    + report.top_level_sessions
                    + report.turns
                    + report.events
                    + report.messages
                    + report.interactions
                    + report.inbound_messages
                    + report.outbox
                    + report.outbox_operations
                    + report.turn_origins
                    + report.turn_reconciliations
                    + report.turn_final_replies
                    + report.orphan_rows_removed,
                report.sessions,
                report.turns,
                report.events,
                report.messages,
                report.outbox
            ),
            Err(error) => format!("failed: {error}"),
        };
        let _ = store
            .record_maintenance_result(result.is_ok(), &summary)
            .await;
    }
    result.map(Some).context("durable cleanup")
}

fn print_cleanup(profile: Option<&str>, report: &CleanupReport) {
    let prefix = if report.dry_run { "dry-run" } else { "cleaned" };
    let label = profile
        .map(|profile| format!("profile {profile}: "))
        .unwrap_or_default();
    println!(
        "{label}{prefix}: sessions={} top_level_sessions={} turns={} events={} messages={} interactions={} inbound={} outbox={} outbox_operations={} turn_origins={} turn_reconciliations={} turn_final_replies={} audit_deleted={} skipped_sessions={} orphan_rows_removed={}",
        report.sessions,
        report.top_level_sessions,
        report.turns,
        report.events,
        report.messages,
        report.interactions,
        report.inbound_messages,
        report.outbox,
        report.outbox_operations,
        report.turn_origins,
        report.turn_reconciliations,
        report.turn_final_replies,
        report.audit_deleted,
        report.skipped_sessions,
        report.orphan_rows_removed
    );
}

fn parse_outbox_status(raw: &str) -> anyhow::Result<OutboxStatus> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "pending" => Ok(OutboxStatus::Pending),
        "sending" => Ok(OutboxStatus::Sending),
        "retry" => Ok(OutboxStatus::Retry),
        "sent" => Ok(OutboxStatus::Sent),
        "dead_letter" | "dead-letter" => Ok(OutboxStatus::DeadLetter),
        other => anyhow::bail!("unknown outbox status `{other}`"),
    }
}

fn parse_interaction_status(
    raw: &str,
) -> anyhow::Result<larkline_kernel::domain::InteractionStatus> {
    use larkline_kernel::domain::InteractionStatus;
    Ok(match raw.to_ascii_lowercase().as_str() {
        "pending" => InteractionStatus::Pending,
        "resolving" => InteractionStatus::Resolving,
        "responded" => InteractionStatus::Responded,
        "cancelled" => InteractionStatus::Cancelled,
        "expired" => InteractionStatus::Expired,
        other => anyhow::bail!(
            "unknown interaction status `{other}` (expected pending, resolving, responded, cancelled, expired)"
        ),
    })
}
