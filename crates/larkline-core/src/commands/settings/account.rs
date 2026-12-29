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
