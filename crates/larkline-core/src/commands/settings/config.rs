use crate::config::MessageReplyMode;
use larkline_i18n::Localizer;

/// Locale key for `/config` usage text (also returned for unknown keys/values).
pub const CONFIG_USAGE_KEY: &str = "commands.config.usage";

fn config_error(locale: Localizer, message: String) -> String {
    format!("{message}\n\n{}", locale.t(CONFIG_USAGE_KEY, &[]))
}

/// One preference that `/config set` may persist.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreferenceEdit {
    MessageReply(MessageReplyMode),
    ShowToolCalls(bool),
    MaxConcurrentRuns(u32),
    DisplayLocale(larkline_i18n::DisplayLocale),
}

/// Validate a `/config set <key> <value>` pair.
///
/// Only the writable subset is accepted; everything else returns the usage
/// text or a value-specific error so a typo never silently no-ops.
pub fn parse_config_set(
    key: &str,
    value: &str,
    locale: Localizer,
) -> Result<PreferenceEdit, String> {
    let value = value.trim();
    match key {
        "messageReply" => {
            let mode = match value.to_ascii_lowercase().as_str() {
                "card" => MessageReplyMode::Card,
                "markdown" => MessageReplyMode::Markdown,
                "text" => MessageReplyMode::Text,
                _ => {
                    return Err(config_error(
                        locale,
                        larkline_i18n::tr!(
                            locale,
                            "commands.config.message_reply_invalid",
                            value = value
                        ),
                    ));
                }
            };
            Ok(PreferenceEdit::MessageReply(mode))
        }
        "showToolCalls" => match value.to_ascii_lowercase().as_str() {
            "true" => Ok(PreferenceEdit::ShowToolCalls(true)),
            "false" => Ok(PreferenceEdit::ShowToolCalls(false)),
            _ => Err(config_error(
                locale,
                larkline_i18n::tr!(
                    locale,
                    "commands.config.show_tool_calls_invalid",
                    value = value
                ),
            )),
        },
        "displayLocale" => {
            let display_locale = larkline_i18n::DisplayLocale::parse(value).ok_or_else(|| {
                config_error(
                    locale,
                    larkline_i18n::tr!(
                        locale,
                        "commands.config.display_locale_invalid",
                        value = value
                    ),
                )
            })?;
            Ok(PreferenceEdit::DisplayLocale(display_locale))
        }
        "maxConcurrentRuns" => {
            // Match the TypeScript config card: numbers are floored and
            // clamped to 1..=50. A non-number is a typo, not a clamp target.
            let parsed = value.parse::<f64>().map_err(|_| {
                config_error(
                    locale,
                    larkline_i18n::tr!(
                        locale,
                        "commands.config.max_concurrent_runs_invalid",
                        value = value
                    ),
                )
            })?;
            if !parsed.is_finite() || parsed < 1.0 {
                return Err(config_error(
                    locale,
                    larkline_i18n::tr!(
                        locale,
                        "commands.config.max_concurrent_runs_invalid",
                        value = value
                    ),
                ));
            }
            Ok(PreferenceEdit::MaxConcurrentRuns(
                (parsed.floor() as u64).clamp(1, 50) as u32,
            ))
        }
        "" => Err(locale.t(CONFIG_USAGE_KEY, &[])),
        other => Err(config_error(
            locale,
            larkline_i18n::tr!(locale, "commands.config.unknown_key", key = other),
        )),
    }
}
