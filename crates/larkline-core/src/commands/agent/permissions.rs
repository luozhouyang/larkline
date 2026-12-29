use super::*;
use larkline_contract::ports::agent::SessionOperation;
use larkline_kernel::domain::permission::{AccessMode, RunPermissions};

pub(crate) async fn handle_permissions(
    bridge: &Arc<CoreRuntime>,
    message: &InboundMessage,
    args: &str,
) -> CommandOutcome {
    let scope = scope_key(message);
    let locale = bridge.localizer_for_scope(&scope).await;
    let profile = bridge.live_profile();
    let trimmed = args.trim();
    if let Some(rest) = trimmed.strip_prefix("set").map(str::trim) {
        if !crate::commands::session::require_admin(bridge, message).await {
            return CommandOutcome::reply(locale.t(crate::commands::ADMIN_DENIED_KEY, &[]));
        }
        let requested =
            if rest.eq_ignore_ascii_case("default") || rest.eq_ignore_ascii_case("reset") {
                None
            } else {
                match AccessMode::parse(rest) {
                    Some(mode) => Some(mode),
                    None => {
                        return CommandOutcome::reply(
                            locale.t("commands.agent.permissions_usage", &[]),
                        );
                    }
                }
            };
        let max_access = RunPermissions::from_profile(&profile).max_access;
        let stored = requested.map(|mode| {
            if mode.rank() > max_access.rank() {
                max_access
            } else {
                mode
            }
        });
        if let Err(err) = update_scope_settings(bridge, &scope, |settings| {
            settings.permission_mode = stored;
        })
        .await
        {
            return CommandOutcome::reply(err);
        }
        // Do not let an in-flight run continue under the previous permission
        // policy after an administrator changed it.
        let interrupted = bridge.interrupt_scope(&scope);
        let effective = RunPermissions::from_profile(&profile).with_default_access(stored);
        let clamped = requested.is_some_and(|mode| mode.rank() > max_access.rank());
        let mut reply = larkline_i18n::tr!(
            locale,
            "commands.agent.permissions_updated",
            mode = effective.effective_access().as_str(),
            max = max_access.as_str()
        );
        if clamped {
            reply.push('\n');
            reply.push_str(&locale.t("commands.agent.permissions_clamped", &[]));
        }
        if interrupted {
            reply.push('\n');
            reply.push_str(&locale.t("commands.agent.run_interrupted", &[]));
        }
        return CommandOutcome::applied(
            reply,
            CommandEffect::PermissionModeChanged {
                scope,
                mode: stored,
            },
        );
    }
    if !trimmed.is_empty() && !trimmed.eq_ignore_ascii_case("show") {
        return CommandOutcome::reply(locale.t("commands.agent.permissions_usage", &[]));
    }
    let scope_override = bridge
        .scope_settings_store()
        .get(&scope)
        .await
        .ok()
        .flatten()
        .and_then(|settings| settings.permission_mode);
    let permissions = RunPermissions::from_profile(&profile).with_default_access(scope_override);
    let effective = bridge.resolve_effective_settings(&scope, false).await;
    let pending = bridge
        .permissions
        .list_pending()
        .await
        .map(|items| items.len())
        .unwrap_or(0);
    let source = if scope_override.is_some() {
        "scope"
    } else {
        "profile"
    };
    let mut lines = vec![
        locale.t("commands.agent.permissions_title", &[]),
        format!(
            "agent: {}",
            crate::commands::provider_display_name(&profile, effective.agent)
        ),
        format!(
            "profile default access: {}",
            RunPermissions::from_profile(&profile)
                .default_access
                .as_str()
        ),
        format!(
            "scope override: {}",
            scope_override.map(AccessMode::as_str).unwrap_or("none")
        ),
        format!(
            "effective access: {} (source={source})",
            permissions.effective_access().as_str()
        ),
        format!("max access: {}", permissions.max_access.as_str()),
        format!("pending interactions: {pending}"),
    ];
    match effective.agent.as_str() {
        "codex" => lines.push(format!("codex sandbox: {}", permissions.sandbox().as_str())),
        "claude" => lines.push(format!(
            "claude permission mode: {}",
            permissions.claude_permission_mode().as_str()
        )),
        _ => {}
    }
    let snapshot = crate::commands::session::command_snapshot(
        bridge,
        &scope,
        effective.agent,
        effective.cwd.as_path(),
    )
    .await;
    if !snapshot.modes.available.is_empty() {
        let modes = snapshot
            .modes
            .available
            .iter()
            .map(|mode| format!("`{}` ({})", mode.id, mode.name))
            .collect::<Vec<_>>()
            .join(", ");
        lines.push(format!(
            "provider modes: {} · current={}",
            modes,
            snapshot.modes.current.as_deref().unwrap_or("unknown")
        ));
    }
    lines.push(locale.t("commands.agent.permissions_policy_hint", &[]));
    let audit = bridge.permissions.audit_events();
    if !audit.is_empty() {
        lines.push(locale.t("commands.agent.permissions_recent", &[]));
        for event in audit.iter().rev().take(5) {
            lines.push(format!(
                "- {} · {} · {} · {}{}",
                event.at.format("%Y-%m-%d %H:%M:%S UTC"),
                event.interaction_kind,
                event.action,
                event.result,
                event
                    .operator
                    .as_deref()
                    .map(|operator| format!(" · {operator}"))
                    .unwrap_or_default()
            ));
        }
    }
    CommandOutcome::reply(lines.join("\n"))
}

pub(crate) async fn handle_approvals(
    bridge: &Arc<CoreRuntime>,
    message: &InboundMessage,
    args: &str,
) -> CommandOutcome {
    let scope = scope_key(message);
    let locale = bridge.localizer_for_scope(&scope).await;
    let profile = bridge.live_profile();
    let effective = bridge.resolve_effective_settings(&scope, false).await;
    let snapshot = crate::commands::session::command_snapshot(
        bridge,
        &scope,
        effective.agent,
        effective.cwd.as_path(),
    )
    .await;
    if snapshot.modes.available.is_empty() {
        return CommandOutcome::reply(larkline_i18n::tr!(
            locale,
            "commands.agent.approvals_unsupported",
            name = crate::commands::provider_display_name(&profile, effective.agent)
        ));
    }
    let trimmed = args.trim();
    if trimmed.is_empty() {
        let modes = snapshot
            .modes
            .available
            .iter()
            .map(|mode| {
                let marker = if snapshot.modes.current.as_deref() == Some(mode.id.as_str()) {
                    "*"
                } else {
                    " "
                };
                format!(
                    "{marker} `{}` · {}{}",
                    mode.id,
                    mode.name,
                    mode.description
                        .as_deref()
                        .map(|description| format!(" · {description}"))
                        .unwrap_or_default()
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        return CommandOutcome::reply(larkline_i18n::tr!(
            locale,
            "commands.agent.approvals_current",
            modes = modes
        ));
    }
    if !crate::commands::session::require_admin(bridge, message).await {
        return CommandOutcome::reply(locale.t(crate::commands::ADMIN_DENIED_KEY, &[]));
    }
    let wanted = trimmed.trim_start_matches('/').to_string();
    let Some(mode) = snapshot
        .modes
        .available
        .iter()
        .find(|mode| mode.id.eq_ignore_ascii_case(&wanted))
    else {
        return CommandOutcome::reply(larkline_i18n::tr!(
            locale,
            "commands.agent.approvals_unknown",
            mode = wanted
        ));
    };
    let permissions =
        crate::commands::run_permissions_for_scope(bridge, &scope, &bridge.live_profile()).await;
    let mode_text = format!("{} {}", mode.id, mode.name).to_ascii_lowercase();
    let plan_like = ["plan", "read-only", "readonly", "ask"]
        .iter()
        .any(|hint| mode_text.contains(hint));
    let full_like = ["bypass", "yolo", "danger", "full"]
        .iter()
        .any(|hint| mode_text.contains(hint));
    if (permissions.effective_access() == AccessMode::ReadOnly && !plan_like)
        || (permissions.max_access != AccessMode::Full && full_like)
    {
        return CommandOutcome::reply(larkline_i18n::tr!(
            locale,
            "commands.agent.approvals_exceeds_permissions",
            mode = mode.id,
            access = permissions.effective_access().as_str(),
            max = permissions.max_access.as_str()
        ));
    }
    let session_id = current_session_id(bridge, &scope, effective.agent, &effective.cwd).await;
    let Some(session_id) = session_id else {
        return CommandOutcome::reply(locale.t("commands.agent.approvals_no_session", &[]));
    };
    match bridge
        .agent_registry()
        .session_operation(
            effective.agent,
            effective.cwd.as_path(),
            Some(&session_id),
            effective.model.as_deref(),
            SessionOperation::SetMode {
                mode: mode.id.clone(),
            },
        )
        .await
    {
        Ok(_) => CommandOutcome::applied(
            larkline_i18n::tr!(locale, "commands.agent.approvals_updated", mode = mode.id),
            CommandEffect::ApprovalModeChanged {
                scope,
                mode: mode.id.clone(),
            },
        ),
        Err(error) if error.kind == Some(larkline_kernel::domain::AgentErrorKind::Unsupported) => {
            CommandOutcome::reply(larkline_i18n::tr!(
                locale,
                "commands.agent.approvals_unsupported",
                name = crate::commands::provider_display_name(&profile, effective.agent)
            ))
        }
        Err(error) => CommandOutcome::reply(larkline_i18n::tr!(
            locale,
            "commands.agent.approvals_failed",
            error = error.message
        )),
    }
}

async fn current_session_id(
    bridge: &Arc<CoreRuntime>,
    scope: &str,
    agent: ProviderId,
    cwd: &Path,
) -> Option<String> {
    let cwd = cwd.to_string_lossy();
    bridge
        .sessions
        .raw(scope)
        .await
        .ok()
        .flatten()
        .and_then(|entry| entry.resume_for_agent(agent, &cwd).map(str::to_string))
}
