//! Policy: should the bridge answer this message at all?
//!
//! A deliberately small subset of `src/policy/access.ts`. The full version
//! also resolves the runtime owner and admin list from Lark; this one handles
//! the two rules that decide almost every message:
//!
//! * direct messages honour the allowlist;
//! * group/topic messages require an @-mention unless disabled per profile.
//!
//! Bot senders are ignored unless explicitly mentioned, which is what keeps
//! two bots from talking to each other forever.

//! Message admission wrapper over [`larkline_core::domain::policy`].

use lark_channel::message::MessageChatType;
use lark_channel::message::MessageSenderType;
use lark_channel::message::NormalizedMessage;
use larkline_core::ProfileConfig;
use larkline_core::domain::message::ChatType;
use larkline_core::domain::policy::{self, PolicyMention, PolicyMessage};

pub fn allowed(
    profile: &ProfileConfig,
    message: &NormalizedMessage,
    bot_open_id: Option<&str>,
) -> bool {
    let mentions: Vec<PolicyMention<'_>> = message
        .mentions
        .iter()
        .map(|mention| PolicyMention {
            open_id: mention.open_id.as_str(),
            is_bot: mention.mentioned_type == MessageSenderType::Bot,
        })
        .collect();
    let chat_type = match message.chat_type {
        MessageChatType::P2p => ChatType::P2p,
        MessageChatType::Group => ChatType::Group,
        MessageChatType::Unknown => ChatType::Unknown,
    };
    policy::allowed(
        profile,
        PolicyMessage {
            sender_id: message.sender_id.as_str(),
            sender_open_id: message.sender.open_id.as_str(),
            sender_is_bot: message.sender.sender_type == MessageSenderType::Bot,
            chat_type,
            mentions: &mentions,
        },
        bot_open_id,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use larkline_core::config::{Access, AgentKind};
    use serde_json::json;

    fn profile() -> ProfileConfig {
        ProfileConfig {
            agent_kind: AgentKind::Claude,
            access: Some(Access::default()),
            ..ProfileConfig::default()
        }
    }

    fn message(value: serde_json::Value) -> NormalizedMessage {
        serde_json::from_value(value).expect("valid normalized message")
    }

    #[test]
    fn dm_is_allowed() {
        let msg = message(json!({
            "message_id": "om_1",
            "chat_id": "oc_1",
            "chat_type": "p2p",
            "sender_id": "ou_1",
            "sender": { "open_id": "ou_1", "sender_type": "user" },
            "text": "hi"
        }));
        assert!(allowed(&profile(), &msg, Some("ou_bot")));
    }

    #[test]
    fn unknown_chat_type_is_ignored() {
        let msg = message(json!({
            "message_id": "om_1",
            "chat_id": "oc_1",
            "sender_id": "ou_1",
            "text": "hi"
        }));
        assert!(!allowed(&profile(), &msg, None));
    }

    #[test]
    fn group_requires_mention_by_default() {
        let msg = message(json!({
            "message_id": "om_1",
            "chat_id": "oc_g",
            "chat_type": "group",
            "sender_id": "ou_1",
            "sender": { "open_id": "ou_1", "sender_type": "user" },
            "text": "hi"
        }));
        assert!(!allowed(&profile(), &msg, Some("ou_bot")));

        let mentioned = message(json!({
            "message_id": "om_2",
            "chat_id": "oc_g",
            "chat_type": "group",
            "sender_id": "ou_1",
            "sender": { "open_id": "ou_1", "sender_type": "user" },
            "mentions": [{ "key": "@_user_1", "open_id": "ou_bot", "mentioned_type": "bot" }],
            "text": "hi @bot"
        }));
        assert!(allowed(&profile(), &mentioned, Some("ou_bot")));
    }

    #[test]
    fn allowlist_fails_closed() {
        let mut profile = profile();
        profile.access = Some(Access {
            allowed_users: vec!["ou_owner".into()],
            ..Access::default()
        });
        let msg = message(json!({
            "message_id": "om_1",
            "chat_id": "oc_1",
            "chat_type": "p2p",
            "sender_id": "ou_stranger",
            "sender": { "open_id": "ou_stranger", "sender_type": "user" },
            "text": "hi"
        }));
        assert!(!allowed(&profile, &msg, None));
    }

    #[test]
    fn bots_need_an_explicit_mention() {
        let msg = message(json!({
            "message_id": "om_1",
            "chat_id": "oc_g",
            "chat_type": "group",
            "sender_id": "ou_other_bot",
            "sender": { "open_id": "ou_other_bot", "sender_type": "bot" },
            "text": "hello"
        }));
        assert!(!allowed(&profile(), &msg, Some("ou_bot")));
    }
}
