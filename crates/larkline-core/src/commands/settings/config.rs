use crate::config::MessageReplyMode;

/// `/config` usage text (also returned for unknown keys/values).
pub const CONFIG_USAGE: &str = "用法：\n\
     /config 查看当前配置\n\
     /config set messageReply <card|markdown|text>\n\
     /config set showToolCalls <true|false>\n\
     /config set maxConcurrentRuns <1-50>\n\
     /config set displayLocale <zh|en>\n\
     （修改需管理员）";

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
pub fn parse_config_set(key: &str, value: &str) -> Result<PreferenceEdit, String> {
    let value = value.trim();
    match key {
        "messageReply" => {
            let mode = match value.to_ascii_lowercase().as_str() {
                "card" => MessageReplyMode::Card,
                "markdown" => MessageReplyMode::Markdown,
                "text" => MessageReplyMode::Text,
                _ => {
                    return Err(format!(
                        "messageReply 只接受 card|markdown|text，收到 `{value}`。\n\n{CONFIG_USAGE}"
                    ));
                }
            };
            Ok(PreferenceEdit::MessageReply(mode))
        }
        "showToolCalls" => match value.to_ascii_lowercase().as_str() {
            "true" => Ok(PreferenceEdit::ShowToolCalls(true)),
            "false" => Ok(PreferenceEdit::ShowToolCalls(false)),
            _ => Err(format!(
                "showToolCalls 只接受 true|false，收到 `{value}`。\n\n{CONFIG_USAGE}"
            )),
        },
        "displayLocale" => {
            let locale = larkline_i18n::DisplayLocale::parse(value).ok_or_else(|| {
                format!("displayLocale 只接受 zh|en，收到 `{value}`。\n\n{CONFIG_USAGE}")
            })?;
            Ok(PreferenceEdit::DisplayLocale(locale))
        }
        "maxConcurrentRuns" => {
            // Match the TypeScript config card: numbers are floored and
            // clamped to 1..=50. A non-number is a typo, not a clamp target.
            let parsed = value.parse::<f64>().map_err(|_| {
                format!("maxConcurrentRuns 只接受 1-50 的整数，收到 `{value}`。\n\n{CONFIG_USAGE}")
            })?;
            if !parsed.is_finite() || parsed < 1.0 {
                return Err(format!(
                    "maxConcurrentRuns 只接受 1-50 的整数，收到 `{value}`。\n\n{CONFIG_USAGE}"
                ));
            }
            Ok(PreferenceEdit::MaxConcurrentRuns(
                (parsed.floor() as u64).clamp(1, 50) as u32,
            ))
        }
        "" => Err(CONFIG_USAGE.to_string()),
        other => Err(format!("未知配置项 `{other}`。\n\n{CONFIG_USAGE}")),
    }
}
