//! Message admission wrapper over the pure access policy.

mod rules;

pub use rules::{PolicyMention, PolicyMessage, require_mention};

use larkline_kernel::config::ProfileConfig;
use larkline_kernel::domain::ids::ChatId;
use larkline_kernel::domain::message::{ChatType, InboundMessage, MessageSenderType};

pub fn allowed(
    profile: &ProfileConfig,
    message: &InboundMessage,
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
    rules::allowed(
        profile,
        PolicyMessage {
            sender_id: message.sender_id.as_str(),
            sender_open_id: message.sender.open_id.as_str(),
            sender_is_bot: message.sender.sender_type == MessageSenderType::Bot,
            chat_type: message.chat_type,
            mentions: &mentions,
        },
        bot_open_id,
    )
}

pub fn strip_bot_mentions(
    text: &str,
    message: &InboundMessage,
    bot_open_id: Option<&str>,
) -> String {
    rules::strip_bot_mentions(text, &message.mentions, bot_open_id)
}

pub fn scope_key(message: &InboundMessage) -> String {
    match message.thread_id.as_deref().filter(|id| !id.is_empty()) {
        Some(thread_id) => format!("{}:{thread_id}", message.chat_id.0),
        None => message.chat_id.0.clone(),
    }
}

#[allow(dead_code)]
fn _chat_id_placeholder(_: ChatId, _: ChatType) {}
