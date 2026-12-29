use super::*;
pub(crate) async fn handle_account(
    bridge: &Arc<CoreRuntime>,
    message: &InboundMessage,
    args: &str,
) -> CommandOutcome {
    let scope = scope_key(message);
    let locale = bridge.localizer_for_scope(&scope).await;
    match parse_account(args) {
        AccountCommand::Show => {
            let profile = bridge.live_profile();
            let app = profile.app();
            let not_configured = locale.t("commands.settings.not_configured", &[]);
            let app_id = app
                .map(|app| format!("`{}`", mask_app_id(&app.id)))
                .unwrap_or_else(|| not_configured.clone());
            let tenant = app
                .map(|app| tenant_label(app.tenant).to_string())
                .unwrap_or(not_configured);
            let bot = bridge
                .bot_name
                .clone()
                .unwrap_or_else(|| locale.t("commands.settings.unknown_bot", &[]));
            CommandOutcome::reply(larkline_i18n::tr!(
                locale,
                "commands.settings.account_summary",
                app_id = app_id,
                bot = bot,
                tenant = tenant,
                profile = bridge.profile_name
            ))
        }
        AccountCommand::Change => CommandOutcome::reply(locale.t(ACCOUNT_CHANGE_GUIDANCE_KEY, &[])),
        AccountCommand::Usage => {
            CommandOutcome::reply(locale.t("commands.settings.account_usage", &[]))
        }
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

/// Parsed `/account` form.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccountCommand {
    Show,
    Change,
    Usage,
}

/// Pure `/account` parser. The TS handler is case-sensitive.
pub fn parse_account(args: &str) -> AccountCommand {
    match args.split_whitespace().next().unwrap_or_default() {
        "" => AccountCommand::Show,
        // `submit`/`cancel` only exist for the CardKit form, which this build
        // does not render; treat them as "change" so the caller sees honest
        // onboarding guidance rather than silence.
        "change" | "submit" | "cancel" => AccountCommand::Change,
        _ => AccountCommand::Usage,
    }
}
