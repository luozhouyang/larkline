use super::*;
use crate::commands::admin_gate::can_admin;
use larkline_contract::ports::agent::SessionOperation;
pub(crate) async fn handle_plan(
    bridge: &Arc<CoreRuntime>,
    message: &InboundMessage,
    args: &str,
) -> CommandOutcome {
    let scope = scope_key(message);
    let locale = bridge.localizer_for_scope(&scope).await;
    let trimmed = args.trim().to_ascii_lowercase();
    if trimmed.is_empty() || trimmed == "show" || trimmed == "status" {
        let effective = bridge.resolve_effective_settings(&scope, false).await;
        let enabled = effective.plan_mode || bridge.plan_mode_enabled(&scope);
        let provider_mode = crate::commands::session::command_snapshot(
            bridge,
            &scope,
            effective.agent,
            effective.cwd.as_path(),
        )
        .await
        .modes
        .current;
        let mut reply = larkline_i18n::tr!(
            locale,
            "commands.session.plan.status",
            enabled = if enabled { "on" } else { "off" }
        );
        if let Some(mode) = provider_mode {
            reply.push_str(&format!(" · provider_mode={mode}"));
        }
        return CommandOutcome::reply(reply);
    }
    if !can_admin(bridge, message).await {
        return CommandOutcome::reply(locale.t(crate::commands::ADMIN_DENIED_KEY, &[]));
    }
    let enabled = match trimmed.as_str() {
        "on" | "true" | "enable" | "1" => true,
        "off" | "false" | "disable" | "0" => false,
        _ => {
            return CommandOutcome::reply(locale.t("commands.session.plan.usage", &[]));
        }
    };
    let effective = bridge.resolve_effective_settings(&scope, false).await;
    let cwd_text = effective.cwd.to_string_lossy().to_string();
    let session_id = bridge
        .sessions
        .raw(&scope)
        .await
        .ok()
        .flatten()
        .and_then(|entry| {
            entry
                .resume_for_agent(effective.agent, &cwd_text)
                .map(str::to_string)
        });
    let snapshot = crate::commands::session::command_snapshot(
        bridge,
        &scope,
        effective.agent,
        effective.cwd.as_path(),
    )
    .await;
    let mut fallback_notice = false;
    if !snapshot.modes.available.is_empty() {
        if enabled {
            if let Some(mode) = snapshot
                .modes
                .find_mode(&["plan", "read-only", "readonly"])
                .filter(|_| session_id.is_some())
                && let Err(error) = bridge
                    .agent_registry()
                    .session_operation(
                        effective.agent,
                        effective.cwd.as_path(),
                        session_id.as_deref(),
                        effective.model.as_deref(),
                        SessionOperation::SetMode {
                            mode: mode.id.clone(),
                        },
                    )
                    .await
            {
                return CommandOutcome::reply(larkline_i18n::tr!(
                    locale,
                    "commands.session.plan.set_mode_failed",
                    error = error.message
                ));
            } else if snapshot
                .modes
                .find_mode(&["plan", "read-only", "readonly"])
                .is_none()
            {
                fallback_notice = true;
            }
        } else if snapshot
            .modes
            .current
            .as_deref()
            .is_some_and(|current| current.to_ascii_lowercase().contains("plan"))
            && let Some(mode) = snapshot
                .modes
                .find_mode(&["default", "build", "code", "normal", "edit"])
                .filter(|_| session_id.is_some())
            && let Err(error) = bridge
                .agent_registry()
                .session_operation(
                    effective.agent,
                    effective.cwd.as_path(),
                    session_id.as_deref(),
                    effective.model.as_deref(),
                    SessionOperation::SetMode {
                        mode: mode.id.clone(),
                    },
                )
                .await
        {
            return CommandOutcome::reply(larkline_i18n::tr!(
                locale,
                "commands.session.plan.set_mode_failed",
                error = error.message
            ));
        }
    }
    if let Err(err) = update_scope_settings(bridge, &scope, |settings| {
        settings.plan_mode = enabled.then_some(true);
    })
    .await
    {
        return CommandOutcome::reply(err);
    }
    bridge.set_plan_mode(&scope, enabled);
    let mut reply = locale.t(
        if enabled {
            "commands.session.plan.enabled"
        } else {
            "commands.session.plan.disabled"
        },
        &[],
    );
    if fallback_notice {
        reply.push('\n');
        reply.push_str(&locale.t("commands.session.plan.fallback_prompt", &[]));
    }
    CommandOutcome::applied(reply, CommandEffect::PlanModeChanged { scope, enabled })
}
