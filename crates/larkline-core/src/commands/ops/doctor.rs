use super::*;
// ---------------------------------------------------------------------------
// /doctor
// ---------------------------------------------------------------------------

pub(crate) async fn handle_doctor(
    bridge: &Arc<CoreRuntime>,
    message: &InboundMessage,
    args: &str,
) -> CommandOutcome {
    let profile = bridge.live_profile();
    let scope = scope_key(message);
    let locale = bridge.localizer_for_scope(&scope).await;
    let effective = bridge.resolve_effective_settings(&scope, false).await;
    let availability = bridge.agent_registry().availability(effective.agent).await;
    let stored_session_id = bridge
        .sessions
        .raw(&scope)
        .await
        .ok()
        .flatten()
        .and_then(|entry| entry.session_id);
    let capabilities = bridge
        .agent_registry()
        .capabilities(effective.agent, Some(effective.cwd.as_path()), locale)
        .await;
    let snapshot = bridge
        .agent_registry()
        .runtime_snapshot(
            effective.agent,
            Some(effective.cwd.as_path()),
            stored_session_id.as_deref(),
        )
        .await;
    let runtime_health = bridge.agent_registry().runtime_health();
    let active_runtimes = runtime_health
        .iter()
        .filter(|health| health.process_alive)
        .count();
    let active_sessions: usize = runtime_health
        .iter()
        .map(|health| health.active_sessions)
        .sum();
    let runtime_health_line = format!(
        "runtimes: {} active, {} inactive · sessions={}",
        active_runtimes,
        runtime_health.len().saturating_sub(active_runtimes),
        active_sessions
    );
    let durable_line = match bridge.durable_diagnostics().await {
        Ok(diagnostics) => {
            let unknown_ids = if diagnostics.unknown_turn_reasons.is_empty() {
                "-".to_string()
            } else {
                diagnostics.unknown_turn_reasons.join(",")
            };
            let dead_recent = if diagnostics.dead_letter_recent.is_empty() {
                "-".to_string()
            } else {
                diagnostics.dead_letter_recent.join(" | ")
            };
            let outbox_age = diagnostics
                .oldest_outbox_age_secs
                .map(|age| format!("{age}s"))
                .unwrap_or_else(|| "-".to_string());
            let interaction_age = diagnostics
                .oldest_interaction_age_secs
                .map(|age| format!("{age}s"))
                .unwrap_or_else(|| "-".to_string());
            let maintenance = &diagnostics.maintenance;
            let maintenance_label = if maintenance.tasks.is_empty() {
                "never".to_string()
            } else {
                maintenance
                    .tasks
                    .iter()
                    .map(|task| {
                        format!(
                            "{}:at={} ok={} ms={} summary={}",
                            task.task,
                            task.last_run_at.as_deref().unwrap_or("-"),
                            task.last_success.unwrap_or(false),
                            task.duration_ms
                                .map(|ms| ms.to_string())
                                .unwrap_or_else(|| "-".to_string()),
                            task.last_summary.as_deref().unwrap_or("-")
                        )
                    })
                    .collect::<Vec<_>>()
                    .join(",")
            };
            let lease_label = match (
                maintenance.lease_owner.as_deref(),
                maintenance.lease_until.as_deref(),
            ) {
                (Some(owner), Some(until)) => format!(" lease={owner}@{until}"),
                (Some(owner), None) => format!(" lease={owner}"),
                _ => String::new(),
            };
            format!(
                "durable: outbox pending={} · dead_letter={} · interactions pending={} · unknown turns={} · oldest_outbox={} · oldest_interaction={} · dead_letter_recent={} · unknown_ids={} · maintenance={maintenance_label} · storage=db={}B wal={}B pages={}x{} free={} mode={}{lease_label}",
                diagnostics.outbox_pending,
                diagnostics.outbox_dead_letters,
                diagnostics.interactions_pending,
                diagnostics.turns_unknown,
                outbox_age,
                interaction_age,
                dead_recent,
                unknown_ids,
                maintenance.database_bytes,
                maintenance.wal_bytes,
                maintenance.page_count,
                maintenance.page_size,
                maintenance.freelist_count,
                maintenance.journal_mode
            )
        }
        Err(error) => format!("durable: diagnostics unavailable ({error})"),
    };

    let retention_policy = bridge.event_retention_policy();
    let retention_status = bridge.retention_status();
    let retention_line = if !retention_policy.is_enabled() {
        "retention: disabled".to_string()
    } else if let Some(error) = retention_status.last_error.as_deref() {
        format!(
            "retention: {} day(s) · last prune failed ({})",
            retention_policy.days, error
        )
    } else if let Some(pruned) = retention_status.last_pruned_events {
        format!(
            "retention: {} day(s) · last pruned={}",
            retention_policy.days, pruned
        )
    } else {
        format!(
            "retention: {} day(s) · last run: not yet",
            retention_policy.days
        )
    };

    let cleanup_policy = bridge.durable_cleanup_policy();
    let cleanup_policy_label = format!(
        "{}d/{}d/{}d max_batch={} startup={}",
        cleanup_policy.session_days,
        cleanup_policy.outbox_days,
        cleanup_policy.inbound_days,
        cleanup_policy.max_batch,
        cleanup_policy.on_startup
    );
    let cleanup_last_at = retention_status
        .last_cleanup_at
        .map(|at| at.to_rfc3339())
        .unwrap_or_else(|| "-".to_string());
    let cleanup_line = if !cleanup_policy.is_enabled() {
        format!("cleanup: disabled (policy={cleanup_policy_label})")
    } else if let Some(error) = retention_status.last_cleanup_error.as_deref() {
        format!(
            "cleanup: last failed ({error}) · policy={cleanup_policy_label} · last_at={cleanup_last_at}"
        )
    } else if let Some(skip) = retention_status.last_cleanup_skip {
        format!(
            "cleanup: skipped ({skip}) · policy={cleanup_policy_label} · last_at={cleanup_last_at}"
        )
    } else if let Some(report) = retention_status.last_cleanup {
        format!(
            "cleanup: policy={cleanup_policy_label} · last_at={cleanup_last_at} · sessions={} top={} turns={} events={} messages={} interactions={} inbound={} outbox={} outbox_ops={} interaction_ops={} skipped_sessions={} orphans_removed={}",
            report.sessions,
            report.top_level_sessions,
            report.turns,
            report.events,
            report.messages,
            report.interactions,
            report.inbound_messages,
            report.outbox,
            report.outbox_operations,
            report.interaction_operations,
            report.skipped_sessions,
            report.orphan_rows_removed
        )
    } else {
        format!("cleanup: policy={cleanup_policy_label} · last run: not yet")
    };

    let echo_requested = args.split_whitespace().any(|arg| arg == "echo");
    let echo_line = if echo_requested {
        match tokio::time::timeout(
            std::time::Duration::from_secs(15),
            bridge.probe_agent_echo(effective.agent, &effective.cwd, &profile),
        )
        .await
        {
            Ok(Ok(answer)) => {
                let summary: String = answer
                    .trim()
                    .chars()
                    .map(|ch| if ch == '\n' || ch == '\r' { ' ' } else { ch })
                    .take(60)
                    .collect();
                format!(
                    "agent echo check: ok ({})",
                    if summary.is_empty() {
                        "empty response"
                    } else {
                        &summary
                    }
                )
            }
            Ok(Err(error)) => format!("agent echo check: failed ({})", error.message),
            Err(_) => "agent echo check: failed (timeout after 15s)".to_string(),
        }
    } else {
        "agent echo check: not run (use `/doctor echo` for opt-in probe)".to_string()
    };

    let workspace = format!(
        "workspace: {} ({})",
        effective.cwd.display(),
        if effective.cwd.is_dir() {
            "ok"
        } else {
            "missing"
        }
    );
    let workspace_default = if profile_default_workspace(&profile).is_some() {
        "set"
    } else {
        "missing"
    };
    let app = match profile.app() {
        Some(app) => format!("app id: {} (tenant: {})", app.id, tenant_label(app.tenant)),
        None => format!(
            "app id: {}",
            locale.t("commands.settings.not_configured", &[])
        ),
    };
    let not_set = locale.t("commands.settings.not_set", &[]);
    let keystore = bridge.profile_repo.keystore_status();
    let owner = bridge.owner_state().await;
    let limiter = bridge.run_limiter();
    let not_probed = locale.t("commands.ops.not_probed", &[]);
    let follow_default = locale.t("commands.agent.follow_default", &[]);
    let none = locale.t("commands.agent.none", &[]);
    let agent_binary = if availability.available {
        format!(
            "agent binary: {} (found)",
            availability
                .binary
                .as_deref()
                .map(|path| path.display().to_string())
                .unwrap_or_else(|| "(default)".to_string())
        )
    } else {
        format!(
            "agent binary: (missing) {}",
            availability.reason.as_deref().unwrap_or("unavailable")
        )
    };

    CommandOutcome::reply(
        [
            "self-check: ok".to_string(),
            format!("profile: {}", bridge.profile_name),
            format!(
                "agent: {} ({})",
                effective.agent.display_name(),
                agent_kind_label(effective.agent)
            ),
            format!(
                "agent available: {}",
                if availability.available { "yes" } else { "no" }
            ),
            format!(
                "project: {}",
                effective.project_name.as_deref().unwrap_or(&not_set)
            ),
            app,
            secret_status(&profile).to_string(),
            format!(
                "keystore: {} ({})",
                if keystore.exists {
                    "present"
                } else {
                    "missing"
                },
                keystore.secrets_file.display()
            ),
            agent_binary,
            format!(
                "agent version: {} · provider cache age={}",
                snapshot.version.as_deref().unwrap_or(&not_probed),
                bridge
                    .agent_registry()
                    .snapshot_cache_age_secs(effective.agent)
                    .map(|age| format!("{age}s"))
                    .unwrap_or_else(|| "unavailable".to_string())
            ),
            format!(
                "runtime: {}",
                runtime_status_label(locale, snapshot.runtime_started)
            ),
            format!(
                "session: {} (cwd: {})",
                stored_session_id
                    .as_deref()
                    .map(short_session_id)
                    .unwrap_or_else(|| none.clone()),
                short_path_label(&effective.cwd, 60)
            ),
            format!(
                "model/effort: {} / {}",
                effective.model.as_deref().unwrap_or(&follow_default),
                effective.effort.as_deref().unwrap_or(&follow_default)
            ),
            format!(
                "model options: {}",
                format_options(&capabilities.models, locale)
            ),
            format!(
                "effort options: {}",
                format_options(&capabilities.efforts, locale)
            ),
            format!(
                "config options: {}",
                config_options_label(locale, &snapshot)
            ),
            workspace,
            format!("workspace default: {workspace_default}"),
            "admin: yes".to_string(),
            format!(
                "owner API: {} owner={}",
                owner.state.as_str(),
                if owner.owner_id.is_some() {
                    "present"
                } else {
                    "missing"
                }
            ),
            format!("run slots: {}/{} active", limiter.active(), limiter.cap()),
            runtime_health_line,
            durable_line,
            retention_line,
            cleanup_line,
            bridge.metrics.format_line(),
            match bridge.connection_status() {
                Some(status) => format!(
                    "connection: {} (reconnect attempts: {})",
                    status.state, status.reconnect_attempts
                ),
                None => "connection: unknown (host did not report a status)".to_string(),
            },
            echo_line,
        ]
        .join("\n"),
    )
}
