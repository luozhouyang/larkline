//! Message access policy (platform-agnostic): allowlist, group @-mention
//! requirement and bot-to-bot filtering.

use crate::config::ProfileConfig;
use larkline_kernel::domain::message::{ChatType, MessageMention, MessageSenderType};

/// One @-mention carried by an inbound message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PolicyMention<'a> {
    pub open_id: &'a str,
    pub is_bot: bool,
}

/// Minimal message view needed by [`allowed`].
#[derive(Debug, Clone, Copy)]
pub struct PolicyMessage<'a> {
    pub sender_id: &'a str,
    pub sender_open_id: &'a str,
    pub sender_is_bot: bool,
    pub chat_type: ChatType,
    pub mentions: &'a [PolicyMention<'a>],
}

pub fn allowed(
    profile: &ProfileConfig,
    message: PolicyMessage<'_>,
    bot_open_id: Option<&str>,
) -> bool {
    let sender = if message.sender_open_id.is_empty() {
        message.sender_id
    } else {
        message.sender_open_id
    };

    if message.sender_is_bot && !mentions_bot(message, bot_open_id) {
        return false;
    }

    let access = profile.access.as_ref();
    let allowed_users = access.map(|a| a.allowed_users.as_slice()).unwrap_or(&[]);
    if !allowed_users.is_empty() && !allowed_users.iter().any(|id| id == sender) {
        return false;
    }

    match message.chat_type {
        ChatType::P2p => true,
        ChatType::Group | ChatType::Topic => {
            if require_mention(profile) {
                mentions_bot(message, bot_open_id)
            } else {
                true
            }
        }
        ChatType::Unknown => false,
    }
}

pub fn require_mention(profile: &ProfileConfig) -> bool {
    if let Some(access) = profile.access.as_ref()
        && let Some(value) = access.require_mention_in_group
    {
        return value;
    }
    profile
        .preferences
        .as_ref()
        .and_then(|p| p.require_mention_in_group)
        .unwrap_or(true)
}

fn mentions_bot(message: PolicyMessage<'_>, bot_open_id: Option<&str>) -> bool {
    message.mentions.iter().any(|mention| match bot_open_id {
        Some(id) => mention.open_id == id,
        None => mention.is_bot,
    })
}

/// Remove `@bot` mentions from inbound text before slash-command parsing.
///
/// Lark normalizes mention placeholders in message text to `@name` (or leaves
/// the raw `@_user_N` key when no display name is available). Keeping the bot
/// mention in the command string makes `@bot /new` look like a normal prompt
/// instead of a slash command.
pub fn strip_bot_mentions(
    text: &str,
    mentions: &[MessageMention],
    bot_open_id: Option<&str>,
) -> String {
    let mut normalized = text.to_string();
    for mention in mentions {
        let targets_bot = match bot_open_id {
            Some(id) if !mention.open_id.is_empty() => mention.open_id == id,
            _ => mention.mentioned_type == MessageSenderType::Bot,
        };
        if !targets_bot {
            continue;
        }
        let mut tokens = Vec::with_capacity(2);
        if let Some(name) = mention.name.as_deref().filter(|name| !name.is_empty()) {
            tokens.push(if name.starts_with('@') {
                name.to_string()
            } else {
                format!("@{name}")
            });
        }
        if !mention.key.is_empty() {
            tokens.push(mention.key.clone());
        }
        tokens.sort_by_key(|token| std::cmp::Reverse(token.len()));
        for token in tokens {
            normalized = normalized.replace(&token, "");
        }
    }
    normalized.trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::strip_bot_mentions;
    use larkline_kernel::domain::message::{MessageMention, MessageSenderType};

    fn mention(open_id: &str, name: Option<&str>, kind: MessageSenderType) -> MessageMention {
        MessageMention {
            key: "@_user_1".into(),
            open_id: open_id.into(),
            user_id: None,
            union_id: None,
            name: name.map(str::to_string),
            mentioned_type: kind,
        }
    }

    #[test]
    fn strips_bot_mention_before_slash_command() {
        let mentions = [mention("ou_bot", Some("Larkline"), MessageSenderType::Bot)];
        assert_eq!(
            strip_bot_mentions("@Larkline /new --nope", &mentions, Some("ou_bot")),
            "/new --nope"
        );
    }

    #[test]
    fn strips_bot_mention_without_display_name_and_keeps_human_mentions() {
        let mentions = [
            mention("ou_bot", None, MessageSenderType::Bot),
            mention("ou_alice", Some("Alice"), MessageSenderType::User),
        ];
        assert_eq!(
            strip_bot_mentions("@_user_1 @Alice 请检查", &mentions, None),
            "@Alice 请检查"
        );
    }

    #[test]
    fn leaves_text_untouched_when_bot_is_not_mentioned() {
        let mentions = [mention("ou_alice", Some("Alice"), MessageSenderType::User)];
        assert_eq!(
            strip_bot_mentions("please ask @Alice", &mentions, Some("ou_bot")),
            "please ask @Alice"
        );
    }
}
