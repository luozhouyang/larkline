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
