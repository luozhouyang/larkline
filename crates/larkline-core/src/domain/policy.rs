//! Message access policy (platform-agnostic): allowlist, group @-mention
//! requirement and bot-to-bot filtering.

use super::message::ChatType;
use crate::config::ProfileConfig;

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
