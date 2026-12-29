use super::*;
use crate::config::ProfileConfig;
pub(crate) async fn handle_timeout(
    bridge: &Arc<CoreRuntime>,
    message: &InboundMessage,
    args: &str,
) -> CommandOutcome {
    let current_scope = scope_key(message);
    let locale = bridge.localizer_for_scope(&current_scope).await;
    let parsed = parse_timeout(args, &current_scope);
    if parsed.targeted
        && !bridge
            .can_run_admin_command(message_sender_id(message))
            .await
    {
        tracing::info!(command = "/timeout", target = %parsed.scope, "admin-deny");
        return CommandOutcome::reply(
            locale.t("commands.session.timeout.targeted_admin_only", &[]),
        );
    }

    let profile = bridge.live_profile();
    let global_minutes = global_idle_timeout_minutes(&profile);
    let global_text = if global_minutes > 0 {
        larkline_i18n::tr!(
            locale,
            "commands.session.timeout.minutes",
            minutes = global_minutes
        )
    } else {
        locale.t("commands.session.timeout.disabled_global", &[])
    };
    let timeout_usage = locale.t(crate::commands::TIMEOUT_USAGE_KEY, &[]);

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
                    larkline_i18n::tr!(
                        locale,
                        "commands.session.timeout.minutes",
                        minutes = minutes
                    )
                } else {
                    locale.t("commands.session.timeout.off_current", &[])
                };
                larkline_i18n::tr!(
                    locale,
                    "commands.session.timeout.show_effective",
                    label = label,
                    effective = effective,
                    global_text = global_text,
                    usage = timeout_usage
                )
            }
            None => larkline_i18n::tr!(
                locale,
                "commands.session.timeout.show_follow_global",
                label = label,
                global_text = global_text,
                usage = timeout_usage
            ),
        });
    }

    if parsed.value == "default" {
        let cleared = match bridge
            .sessions
            .clear_idle_timeout_override(&parsed.scope)
            .await
        {
            Ok(cleared) => cleared,
            Err(err) => {
                return CommandOutcome::reply(larkline_i18n::tr!(
                    locale,
                    "commands.session.timeout.save_failed",
                    err = err
                ));
            }
        };
        let reply = if cleared {
            larkline_i18n::tr!(
                locale,
                "commands.session.timeout.cleared",
                global_text = global_text
            )
        } else {
            larkline_i18n::tr!(
                locale,
                "commands.session.timeout.not_set",
                global_text = global_text
            )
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
            return CommandOutcome::reply(larkline_i18n::tr!(
                locale,
                "commands.session.timeout.save_failed",
                err = err
            ));
        }
        return CommandOutcome::applied(
            locale.t("commands.session.timeout.turned_off", &[]),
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
                return CommandOutcome::reply(larkline_i18n::tr!(
                    locale,
                    "commands.session.timeout.save_failed",
                    err = err
                ));
            }
            CommandOutcome::applied(
                larkline_i18n::tr!(locale, "commands.session.timeout.set_minutes", n = n),
                CommandEffect::TimeoutOverride {
                    scope: parsed.scope,
                    minutes: Some(n),
                },
            )
        }
        _ => CommandOutcome::reply(locale.t("commands.session.timeout.usage", &[])),
    }
}

/// Parsed `/timeout` request, including the scope it targets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TimeoutRequest {
    pub scope: String,
    /// Empty means "show the effective value"; otherwise `off`, `default` or
    /// a minute count.
    pub value: String,
    /// True when the request named an explicit `comment:<hash>` scope.
    pub targeted: bool,
}

/// Pure `/timeout` parser, a direct port of `parseTimeoutTarget`.
pub fn parse_timeout(args: &str, current_scope: &str) -> TimeoutRequest {
    let input = args.trim().to_ascii_lowercase();
    let parts: Vec<&str> = input.split_whitespace().collect();
    let first = parts.first().copied().unwrap_or_default();
    if first.starts_with("comment:") {
        return TimeoutRequest {
            scope: first.to_string(),
            value: parts[1..].join(" "),
            targeted: true,
        };
    }
    TimeoutRequest {
        scope: current_scope.to_string(),
        value: input,
        targeted: false,
    }
}

pub fn global_idle_timeout_minutes(profile: &ProfileConfig) -> u64 {
    profile
        .preferences
        .as_ref()
        .and_then(|preferences| preferences.run_idle_timeout_minutes)
        .filter(|minutes| *minutes > 0)
        .map(|minutes| minutes.clamp(1, 120))
        .unwrap_or(0)
}
