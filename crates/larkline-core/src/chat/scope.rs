use super::*;

/// Session / pending-queue / active-run scope for an inbound message.
///
/// Port of the TypeScript `scopeFor` (`src/bot/scope.ts`), minus the chat-mode
/// API lookup: the Rust SDK already normalizes `thread_id` from the message
/// event, and a present thread id is the authoritative topic signal there too.
///
/// * **p2p / regular group** (no thread id): the chat id, exactly the key
///   `sessions.json` and `workspaces.json` have always used.
/// * **topic group** (thread id present): `chatId:threadId`, so every topic
///   thread gets its own session, cwd, pending queue and live run.
///
/// A topic-group message whose event dropped `thread_id` falls back to the
/// chat id (the same fallback `scopeFor` applies; the TypeScript intake path
/// additionally backfills the id through a message lookup, which the Rust
/// bridge does not do). Pure: no I/O, no cache lookup.
pub fn scope_key(message: &InboundMessage) -> String {
    match message.thread_id.as_deref().filter(|id| !id.is_empty()) {
        Some(thread_id) => format!("{}:{thread_id}", message.chat_id),
        None => message.chat_id.0.clone(),
    }
}

/// Whether a run scope belongs to `chat_id` (the chat itself or a topic in it).
///
/// Card callbacks carry only the chat id, while a topic run's stop button is
/// signed with the full `${chatId}:${threadId}` scope, so the click check has
/// to accept both shapes without letting a different chat through.
pub(crate) fn scope_belongs_to_chat(scope: &str, chat_id: &str) -> bool {
    scope == chat_id
        || scope
            .strip_prefix(chat_id)
            .is_some_and(|rest| rest.starts_with(':'))
}

/// Sender id used by commands: the open id when present, else `sender_id`.
pub(crate) fn message_sender_id(message: &InboundMessage) -> &str {
    if message.sender.open_id.is_empty() {
        message.sender_id.as_str()
    } else {
        message.sender.open_id.as_str()
    }
}
