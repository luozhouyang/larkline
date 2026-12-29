use super::*;

pub(crate) async fn handle_account(bridge: &Arc<CoreRuntime>, args: &str) -> CommandOutcome {
    match parse_account(args) {
        AccountCommand::Show => {
            let profile = bridge.live_profile();
            let app = profile.app();
            let app_id = app.map(|app| app.id.as_str()).unwrap_or("(未配置)");
            let app_id = if app_id == "(未配置)" {
                app_id.to_string()
            } else {
                format!("`{}`", mask_app_id(app_id))
            };
            let tenant = app
                .map(|app| tenant_label(app.tenant))
                .unwrap_or("(未配置)");
            CommandOutcome::reply(format!(
                "📋 当前应用\n\
                 App ID: {app_id}\n\
                 Bot 名: {}\n\
                 Tenant: {tenant}\n\
                 profile: {}",
                bridge.bot_name.as_deref().unwrap_or("(未知)"),
                bridge.profile_name,
            ))
        }
        AccountCommand::Change => CommandOutcome::reply(ACCOUNT_CHANGE_GUIDANCE),
        AccountCommand::Usage => CommandOutcome::reply("用法：`/account` 或 `/account change`"),
    }
}

/// Mask an app id the way `src/card/account-cards.ts` does.
pub fn mask_app_id(id: &str) -> String {
    let chars: Vec<char> = id.chars().collect();
    if chars.len() < 12 {
        return id.to_string();
    }
    let prefix: String = chars.iter().take(13).collect();
    let suffix: String = chars.iter().skip(chars.len() - 2).collect();
    format!("{prefix}****{suffix}")
}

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
        .capabilities(effective.agent, Some(effective.cwd.as_path()))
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
        None => "app id: (未配置)".to_string(),
    };
    let keystore = bridge.profile_repo.keystore_status();
    let owner = bridge.owner_state().await;
    let limiter = bridge.run_limiter();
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
                effective.project_name.as_deref().unwrap_or("(未设置)")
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
                snapshot.version.as_deref().unwrap_or("未探测"),
                bridge
                    .agent_registry()
                    .snapshot_cache_age_secs(effective.agent)
                    .map(|age| format!("{age}s"))
                    .unwrap_or_else(|| "unavailable".to_string())
            ),
            format!(
                "runtime: {}",
                runtime_status_label(snapshot.runtime_started)
            ),
            format!(
                "session: {} (cwd: {})",
                stored_session_id
                    .as_deref()
                    .map(short_session_id)
                    .unwrap_or_else(|| "(无)".to_string()),
                short_path_label(&effective.cwd, 60)
            ),
            format!(
                "model/effort: {} / {}",
                effective.model.as_deref().unwrap_or("跟随默认"),
                effective.effort.as_deref().unwrap_or("跟随默认")
            ),
            format!("model options: {}", format_options(&capabilities.models)),
            format!("effort options: {}", format_options(&capabilities.efforts)),
            format!("config options: {}", config_options_label(&snapshot)),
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

// ---------------------------------------------------------------------------
// /exit and /reconnect — process control guidance
// ---------------------------------------------------------------------------

pub(crate) fn handle_exit(args: &str) -> CommandOutcome {
    match parse_exit_target(args) {
        None => CommandOutcome::reply(format!("用法：`/exit <id|#>`\n\n{EXIT_UNAVAILABLE}")),
        Some(target) => CommandOutcome::reply(format!(
            "⚠️ 当前构建不能从聊天内关闭进程 `{target}`。\n\
             请在工作机上执行 `larkline kill {target}`（先用 `larkline ps` 查看），\
             或 `larkline stop` 停止托管服务。"
        )),
    }
}

/// Pure `/reconnect` parser. `--wait` exists in the TS command; the request
/// is asynchronous, so the flag only changes the wording.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ReconnectRequest {
    pub wait: bool,
}

pub fn parse_reconnect(args: &str) -> ReconnectRequest {
    ReconnectRequest {
        wait: args.split_whitespace().any(|token| token == "--wait"),
    }
}

pub(crate) fn handle_reconnect(bridge: &Arc<CoreRuntime>, args: &str) -> CommandOutcome {
    let request = parse_reconnect(args);
    if bridge.request_reconnect() {
        let mut reply = String::from("已请求重连: 正在断开当前 WebSocket 并重新连接。");
        if request.wait {
            reply.push_str("\n（`--wait` 不阻塞本轮命令；请稍后用 `/doctor` 查看连接状态。）");
        }
        return CommandOutcome::reply(reply);
    }
    let mut reply = String::from(RECONNECT_UNAVAILABLE);
    if request.wait {
        reply.push_str("\n（`--wait` 在当前宿主中不生效：没有连接控制接口。）");
    }
    CommandOutcome::reply(reply)
}

// ---------------------------------------------------------------------------
// /ps
// ---------------------------------------------------------------------------

pub(crate) fn handle_ps(bridge: &Arc<CoreRuntime>) -> CommandOutcome {
    let active = bridge.active_scope_list();
    let queued = bridge.queued_scope_list();
    let queue: BTreeMap<&str, usize> = queued
        .iter()
        .map(|(scope, count)| (scope.as_str(), *count))
        .collect();
    let limiter = bridge.run_limiter();
    let profile = bridge.profile_name.clone();

    let mut lines = vec![
        format!("🧭 Bridge 运行状态（profile: {profile}）"),
        String::new(),
        format!("运行槽：{}/{} active", limiter.active(), limiter.cap()),
        bridge.metrics.format_line(),
    ];

    if active.is_empty() && queued.is_empty() {
        lines.push("当前没有正在运行或排队的任务。".to_string());
    } else if !active.is_empty() {
        lines.push(String::new());
        lines.push("活动运行：".to_string());
        for scope in &active {
            lines.push(format!(
                "- `{scope}`（排队 {} 条）",
                queue.get(scope.as_str()).copied().unwrap_or(0)
            ));
        }
    }

    let idle: Vec<&(String, usize)> = queued
        .iter()
        .filter(|(scope, _)| !active.iter().any(|active_scope| active_scope == scope))
        .collect();
    if !idle.is_empty() {
        lines.push(String::new());
        lines.push("排队中（尚未运行）：".to_string());
        for (scope, count) in idle {
            lines.push(format!("- `{scope}`：{count} 条"));
        }
    }

    lines.push(String::new());
    lines.push("用 `/stop <scope>` 中断指定运行（需管理员）。".to_string());
    lines.push(
        "本构建不支持从聊天内关闭进程；请在工作机执行 `larkline ps` / `larkline kill <id|#>`。"
            .to_string(),
    );
    CommandOutcome::reply(lines.join("\n"))
}

// ---------------------------------------------------------------------------
// /invite and /remove — access lists
// ---------------------------------------------------------------------------
