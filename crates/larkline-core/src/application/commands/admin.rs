use super::*;

pub(super) async fn handle_account(bridge: &Arc<CoreRuntime>, args: &str) -> CommandOutcome {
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

pub(super) async fn handle_doctor(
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

pub(super) fn handle_exit(args: &str) -> CommandOutcome {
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

pub(super) fn handle_reconnect(bridge: &Arc<CoreRuntime>, args: &str) -> CommandOutcome {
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

pub(super) fn handle_ps(bridge: &Arc<CoreRuntime>) -> CommandOutcome {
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

/// Human-visible mentions on a message, excluding the bot itself.
pub(super) fn mention_targets(message: &InboundMessage) -> Vec<CommandTarget> {
    message
        .mentions
        .iter()
        .filter(|mention| mention.mentioned_type != MessageSenderType::Bot)
        .filter_map(|mention| {
            normalize_target_id(&mention.open_id).map(|open_id| CommandTarget {
                open_id,
                name: mention.name.clone().filter(|name| !name.trim().is_empty()),
            })
        })
        .collect()
}

pub(super) async fn handle_invite(
    bridge: &Arc<CoreRuntime>,
    message: &InboundMessage,
    args: &str,
) -> CommandOutcome {
    match parse_invite(args, mention_targets(message)) {
        InviteCommand::AllGroups => CommandOutcome::reply(INVITE_ALL_GROUPS_UNAVAILABLE),
        InviteCommand::Usage => CommandOutcome::reply(INVITE_USAGE),
        InviteCommand::Group => invite_current_group(bridge, message).await,
        InviteCommand::Targets { kind, targets } => invite_targets(bridge, kind, targets).await,
    }
}

pub(super) async fn invite_current_group(
    bridge: &Arc<CoreRuntime>,
    message: &InboundMessage,
) -> CommandOutcome {
    if message.chat_type == ChatType::P2p {
        return CommandOutcome::reply(
            "❌ `/invite group` 只能在群里发，在私聊里没有 chat_id 可以加。",
        );
    }
    let chat_id = message.chat_id.0.clone();
    let mut already = false;
    let result = mutate_access(bridge, |access| {
        let mut chats = dedupe(&access.allowed_chats);
        already = chats.iter().any(|id| id == &chat_id);
        if !already {
            chats.push(chat_id.clone());
        }
        access.allowed_chats = chats;
    });
    match result {
        Ok(effect) => {
            let reply = if already {
                "✅ 当前群已在白名单里，无需重复添加。".to_string()
            } else {
                format!("✅ 已把当前群（`{chat_id}`）加入响应群名单。")
            };
            CommandOutcome::applied(reply, effect)
        }
        Err(err) => CommandOutcome::reply(err),
    }
}

pub(super) async fn invite_targets(
    bridge: &Arc<CoreRuntime>,
    kind: AccessKind,
    targets: Vec<CommandTarget>,
) -> CommandOutcome {
    if targets.is_empty() {
        return CommandOutcome::reply(format!(
            "❌ 没检测到 @ 的用户。请像这样发：`/invite {} @某人`（注意 @ 用户不是 @ bot）。",
            kind_name(kind)
        ));
    }

    let mut added: Vec<String> = Vec::new();
    let mut already: Vec<String> = Vec::new();
    let result = mutate_access(bridge, |access| {
        let list = match kind {
            AccessKind::User => &mut access.allowed_users,
            AccessKind::Admin => &mut access.admins,
            AccessKind::Group => unreachable!("group invites are handled separately"),
        };
        let mut current = dedupe(list);
        for target in &targets {
            if current.iter().any(|id| id == &target.open_id) {
                already.push(target.label());
            } else {
                current.push(target.open_id.clone());
                added.push(target.label());
            }
        }
        *list = current;
    });

    match result {
        Ok(effect) => {
            CommandOutcome::applied(access_targets_reply(kind.label(), &added, &already), effect)
        }
        Err(err) => CommandOutcome::reply(err),
    }
}

pub(super) async fn handle_remove(
    bridge: &Arc<CoreRuntime>,
    message: &InboundMessage,
    args: &str,
) -> CommandOutcome {
    match parse_remove(args, mention_targets(message)) {
        RemoveCommand::Usage => CommandOutcome::reply(REMOVE_USAGE),
        RemoveCommand::Group => remove_current_group(bridge, message).await,
        RemoveCommand::Targets { kind, targets } => remove_targets(bridge, kind, targets).await,
    }
}

pub(super) async fn remove_current_group(
    bridge: &Arc<CoreRuntime>,
    message: &InboundMessage,
) -> CommandOutcome {
    if message.chat_type == ChatType::P2p {
        return CommandOutcome::reply("`/remove group` 请在要移除的群里发，私聊里没有可移除的群。");
    }
    let chat_id = message.chat_id.0.clone();
    let mut missing = false;
    let result = mutate_access(bridge, |access| {
        let mut chats = dedupe(&access.allowed_chats);
        missing = !chats.iter().any(|id| id == &chat_id);
        chats.retain(|id| id != &chat_id);
        access.allowed_chats = chats;
    });
    match result {
        Ok(effect) => {
            let reply = if missing {
                "✅ 当前群本来就不在响应名单里，无需移除。".to_string()
            } else {
                "✅ 已把当前群移出响应群名单。".to_string()
            };
            CommandOutcome::applied(reply, effect)
        }
        Err(err) => CommandOutcome::reply(err),
    }
}

pub(super) async fn remove_targets(
    bridge: &Arc<CoreRuntime>,
    kind: AccessKind,
    targets: Vec<CommandTarget>,
) -> CommandOutcome {
    if targets.is_empty() {
        return CommandOutcome::reply(format!(
            "请 @ 上要移除的人，例如：`/remove {} @某人`。",
            kind_name(kind)
        ));
    }

    let mut removed: Vec<String> = Vec::new();
    let mut not_there: Vec<String> = Vec::new();
    let result = mutate_access(bridge, |access| {
        let list = match kind {
            AccessKind::User => &mut access.allowed_users,
            AccessKind::Admin => &mut access.admins,
            AccessKind::Group => unreachable!("group removals are handled separately"),
        };
        let mut current = dedupe(list);
        for target in &targets {
            if current.iter().any(|id| id == &target.open_id) {
                current.retain(|id| id != &target.open_id);
                removed.push(target.label());
            } else {
                not_there.push(target.label());
            }
        }
        *list = current;
    });

    match result {
        Ok(effect) => CommandOutcome::applied(
            access_remove_reply(kind.label(), &removed, &not_there),
            effect,
        ),
        Err(err) => CommandOutcome::reply(err),
    }
}

/// Mutate the profile access lists under the config lock, then reload the live
/// profile. Mirrors `saveAccessConfig` in `src/config/config-ops.ts`.
pub(super) fn mutate_access(
    bridge: &Arc<CoreRuntime>,
    mutate: impl FnOnce(&mut Access),
) -> Result<CommandEffect, String> {
    let profile_name = bridge.profile_repo.profile_name();
    let mut mutate = Some(mutate);
    bridge
        .profile_repo
        .with_config_lock(&mut |root| {
            let profile = root.profiles.get_mut(&profile_name).ok_or_else(|| {
                let message = match bridge.profile_repo.config_path() {
                    Some(path) => format!("profile {profile_name} not found in {}", path.display()),
                    None => format!("profile {profile_name} not found in configuration"),
                };
                crate::ports::repositories::RepositoryError::new(message)
            })?;
            let access = profile.access.get_or_insert_with(Access::default);
            if let Some(mutate) = mutate.take() {
                mutate(access);
            }
            Ok(())
        })
        .map_err(|err| format!("保存访问名单失败：{err}"))?;
    if let Err(err) = bridge.reload_profile() {
        return Err(format!(
            "访问名单已写入，但重新加载 profile 失败：{err}（重启 bot 后生效）"
        ));
    }
    Ok(access_effect(bridge))
}

pub(super) fn access_effect(bridge: &CoreRuntime) -> CommandEffect {
    let profile = bridge.live_profile();
    let access = profile.access.unwrap_or_default();
    CommandEffect::AccessLists {
        allowed_users: access.allowed_users,
        allowed_chats: access.allowed_chats,
        admins: access.admins,
    }
}

// ---------------------------------------------------------------------------
// /resume
// ---------------------------------------------------------------------------

pub(super) async fn handle_resume(
    bridge: &Arc<CoreRuntime>,
    message: &InboundMessage,
    args: &str,
) -> CommandOutcome {
    match parse_resume(args) {
        ResumeCommand::Use { session_id } => apply_resume(bridge, message, &session_id).await,
        ResumeCommand::List { limit } => list_resume(bridge, message, limit, 1).await,
        ResumeCommand::Page { limit, page } => list_resume(bridge, message, limit, page).await,
        ResumeCommand::Search { query } => {
            list_resume_filtered(bridge, message, 5, 1, Some(query.as_str())).await
        }
    }
}

async fn resume_in_scope(
    bridge: &Arc<CoreRuntime>,
    scope: &str,
    raw_session_id: &str,
) -> Result<(String, String), String> {
    let effective = bridge.resolve_effective_settings(scope, false).await;
    let agent = effective.agent;
    let session_id = normalize_session_id(raw_session_id)?;
    let cwd = effective.cwd.to_string_lossy().into_owned();
    if let Err(err) = validate_cd_target(&cwd) {
        return Err(format!("工作目录不可用：{err}"));
    }
    bridge.interrupt_scope(scope);
    bridge.bump_scope_generation(scope);
    bridge
        .sessions
        .set_agent(scope, agent, &session_id, &cwd)
        .await
        .map_err(|err| format!("保存会话失败：{err}"))?;
    Ok((session_id, cwd))
}

pub(super) async fn apply_resume(
    bridge: &Arc<CoreRuntime>,
    message: &InboundMessage,
    raw_session_id: &str,
) -> CommandOutcome {
    let scope = scope_key(message);
    match resume_in_scope(bridge, &scope, raw_session_id).await {
        Ok((session_id, cwd)) => CommandOutcome::applied(
            RESUME_APPLIED_REPLY,
            CommandEffect::SessionResumed {
                scope,
                session_id,
                cwd,
            },
        ),
        Err(message) => CommandOutcome::reply(message),
    }
}

#[derive(Debug, Clone)]
struct ResumeCatalogEntry {
    id: String,
    title: Option<String>,
    updated_at: Option<i64>,
    sources: Vec<String>,
    scope: Option<String>,
    cwd: Option<String>,
}

impl ResumeCatalogEntry {
    fn new(id: String, title: Option<String>, updated_at: Option<i64>, source: &str) -> Self {
        Self {
            id,
            title,
            updated_at,
            sources: vec![source.to_string()],
            scope: None,
            cwd: None,
        }
    }

    fn with_scope(mut self, scope: String) -> Self {
        self.scope = Some(scope);
        self
    }

    fn with_cwd(mut self, cwd: String) -> Self {
        self.cwd = Some(cwd);
        self
    }

    fn merge(&mut self, other: ResumeCatalogEntry) {
        if self
            .title
            .as_deref()
            .map(str::trim)
            .is_none_or(str::is_empty)
            && other
                .title
                .as_deref()
                .is_some_and(|title| !title.trim().is_empty())
        {
            self.title = other.title;
        }
        self.updated_at = match (self.updated_at, other.updated_at) {
            (Some(left), Some(right)) => Some(left.max(right)),
            (Some(left), None) => Some(left),
            (None, Some(right)) => Some(right),
            (None, None) => None,
        };
        for source in other.sources {
            if !self.sources.iter().any(|existing| existing == &source) {
                self.sources.push(source);
            }
        }
        if self.scope.is_none() {
            self.scope = other.scope;
        }
        if self.cwd.is_none() {
            self.cwd = other.cwd;
        }
    }

    fn source_label(&self) -> String {
        if self.sources.is_empty() {
            "unknown".to_string()
        } else {
            self.sources.join("+")
        }
    }

    fn matches_query(&self, query: &str) -> bool {
        let query = query.trim().to_ascii_lowercase();
        if query.is_empty() {
            return true;
        }
        [
            Some(self.id.as_str()),
            self.title.as_deref(),
            self.scope.as_deref(),
            self.cwd.as_deref(),
            Some(self.source_label().as_str()),
        ]
        .into_iter()
        .flatten()
        .any(|value| value.to_ascii_lowercase().contains(&query))
    }
}

async fn local_catalog_entries(bridge: &Arc<CoreRuntime>) -> Vec<ResumeCatalogEntry> {
    let entries = bridge.sessions.entries().await.unwrap_or_default();
    entries
        .into_iter()
        .filter_map(|(scope, entry)| {
            let session_id = entry.session_id?;
            let cwd = entry.cwd.unwrap_or_default();
            Some(
                ResumeCatalogEntry::new(
                    session_id,
                    None,
                    Some(i64::try_from(entry.updated_at).unwrap_or(i64::MAX)),
                    "local",
                )
                .with_scope(scope)
                .with_cwd(cwd),
            )
        })
        .collect()
}

fn merge_catalog_entries(
    catalog: &mut std::collections::BTreeMap<String, ResumeCatalogEntry>,
    incoming: impl IntoIterator<Item = ResumeCatalogEntry>,
) {
    for entry in incoming {
        match catalog.get_mut(&entry.id) {
            Some(existing) => existing.merge(entry),
            None => {
                catalog.insert(entry.id.clone(), entry);
            }
        }
    }
}

fn resume_callback_value(
    bridge: &Arc<CoreRuntime>,
    scope: &str,
    action: &str,
    extra: serde_json::Value,
) -> serde_json::Value {
    let mut value = serde_json::json!({
        "__bridge_cb": true,
        "action": action,
        "scope": scope,
        "token": bridge.tokens.sign(scope, action),
    });
    if let (Some(target), Some(extra)) = (value.as_object_mut(), extra.as_object()) {
        for (key, item) in extra {
            target.insert(key.clone(), item.clone());
        }
    }
    value
}

fn resume_buttons(
    bridge: &Arc<CoreRuntime>,
    scope: &str,
    page: usize,
    limit: usize,
    has_next: bool,
    session_ids: &[String],
    query: Option<&str>,
) -> Vec<crate::application::presentation::cards::PanelCardButton> {
    use crate::application::presentation::cards::PanelCardButton;
    let page_extra = |page: usize| {
        let mut value = serde_json::json!({ "page": page, "limit": limit });
        if let Some(query) = query.filter(|query| !query.trim().is_empty()) {
            value["query"] = serde_json::Value::String(query.trim().to_string());
        }
        value
    };
    let mut buttons = Vec::new();
    if page > 1 {
        buttons.push(PanelCardButton::new(
            "上一页",
            resume_callback_value(bridge, scope, "resume_page", page_extra(page - 1)),
            "default",
        ));
    }
    if has_next {
        buttons.push(PanelCardButton::new(
            "下一页",
            resume_callback_value(bridge, scope, "resume_page", page_extra(page + 1)),
            "default",
        ));
    }
    for session_id in session_ids.iter().take(limit) {
        let label = if session_id.chars().count() > 12 {
            format!("恢复 {}…", session_id.chars().take(8).collect::<String>())
        } else {
            format!("恢复 {session_id}")
        };
        buttons.push(PanelCardButton::new(
            label,
            resume_callback_value(
                bridge,
                scope,
                "resume_use",
                serde_json::json!({ "session_id": session_id }),
            ),
            "primary",
        ));
    }
    buttons
}

fn render_resume_card(
    bridge: &Arc<CoreRuntime>,
    reply: &str,
    buttons: &[crate::application::presentation::cards::PanelCardButton],
    locale: larkline_i18n::DisplayLocale,
) -> crate::domain::card::RenderedCard {
    let localized = larkline_i18n::localize_text(locale, reply);
    bridge
        .cards
        .panel_card(&crate::application::presentation::cards::PanelCardInput {
            locale,
            title: "历史会话",
            markdown: &localized,
            buttons,
        })
}

pub(super) async fn build_resume_page_filtered(
    bridge: &Arc<CoreRuntime>,
    scope: &str,
    limit: usize,
    page: usize,
    query: Option<&str>,
) -> (
    String,
    Vec<crate::application::presentation::cards::PanelCardButton>,
) {
    let effective = bridge.resolve_effective_settings(scope, false).await;
    let agent = effective.agent;
    let cwd = effective.cwd.to_string_lossy().into_owned();
    let local_entries = local_catalog_entries(bridge).await;
    let local_total = local_entries.len();
    let mut merged = std::collections::BTreeMap::<String, ResumeCatalogEntry>::new();
    merge_catalog_entries(&mut merged, local_entries);
    let history_error = match bridge
        .agent_registry()
        .list_sessions(agent, Path::new(&cwd))
        .await
    {
        Ok(candidates) => {
            merge_catalog_entries(
                &mut merged,
                candidates.into_iter().map(|session| {
                    let source = session
                        .source
                        .filter(|source| !source.trim().is_empty())
                        .unwrap_or_else(|| "native".to_string());
                    ResumeCatalogEntry::new(session.id, session.title, session.updated_at, &source)
                }),
            );
            None
        }
        Err(err) => Some(err),
    };
    let current = bridge
        .sessions
        .raw(scope)
        .await
        .ok()
        .flatten()
        .filter(|entry| entry.agent_id == Some(agent) && entry.cwd.as_deref() == Some(cwd.as_str()))
        .and_then(|entry| entry.session_id);
    let current = match current {
        Some(id) => format!("`{}…`", id.chars().take(8).collect::<String>()),
        None => "(无)".to_string(),
    };
    let mut lines = vec![
        "📚 历史会话".to_string(),
        format!("当前 agent：{}", agent.display_name()),
        format!("当前 cwd：`{cwd}`"),
        format!("当前 session：{current}"),
    ];
    if let Some(query) = query.filter(|query| !query.trim().is_empty()) {
        lines.push(format!("搜索：`{}`", query.trim()));
    }
    let mut entries: Vec<ResumeCatalogEntry> = merged
        .into_values()
        .filter(|entry| query.is_none_or(|query| entry.matches_query(query)))
        .collect();
    entries.sort_by(|left, right| {
        right
            .updated_at
            .cmp(&left.updated_at)
            .then_with(|| left.id.cmp(&right.id))
    });
    let total = entries.len();
    let skip = page.saturating_sub(1).saturating_mul(limit);
    let page_items: Vec<_> = entries.into_iter().skip(skip).take(limit).collect();
    let mut page_session_ids = Vec::new();
    if page_items.is_empty() {
        if page > 1 {
            lines.push("没有更多会话。".to_string());
        } else if local_total > 0 {
            lines.push("本地已保存会话目录：没有匹配项。".to_string());
        } else {
            lines.push("没有找到该工作目录下的最近会话。".to_string());
        }
    } else {
        lines.push(format!(
            "最近 {} 个会话（第 {page} 页）：",
            page_items.len()
        ));
        for (index, session) in page_items.into_iter().enumerate() {
            let title = session
                .title
                .as_deref()
                .map(sanitize_session_title)
                .filter(|title| !title.is_empty())
                .unwrap_or_else(|| "(无标题)".to_string());
            let updated = session
                .updated_at
                .map(format_session_time)
                .unwrap_or_else(|| "时间未知".to_string());
            let mut line = format!(
                "{}. `{}` — {title} · {updated} · [{}]",
                index + 1,
                session.id,
                session.source_label()
            );
            if let Some(scope_id) = session.scope.as_deref() {
                line.push_str(&format!(" · `{scope_id}`"));
            }
            lines.push(line);
            page_session_ids.push(session.id);
        }
    }
    if local_total > 0 {
        lines.push(format!(
            "本地已保存会话目录：{local_total} 个（已与历史列表合并去重）"
        ));
    }
    if let Some(err) = history_error {
        if err.kind == Some(larkline_kernel::domain::error::AgentErrorKind::Unsupported) {
            lines.push(format!("当前 provider 不支持原生历史列表：{err}"));
        } else {
            lines.push(format!("无法列出历史会话：{err}"));
        }
    }
    let has_next = page.saturating_mul(limit) < total;
    let total_pages = if total == 0 { 1 } else { total.div_ceil(limit) };
    let buttons = resume_buttons(
        bridge,
        scope,
        page,
        limit,
        has_next,
        &page_session_ids,
        query,
    );
    lines.push(format!(
        "第 {page}/{total_pages} 页；用 `/resume page {}` 翻页，或点击按钮恢复会话。",
        page + 1
    ));
    (lines.join("\n"), buttons)
}

fn resume_list_outcome(
    bridge: &Arc<CoreRuntime>,
    reply: String,
    buttons: Vec<crate::application::presentation::cards::PanelCardButton>,
    locale: larkline_i18n::DisplayLocale,
) -> CommandOutcome {
    let card = render_resume_card(bridge, &reply, &buttons, locale);
    CommandOutcome::reply(reply).with_card(card)
}

pub(super) async fn list_resume(
    bridge: &Arc<CoreRuntime>,
    message: &InboundMessage,
    limit: usize,
    page: usize,
) -> CommandOutcome {
    list_resume_filtered(bridge, message, limit, page, None).await
}

async fn list_resume_filtered(
    bridge: &Arc<CoreRuntime>,
    message: &InboundMessage,
    limit: usize,
    page: usize,
    query: Option<&str>,
) -> CommandOutcome {
    let scope = scope_key(message);
    let locale = bridge.display_locale_for_scope(&scope).await;
    let (reply, buttons) = build_resume_page_filtered(bridge, &scope, limit, page, query).await;
    resume_list_outcome(bridge, reply, buttons, locale)
}

pub(crate) async fn handle_resume_card_action(
    bridge: &Arc<CoreRuntime>,
    scope: &str,
    action: &str,
    value: &serde_json::Map<String, serde_json::Value>,
    _card_context: Option<&crate::domain::action::CardActionContext>,
) -> Option<String> {
    match action {
        "resume_page" => {
            let page = value
                .get("page")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(1)
                .max(1) as usize;
            Some(format!("已加载第 {page} 页"))
        }
        "resume_use" => {
            let session_id = value
                .get("session_id")
                .and_then(serde_json::Value::as_str)?;
            match resume_in_scope(bridge, scope, session_id).await {
                Ok((session_id, _cwd)) => Some(format!("已恢复会话 `{session_id}`")),
                Err(error) => Some(error),
            }
        }
        _ => None,
    }
}

impl CoreRuntime {
    /// Follow-up card for `/resume` pagination and selection callbacks.
    /// The CLI includes this card in the Feishu callback ACK so the list updates
    /// reliably in both private chats and groups.
    pub async fn followup_card_for_resume_callback(
        self: &Arc<Self>,
        action: &crate::domain::action::CardActionEvent,
    ) -> Option<crate::domain::card::RenderedCard> {
        let value = action.action.value.as_object()?;
        if value
            .get(crate::ports::callback::BRIDGE_CALLBACK_MARKER)
            .and_then(serde_json::Value::as_bool)
            != Some(true)
        {
            return None;
        }
        let action_name = value.get("action").and_then(serde_json::Value::as_str)?;
        if action_name != "resume_page" && action_name != "resume_use" {
            return None;
        }
        let scope = value.get("scope").and_then(serde_json::Value::as_str)?;
        if let Some(clicked_chat) = action
            .card_context
            .as_ref()
            .and_then(|context| context.open_chat_id.as_deref())
            .filter(|chat| !chat.is_empty())
            && !crate::application::run::scope_belongs_to_chat(scope, clicked_chat)
        {
            return None;
        }
        let token = value.get("token").and_then(serde_json::Value::as_str)?;
        if !self.tokens.verify(scope, action_name, token) {
            return None;
        }
        let locale = self.display_locale_for_scope(scope).await;
        match action_name {
            "resume_page" => {
                let page = value
                    .get("page")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(1)
                    .max(1) as usize;
                let limit = value
                    .get("limit")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(5)
                    .clamp(1, 20) as usize;
                let query = value.get("query").and_then(serde_json::Value::as_str);
                let (reply, buttons) =
                    build_resume_page_filtered(self, scope, limit, page, query).await;
                Some(render_resume_card(self, &reply, &buttons, locale))
            }
            "resume_use" => {
                let session_id = normalize_session_id(
                    value
                        .get("session_id")
                        .and_then(serde_json::Value::as_str)?,
                )
                .ok()?;
                let effective = self.resolve_effective_settings(scope, false).await;
                let cwd = effective.cwd.to_string_lossy().into_owned();
                let bound = self
                    .sessions
                    .raw(scope)
                    .await
                    .ok()
                    .flatten()
                    .and_then(|entry| {
                        entry
                            .resume_for_agent(effective.agent, &cwd)
                            .map(str::to_string)
                    });
                if bound.as_deref() != Some(session_id.as_str()) {
                    return None;
                }
                let reply = format!(
                    "✅ 已恢复会话\n\n会话：`{session_id}`\nAgent：{}\n目录：`{cwd}`\n\n请继续发送下一条消息。",
                    effective.agent.display_name()
                );
                Some(render_resume_card(self, &reply, &[], locale))
            }
            _ => None,
        }
    }
}

pub(super) fn sanitize_session_title(title: &str) -> String {
    let collapsed = title.split_whitespace().collect::<Vec<_>>().join(" ");
    crate::domain::text::truncate_chars(&crate::domain::text::mask_emails(&collapsed), 80)
}

pub(super) fn format_session_time(millis: i64) -> String {
    chrono::DateTime::from_timestamp_millis(millis)
        .map(|timestamp| {
            timestamp
                .with_timezone(&chrono::Local)
                .format("%Y-%m-%d %H:%M")
                .to_string()
        })
        .unwrap_or_else(|| "时间未知".to_string())
}

// ---------------------------------------------------------------------------
// /timeout
// ---------------------------------------------------------------------------

pub(super) async fn handle_timeout(
    bridge: &Arc<CoreRuntime>,
    message: &InboundMessage,
    args: &str,
) -> CommandOutcome {
    let current_scope = scope_key(message);
    let parsed = parse_timeout(args, &current_scope);
    if parsed.targeted
        && !bridge
            .can_run_admin_command(message_sender_id(message))
            .await
    {
        tracing::info!(command = "/timeout", target = %parsed.scope, "admin-deny");
        return CommandOutcome::reply("❌ 指定 scope 设置 timeout 仅管理员可用。");
    }

    let profile = bridge.live_profile();
    let global_minutes = global_idle_timeout_minutes(&profile);
    let global_text = if global_minutes > 0 {
        format!("{global_minutes} 分钟")
    } else {
        "未启用".to_string()
    };

    // Display mode: effective value + source.
    if parsed.value.is_empty() {
        let scope_minutes = bridge
            .sessions
            .idle_timeout_minutes(&parsed.scope)
            .await
            .ok()
            .flatten();
        let label = if parsed.targeted {
            format!(" ({})", parsed.scope)
        } else {
            String::new()
        };
        return CommandOutcome::reply(match scope_minutes {
            Some(minutes) => {
                let effective = if minutes > 0 {
                    format!("{minutes} 分钟")
                } else {
                    "已关闭（当前 session）".to_string()
                };
                format!(
                    "⏱ 当前 session{label} 探活:{effective}\n全局默认:{global_text}{TIMEOUT_USAGE}"
                )
            }
            None => format!("⏱ 当前 session{label} 探活:跟随全局({global_text}){TIMEOUT_USAGE}"),
        });
    }

    if parsed.value == "default" {
        let cleared = match bridge
            .sessions
            .clear_idle_timeout_override(&parsed.scope)
            .await
        {
            Ok(cleared) => cleared,
            Err(err) => return CommandOutcome::reply(format!("保存 timeout 失败：{err}")),
        };
        let reply = if cleared {
            format!("✅ 已清除 session 覆盖,回退到全局({global_text})。")
        } else {
            format!("当前 session 本来就没设过覆盖,跟随全局({global_text})。")
        };
        return if cleared {
            CommandOutcome::applied(
                reply,
                CommandEffect::TimeoutOverride {
                    scope: parsed.scope,
                    minutes: None,
                },
            )
        } else {
            CommandOutcome::reply(reply)
        };
    }

    if parsed.value == "off" || parsed.value == "0" {
        if let Err(err) = bridge
            .sessions
            .set_idle_timeout_minutes(&parsed.scope, 0)
            .await
        {
            return CommandOutcome::reply(format!("保存 timeout 失败：{err}"));
        }
        return CommandOutcome::applied(
            "✅ 已关闭当前 session 的探活。",
            CommandEffect::TimeoutOverride {
                scope: parsed.scope,
                minutes: Some(0),
            },
        );
    }

    let minutes = parsed.value.parse::<u64>().ok();
    match minutes {
        Some(n) if (1..=120).contains(&n) => {
            if let Err(err) = bridge
                .sessions
                .set_idle_timeout_minutes(&parsed.scope, n)
                .await
            {
                return CommandOutcome::reply(format!("保存 timeout 失败：{err}"));
            }
            CommandOutcome::applied(
                format!("✅ 当前 session 探活已设为 {n} 分钟。"),
                CommandEffect::TimeoutOverride {
                    scope: parsed.scope,
                    minutes: Some(n),
                },
            )
        }
        _ => CommandOutcome::reply(
            "❌ 用法:`/timeout <1-120>` / `/timeout off` / `/timeout default`",
        ),
    }
}

// ---------------------------------------------------------------------------
// /ws and /work — named workspaces
// ---------------------------------------------------------------------------

pub(super) async fn handle_ws(
    bridge: &Arc<CoreRuntime>,
    message: &InboundMessage,
    invoked: &str,
    args: &str,
) -> CommandOutcome {
    let scope = scope_key(message);
    match parse_ws(args) {
        WsCommand::List => list_workspaces(bridge, &scope, invoked).await,
        WsCommand::Save(name) => save_workspace(bridge, message, invoked, &name).await,
        WsCommand::Use(name) => use_workspace(bridge, message, invoked, &name).await,
        WsCommand::Remove(name) => remove_workspace(bridge, &scope, invoked, &name).await,
        WsCommand::Usage => CommandOutcome::reply(format!(
            "用法：`{invoked} [list|save <name>|use <name>|remove <name>]`"
        )),
    }
}

pub(super) async fn list_workspaces(
    bridge: &Arc<CoreRuntime>,
    scope: &str,
    invoked: &str,
) -> CommandOutcome {
    let profile = bridge.profile_name.clone();
    let current = bridge
        .resolve_effective_settings(scope, false)
        .await
        .cwd
        .to_string_lossy()
        .to_string();
    let named_store = bridge
        .workspace_store()
        .list_named()
        .await
        .unwrap_or_default();
    let named = {
        let mut scoped: BTreeMap<String, String> = BTreeMap::new();
        // Aliases are scoped by profile + scope. The owner segment is kept for
        // file compatibility with the TypeScript store, but is not part of the
        // Rust lookup: `botOwnerId` is resolved lazily here (and not at all
        // for configured admins), so requiring one exact owner segment would
        // hide aliases after a refresh.
        for (key, cwd) in &named_store {
            if let Some(name) = scoped_alias_name(&profile, scope, key) {
                scoped.insert(name.to_string(), cwd.clone());
            }
        }
        // Legacy aliases (saved before per-profile/scope scoping, or by the
        // TypeScript bridge) have no separator; they stay visible to everyone.
        for (key, cwd) in &named_store {
            if !key.contains(WORKSPACE_NAME_SEPARATOR) && !scoped.contains_key(key) {
                scoped.insert(key.clone(), cwd.clone());
            }
        }
        scoped
    };
    let projects: Vec<(String, String)> = bridge
        .projects_store()
        .list()
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|entry| (entry.name.clone(), entry.realpath.clone()))
        .collect();

    let mut lines = vec![
        "📂 工作目录".to_string(),
        format!("当前 cwd：`{current}`"),
        String::new(),
    ];
    if named.is_empty() {
        lines.push("暂无命名工作目录。".to_string());
    } else {
        for (name, cwd) in &named {
            let marker = if current == *cwd { "  ← 当前" } else { "" };
            lines.push(format!("**{name}** → `{cwd}`{marker}"));
        }
    }
    if !projects.is_empty() {
        lines.push(String::new());
        lines.push("已保存项目:".to_string());
        for (name, realpath) in &projects {
            let marker = if current == *realpath {
                "  ← 当前"
            } else {
                ""
            };
            lines.push(format!("- **{name}** → `{realpath}`{marker}"));
        }
    }
    lines.push(String::new());
    lines.push(format!(
        "💡 发送 `{invoked} save <name>` 把当前 cwd 存为命名工作目录"
    ));
    CommandOutcome::reply(lines.join("\n"))
}

pub(super) async fn save_workspace(
    bridge: &Arc<CoreRuntime>,
    message: &InboundMessage,
    invoked: &str,
    name: &str,
) -> CommandOutcome {
    if name.trim().is_empty() {
        return CommandOutcome::reply(format!("用法：`{invoked} save <name>`"));
    }
    if name.contains(WORKSPACE_NAME_SEPARATOR) {
        return CommandOutcome::reply("工作目录别名不能包含控制字符。");
    }
    if let Err(err) = validate_project_name(name) {
        return CommandOutcome::reply(format!("项目名称无效：{err}"));
    }
    let scope = scope_key(message);
    let effective_cwd = bridge.resolve_effective_settings(&scope, false).await.cwd;
    // Canonicalize when the directory exists; otherwise keep the resolved
    // absolute path so legacy aliases still save before a workspace is created.
    let canonical = validate_cd_target(&effective_cwd.to_string_lossy())
        .unwrap_or_else(|_| effective_cwd.clone());
    let cwd = canonical.to_string_lossy().to_string();
    let previous_project = bridge.projects_store().get(name).await.ok().flatten();
    if let Some(entry) = &previous_project
        && entry.realpath != cwd
    {
        return CommandOutcome::reply(format!(
            "项目名 `{name}` 已被其他路径占用（{}），请换一个名称。",
            entry.realpath
        ));
    }
    let owner = bridge.owner_state().await.owner_id;
    let profile = bridge.profile_name.clone();
    let key = scoped_workspace_key(&profile, owner.as_deref(), &scope, name);
    let previous_alias = bridge.workspace_store().get_named(&key).await;
    let alias_saved = bridge.workspace_store().save_named(&key, &cwd).await;
    if let Err(err) = alias_saved {
        restore_named_alias(bridge, &key, previous_alias).await;
        return CommandOutcome::reply(format!("保存工作目录别名失败：{err}"));
    }
    let now = chrono::Utc::now().timestamp_millis() as u64;
    let project_saved = bridge.projects_store().upsert(name, &cwd, &cwd, now).await;
    if let Err(err) = project_saved {
        restore_named_alias(bridge, &key, previous_alias).await;
        restore_project(bridge, name, previous_project).await;
        return CommandOutcome::reply(format!("保存项目失败：{err}"));
    }
    CommandOutcome::applied(
        format!("✓ 工作目录别名已保存：`{name}` → {cwd}"),
        CommandEffect::WorkspaceAliasSaved {
            name: name.to_string(),
            cwd,
        },
    )
}

pub(super) async fn use_workspace(
    bridge: &Arc<CoreRuntime>,
    message: &InboundMessage,
    invoked: &str,
    name: &str,
) -> CommandOutcome {
    if name.trim().is_empty() {
        return CommandOutcome::reply(format!("用法：`{invoked} use <name>`"));
    }
    let scope = scope_key(message);
    let owner = bridge.owner_state().await.owner_id;
    let profile = bridge.profile_name.clone();
    let named = bridge
        .workspace_store()
        .list_named()
        .await
        .unwrap_or_default();
    let cwd = scoped_alias_keys(&named, &profile, owner.as_deref(), &scope, name)
        .iter()
        .find_map(|key| named.get(key).cloned())
        .or_else(|| named.get(name).cloned());
    let Some(cwd) = cwd else {
        return CommandOutcome::reply(format!("未找到工作目录别名：`{name}`"));
    };
    let canonical = match validate_cd_target(&cwd) {
        Ok(path) => path,
        Err(reply) => return CommandOutcome::reply(reply),
    };
    // Persist before interrupting/resetting so a write failure leaves the
    // live run and old context untouched.
    if let Err(err) = apply_scope_location(bridge, &scope, &canonical, None).await {
        return CommandOutcome::reply(err);
    }
    bridge.interrupt_scope(&scope);
    bridge.bump_scope_generation(&scope);
    let reply = format!(
        "✓ 已切换到 `{name}` ({})\n（session 已重置）",
        canonical.display()
    );
    if let Err(err) = bridge.reset_scope_session(&scope).await {
        return CommandOutcome::applied(
            format!("{reply}\n⚠️ session 重置失败：{err}"),
            CommandEffect::WorkspaceCwd {
                scope,
                cwd: canonical.display().to_string(),
            },
        );
    }
    CommandOutcome::applied(
        reply,
        CommandEffect::WorkspaceCwd {
            scope,
            cwd: canonical.display().to_string(),
        },
    )
}

pub(super) async fn remove_workspace(
    bridge: &Arc<CoreRuntime>,
    scope: &str,
    invoked: &str,
    name: &str,
) -> CommandOutcome {
    if name.trim().is_empty() {
        return CommandOutcome::reply(format!("用法：`{invoked} remove <name>`"));
    }
    let owner = bridge.owner_state().await.owner_id;
    let profile = bridge.profile_name.clone();
    let named = bridge
        .workspace_store()
        .list_named()
        .await
        .unwrap_or_default();
    let aliases_to_remove: Vec<(String, Option<String>)> = {
        let mut found: Vec<(String, Option<String>)> =
            scoped_alias_keys(&named, &profile, owner.as_deref(), scope, name)
                .into_iter()
                .filter_map(|key| named.get(&key).map(|cwd| (key, Some(cwd.clone()))))
                .collect();
        if found.is_empty()
            && let Some(cwd) = named.get(name)
        {
            found.push((name.to_string(), Some(cwd.clone())));
        }
        found
    };
    if aliases_to_remove.is_empty() {
        // Only an alias owned by this scope may be removed; never delete a
        // global ProjectStore entry for a scoped /ws remove that found nothing.
        return CommandOutcome::reply(format!("未找到工作目录别名：`{name}`"));
    }

    let previous_project = bridge.projects_store().get(name).await.ok().flatten();
    let should_remove_project = if previous_project.is_some() {
        let remaining_alias = bridge
            .workspace_store()
            .list_named()
            .await
            .unwrap_or_default()
            .iter()
            .any(|(key, _)| {
                if aliases_to_remove.iter().any(|(removed, _)| removed == key) {
                    return false;
                }
                key == name
                    || key
                        .rsplit_once(WORKSPACE_NAME_SEPARATOR)
                        .is_some_and(|(_, alias)| alias == name)
            });
        let referenced_by_other_scope = bridge
            .scope_settings_store()
            .entries()
            .await
            .unwrap_or_default()
            .iter()
            .any(|(entry_scope, settings)| {
                entry_scope != scope && settings.project_name.as_deref() == Some(name)
            });
        let referenced_by_default = bridge.live_profile().default_project() == Some(name);
        !remaining_alias && !referenced_by_other_scope && !referenced_by_default
    } else {
        false
    };

    let workspace_error = {
        let store = bridge.workspace_store();
        let mut error = None;
        for (key, _) in &aliases_to_remove {
            if let Err(err) = store.remove_named(key).await {
                error = Some(err.to_string());
                break;
            }
        }
        error
    };
    if let Some(err) = workspace_error {
        for (key, previous) in &aliases_to_remove {
            restore_named_alias(bridge, key, previous.clone()).await;
        }
        return CommandOutcome::reply(format!("删除工作目录别名失败：{err}"));
    }
    if should_remove_project {
        let project_removed = bridge.projects_store().remove(name).await;
        if let Err(err) = project_removed {
            for (key, previous) in &aliases_to_remove {
                restore_named_alias(bridge, key, previous.clone()).await;
            }
            restore_project(bridge, name, previous_project).await;
            return CommandOutcome::reply(format!("删除项目失败：{err}"));
        }
    }
    CommandOutcome::applied(
        format!("✓ 已删除工作目录别名：`{name}`"),
        CommandEffect::WorkspaceAliasRemoved {
            name: name.to_string(),
        },
    )
}
