//! Thread-aware outbound replies over the platform port.

use larkline_contract::ports::platform::{
    PlatformError, PlatformPort, PlatformStream, StreamTarget, StreamUpdate,
};
use larkline_kernel::domain::card::RenderedCard;
use larkline_kernel::domain::ids::MessageId;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplyRoute<'a> {
    Chat,
    Thread { parent_message_id: &'a str },
}

pub fn is_topic_scope(scope: &str) -> bool {
    let Some((chat_id, thread_id)) = scope.split_once(':') else {
        return false;
    };
    chat_id.starts_with("oc_") && !chat_id.is_empty() && !thread_id.is_empty()
}

pub fn reply_route<'a>(scope: &str, source_message_id: Option<&'a str>) -> ReplyRoute<'a> {
    match source_message_id.filter(|id| !id.is_empty()) {
        Some(parent_message_id) if is_topic_scope(scope) => {
            ReplyRoute::Thread { parent_message_id }
        }
        _ => ReplyRoute::Chat,
    }
}

pub async fn send_text(
    transport: &dyn PlatformPort,
    scope: &str,
    chat_id: &str,
    source_message_id: Option<&str>,
    text: impl Into<String>,
) -> Result<MessageId, PlatformError> {
    let text = text.into();
    match reply_route(scope, source_message_id) {
        ReplyRoute::Chat => transport.send_text(chat_id, text).await,
        ReplyRoute::Thread { parent_message_id } => {
            let parent = MessageId(parent_message_id.to_owned());
            match transport.reply_text(&parent, text.clone()).await {
                Ok(id) => Ok(id),
                Err(error) if error.is_target_unavailable() => {
                    tracing::warn!(
                        error = %error,
                        chat = %chat_id,
                        parent = %parent_message_id,
                        "thread reply target unavailable; falling back to a top-level message"
                    );
                    transport.send_text(chat_id, text).await
                }
                Err(error) => Err(error),
            }
        }
    }
}

/// Send a text message with a caller-provided idempotency key.
pub async fn send_text_keyed(
    transport: &dyn PlatformPort,
    scope: &str,
    chat_id: &str,
    source_message_id: Option<&str>,
    text: impl Into<String>,
    idempotency_key: &str,
) -> Result<MessageId, PlatformError> {
    let text = text.into();
    match reply_route(scope, source_message_id) {
        ReplyRoute::Chat => {
            transport
                .send_text_keyed(chat_id, text, idempotency_key)
                .await
        }
        ReplyRoute::Thread { parent_message_id } => {
            let parent = MessageId(parent_message_id.to_owned());
            match transport
                .reply_text_keyed(&parent, text.clone(), idempotency_key)
                .await
            {
                Ok(id) => Ok(id),
                Err(error) if error.is_target_unavailable() => {
                    tracing::warn!(
                        error = %error,
                        chat = %chat_id,
                        parent = %parent_message_id,
                        "thread text reply target unavailable; falling back to a top-level message"
                    );
                    transport
                        .send_text_keyed(chat_id, text, idempotency_key)
                        .await
                }
                Err(error) => Err(error),
            }
        }
    }
}

pub async fn send_markdown(
    transport: &dyn PlatformPort,
    scope: &str,
    chat_id: &str,
    source_message_id: Option<&str>,
    markdown: impl Into<String>,
) -> Result<MessageId, PlatformError> {
    let markdown = markdown.into();
    match reply_route(scope, source_message_id) {
        ReplyRoute::Chat => transport.send_markdown(chat_id, markdown).await,
        ReplyRoute::Thread { parent_message_id } => {
            let parent = MessageId(parent_message_id.to_owned());
            match transport.reply_markdown(&parent, markdown.clone()).await {
                Ok(id) => Ok(id),
                Err(error) if error.is_target_unavailable() => {
                    tracing::warn!(
                        error = %error,
                        chat = %chat_id,
                        parent = %parent_message_id,
                        "thread markdown reply target unavailable; falling back to a top-level message"
                    );
                    transport.send_markdown(chat_id, markdown).await
                }
                Err(error) => Err(error),
            }
        }
    }
}

/// Send a markdown message with a caller-provided idempotency key.
pub async fn send_markdown_keyed(
    transport: &dyn PlatformPort,
    scope: &str,
    chat_id: &str,
    source_message_id: Option<&str>,
    markdown: impl Into<String>,
    idempotency_key: &str,
) -> Result<MessageId, PlatformError> {
    let markdown = markdown.into();
    match reply_route(scope, source_message_id) {
        ReplyRoute::Chat => {
            transport
                .send_markdown_keyed(chat_id, markdown, idempotency_key)
                .await
        }
        ReplyRoute::Thread { parent_message_id } => {
            let parent = MessageId(parent_message_id.to_owned());
            match transport
                .reply_markdown_keyed(&parent, markdown.clone(), idempotency_key)
                .await
            {
                Ok(id) => Ok(id),
                Err(error) if error.is_target_unavailable() => {
                    tracing::warn!(
                        error = %error,
                        chat = %chat_id,
                        parent = %parent_message_id,
                        "thread markdown reply target unavailable; falling back to a top-level message"
                    );
                    transport
                        .send_markdown_keyed(chat_id, markdown, idempotency_key)
                        .await
                }
                Err(error) => Err(error),
            }
        }
    }
}

pub async fn send_card(
    transport: &dyn PlatformPort,
    scope: &str,
    chat_id: &str,
    source_message_id: Option<&str>,
    card: &RenderedCard,
) -> Result<MessageId, PlatformError> {
    match reply_route(scope, source_message_id) {
        ReplyRoute::Chat => transport.send_card(chat_id, card).await,
        ReplyRoute::Thread { parent_message_id } => {
            let parent = MessageId(parent_message_id.to_owned());
            match transport.reply_card(&parent, card).await {
                Ok(id) => Ok(id),
                Err(error) if error.is_target_unavailable() => {
                    tracing::warn!(
                        error = %error,
                        chat = %chat_id,
                        parent = %parent_message_id,
                        "thread card reply target unavailable; falling back to a top-level card"
                    );
                    transport.send_card(chat_id, card).await
                }
                Err(error) => Err(error),
            }
        }
    }
}

/// Send several cards consecutively in order, returning the first message id.
pub async fn send_cards(
    transport: &dyn PlatformPort,
    scope: &str,
    chat_id: &str,
    source_message_id: Option<&str>,
    cards: &[RenderedCard],
) -> Result<Option<MessageId>, PlatformError> {
    let mut first = None;
    for card in cards {
        let id = send_card(transport, scope, chat_id, source_message_id, card).await?;
        if first.is_none() {
            first = Some(id);
        }
    }
    Ok(first)
}

/// Send one card with a caller-provided idempotency key.
pub async fn send_card_keyed(
    transport: &dyn PlatformPort,
    scope: &str,
    chat_id: &str,
    source_message_id: Option<&str>,
    card: &RenderedCard,
    idempotency_key: &str,
) -> Result<MessageId, PlatformError> {
    match reply_route(scope, source_message_id) {
        ReplyRoute::Chat => {
            transport
                .send_card_keyed(chat_id, card, idempotency_key)
                .await
        }
        ReplyRoute::Thread { parent_message_id } => {
            let parent = MessageId(parent_message_id.to_owned());
            match transport
                .reply_card_keyed(&parent, card, idempotency_key)
                .await
            {
                Ok(id) => Ok(id),
                Err(error) if error.is_target_unavailable() => {
                    tracing::warn!(
                        error = %error,
                        chat = %chat_id,
                        parent = %parent_message_id,
                        "thread card reply target unavailable; falling back to a top-level card"
                    );
                    transport
                        .send_card_keyed(chat_id, card, idempotency_key)
                        .await
                }
                Err(error) => Err(error),
            }
        }
    }
}

/// Send several cards consecutively in order with one stable idempotency key
/// per card, so retrying the batch never duplicates the cards already created.
pub async fn send_cards_keyed(
    transport: &dyn PlatformPort,
    scope: &str,
    chat_id: &str,
    source_message_id: Option<&str>,
    cards: &[RenderedCard],
    idempotency_key: impl Fn(usize) -> String,
) -> Result<Option<MessageId>, PlatformError> {
    let mut first = None;
    for (index, card) in cards.iter().enumerate() {
        let key = idempotency_key(index);
        let id = send_card_keyed(transport, scope, chat_id, source_message_id, card, &key).await?;
        if first.is_none() {
            first = Some(id);
        }
    }
    Ok(first)
}

/// Deterministic Lark/Feishu message `uuid` (<=50 chars) for one card of a
/// multi-card or outbox delivery. Retries of the same delivery derive the same
/// key across Rust releases (fixed FNV-1a), so partial multi-card retries never
/// duplicate cards that already landed.
pub fn card_idempotency_key(base: &str, index: usize) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in base
        .bytes()
        .chain(std::iter::once(0))
        .chain(index.to_le_bytes())
    {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("lk-{hash:016x}")
}

/// Parameters for delivering a static multi-card reply (Outbox final delivery
/// or direct-delivery fallback) while reusing live slots and preserving strict
/// reading order.
pub struct StaticDeckDelivery<'a> {
    pub scope: &'a str,
    pub chat_id: &'a str,
    pub source_message_id: Option<&'a str>,
    pub primary_message_id: Option<&'a str>,
    pub continuation_message_ids: &'a [String],
    pub cards: &'a [RenderedCard],
    pub retired_card: Option<&'a RenderedCard>,
    /// Optional base idempotency key for fresh sends (Outbox supplies one;
    /// direct-delivery fallback passes `None`).
    pub idempotency_key: Option<&'a str>,
}

/// Best-effort rewrite of orphaned continuation messages with a small merged
/// placeholder card.
pub async fn retire_card_messages(
    transport: &dyn PlatformPort,
    message_ids: &[&str],
    retired_card: Option<&RenderedCard>,
) {
    let Some(retired) = retired_card else {
        return;
    };
    for id in message_ids {
        if let Err(error) = transport.update_card_message(id, retired).await {
            tracing::warn!(
                %error,
                message_id = %id,
                "cannot retire continuation card"
            );
        }
    }
}

async fn send_static_slice(
    transport: &dyn PlatformPort,
    scope: &str,
    chat_id: &str,
    source_message_id: Option<&str>,
    cards: &[RenderedCard],
    start_index: usize,
    idempotency_key: Option<&str>,
) -> Result<(), PlatformError> {
    if let Some(base) = idempotency_key {
        send_cards_keyed(
            transport,
            scope,
            chat_id,
            source_message_id,
            cards,
            |offset| card_idempotency_key(base, start_index + offset),
        )
        .await
        .map(|_| ())
    } else {
        send_cards(transport, scope, chat_id, source_message_id, cards)
            .await
            .map(|_| ())
    }
}

/// Deliver a static card deck (`cards`), updating existing live slots in place,
/// appending any overflow cards, retiring shrunk slots, and performing **suffix
/// rollover** whenever any existing slot is unavailable (`is_target_unavailable`)
/// so the user never sees cards out of order in chat.
pub async fn deliver_static_deck(
    transport: &dyn PlatformPort,
    req: StaticDeckDelivery<'_>,
) -> Result<(), PlatformError> {
    if req.cards.is_empty() {
        return Ok(());
    }

    let mut existing: Vec<&str> = Vec::new();
    if let Some(primary) = req.primary_message_id {
        existing.push(primary);
        existing.extend(req.continuation_message_ids.iter().map(String::as_str));
    }

    for (index, card) in req.cards.iter().enumerate() {
        let Some(&target_id) = existing.get(index) else {
            send_static_slice(
                transport,
                req.scope,
                req.chat_id,
                req.source_message_id,
                &req.cards[index..],
                index,
                req.idempotency_key,
            )
            .await?;
            return Ok(());
        };
        match transport.update_card_message(target_id, card).await {
            Ok(()) => {}
            Err(error) if error.is_target_unavailable() => {
                // Suffix rollover: send `cards[index..]` fresh in order so
                // later slots never update above a newly posted card, then
                // retire all remaining old slots `existing[index + 1..]`.
                tracing::warn!(
                    %error,
                    message_id = target_id,
                    slot = index,
                    "card update target unavailable; rolling over remaining deck to fresh cards"
                );
                send_static_slice(
                    transport,
                    req.scope,
                    req.chat_id,
                    req.source_message_id,
                    &req.cards[index..],
                    index,
                    req.idempotency_key,
                )
                .await?;
                if index + 1 < existing.len() {
                    retire_card_messages(transport, &existing[index + 1..], req.retired_card).await;
                }
                return Ok(());
            }
            Err(error) => return Err(error),
        }
    }

    if existing.len() > req.cards.len() {
        retire_card_messages(transport, &existing[req.cards.len()..], req.retired_card).await;
    }
    Ok(())
}

pub async fn start_streaming_card(
    transport: &dyn PlatformPort,
    scope: &str,
    chat_id: &str,
    source_message_id: Option<&str>,
    card: RenderedCard,
    element_id: &str,
) -> Result<Box<dyn PlatformStream>, PlatformError> {
    match reply_route(scope, source_message_id) {
        ReplyRoute::Chat => {
            transport
                .start_stream(StreamTarget::Chat(chat_id), card, element_id)
                .await
        }
        ReplyRoute::Thread { parent_message_id } => {
            let parent = MessageId(parent_message_id.to_owned());
            transport
                .start_stream(StreamTarget::Thread(&parent.0), card, element_id)
                .await
        }
    }
}

#[allow(dead_code)]
fn _stream_update_placeholder(_: StreamUpdate) {}
