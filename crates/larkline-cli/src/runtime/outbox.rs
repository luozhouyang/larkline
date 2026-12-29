//! Feishu transport for durable outbox entries.
//!
//! The core run loop persists final replies as JSON platform effects; this
//! adapter executes them through the same reply routing used by the legacy
//! path. Failures are reported retryable so the dispatcher applies backoff and
//! eventually dead-letters permanent configuration errors.

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::Value;

use larkline_contract::model::durable::OutboxEntry;
use larkline_contract::ports::platform::PlatformPort;
use larkline_core::application::outbox::{OutboxTransport, OutboxTransportError};
use larkline_core::application::reply;
use larkline_kernel::domain::card::RenderedCard;

pub struct PlatformOutboxTransport {
    transport: Arc<dyn PlatformPort>,
}

impl PlatformOutboxTransport {
    pub fn new(transport: Arc<dyn PlatformPort>) -> Self {
        Self { transport }
    }
}

fn string<'a>(payload: &'a Value, key: &str) -> Result<&'a str, OutboxTransportError> {
    payload
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| OutboxTransportError::permanent(format!("outbox payload missing `{key}`")))
}

fn optional_string<'a>(payload: &'a Value, key: &str) -> Option<&'a str> {
    payload.get(key).and_then(Value::as_str)
}

#[async_trait]
impl OutboxTransport for PlatformOutboxTransport {
    async fn deliver(
        &self,
        entry: &OutboxEntry,
        _idempotency_key: &str,
    ) -> Result<(), OutboxTransportError> {
        let payload = &entry.payload;
        let kind = string(payload, "kind")?;
        let scope = string(payload, "scope")?;
        let chat_id = string(payload, "chat_id")?;
        let source_message_id = optional_string(payload, "source_message_id");

        let result = match kind {
            "text" => {
                let text = string(payload, "text")?;
                reply::send_text(&*self.transport, scope, chat_id, source_message_id, text)
                    .await
                    .map(|_| ())
            }
            "markdown" => {
                let markdown = string(payload, "markdown")?;
                reply::send_markdown(
                    &*self.transport,
                    scope,
                    chat_id,
                    source_message_id,
                    markdown,
                )
                .await
                .map(|_| ())
            }
            "card" => {
                let card: RenderedCard =
                    serde_json::from_value(payload.get("card").cloned().ok_or_else(|| {
                        OutboxTransportError::permanent("card payload missing `card`")
                    })?)
                    .map_err(|error| {
                        OutboxTransportError::permanent(format!("invalid card: {error}"))
                    })?;
                reply::send_card(&*self.transport, scope, chat_id, source_message_id, &card)
                    .await
                    .map(|_| ())
            }
            "card_update" => {
                let message_id = string(payload, "message_id")?;
                let card: RenderedCard =
                    serde_json::from_value(payload.get("card").cloned().ok_or_else(|| {
                        OutboxTransportError::permanent("card_update payload missing `card`")
                    })?)
                    .map_err(|error| {
                        OutboxTransportError::permanent(format!("invalid card: {error}"))
                    })?;
                self.transport
                    .update_card_message(message_id, &card)
                    .await
                    .map(|_| ())
            }
            other => {
                return Err(OutboxTransportError::permanent(format!(
                    "unknown outbox effect kind `{other}`"
                )));
            }
        };

        result.map_err(|error| {
            // Transport failures are retried with backoff; configuration
            // mistakes above fail permanently before reaching the network.
            OutboxTransportError::retryable(error.to_string())
        })
    }
}
