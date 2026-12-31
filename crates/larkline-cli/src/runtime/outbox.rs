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
use larkline_core::durable::outbox::{OutboxTransport, OutboxTransportError};
use larkline_core::presentation::reply;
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

/// Deterministic Lark/Feishu message `uuid` (≤50 chars) for one card of an
/// outbox entry. Retries of the same entry derive the same key, so a partial
/// multi-card delivery does not duplicate the cards that already landed.
fn card_idempotency_key(base: &str, index: usize) -> String {
    // FNV-1a is fixed across Rust releases, unlike `DefaultHasher`, so a
    // retry after an upgrade still derives the same Lark `uuid`.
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

#[async_trait]
impl OutboxTransport for PlatformOutboxTransport {
    async fn deliver(
        &self,
        entry: &OutboxEntry,
        idempotency_key: &str,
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
                let key = card_idempotency_key(idempotency_key, 0);
                reply::send_card_keyed(
                    &*self.transport,
                    scope,
                    chat_id,
                    source_message_id,
                    &card,
                    &key,
                )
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
            "cards" => {
                let raw_cards = payload
                    .get("cards")
                    .and_then(Value::as_array)
                    .filter(|cards| !cards.is_empty())
                    .ok_or_else(|| {
                        OutboxTransportError::permanent("cards payload missing `cards`")
                    })?;
                let cards: Vec<RenderedCard> = raw_cards
                    .iter()
                    .cloned()
                    .map(serde_json::from_value)
                    .collect::<Result<_, _>>()
                    .map_err(|error| {
                        OutboxTransportError::permanent(format!("invalid card: {error}"))
                    })?;
                if let Some(message_id) = optional_string(payload, "message_id") {
                    self.transport
                        .update_card_message(message_id, &cards[0])
                        .await
                        .map_err(|error| OutboxTransportError::retryable(error.to_string()))?;
                    reply::send_cards_keyed(
                        &*self.transport,
                        scope,
                        chat_id,
                        source_message_id,
                        &cards[1..],
                        |index| card_idempotency_key(idempotency_key, index + 1),
                    )
                    .await
                    .map(|_| ())
                } else {
                    reply::send_cards_keyed(
                        &*self.transport,
                        scope,
                        chat_id,
                        source_message_id,
                        &cards,
                        |index| card_idempotency_key(idempotency_key, index),
                    )
                    .await
                    .map(|_| ())
                }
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex as StdMutex;

    use async_trait::async_trait;
    use chrono::Utc;
    use larkline_contract::model::durable::{OutboxEntry, OutboxStatus};
    use larkline_contract::ports::platform::{
        PlatformError, PlatformPort, PlatformStream, StreamTarget,
    };
    use larkline_kernel::domain::card::RenderedCard;
    use larkline_kernel::domain::ids::{MessageId, ProfileId};
    use serde_json::json;

    #[derive(Default)]
    struct RecordingPlatform {
        ops: StdMutex<Vec<String>>,
        keys: StdMutex<Vec<String>>,
    }

    impl RecordingPlatform {
        fn ops(&self) -> Vec<String> {
            self.ops.lock().unwrap().clone()
        }

        fn keys(&self) -> Vec<String> {
            self.keys.lock().unwrap().clone()
        }

        fn record(&self, op: impl Into<String>) {
            self.ops.lock().unwrap().push(op.into());
        }

        fn record_key(&self, key: &str) {
            self.keys.lock().unwrap().push(key.to_string());
        }
    }

    fn card_summary(card: &RenderedCard) -> String {
        card.as_value()
            .pointer("/config/summary/content")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    }

    fn card(summary: &str) -> RenderedCard {
        RenderedCard::from_value(json!({
            "schema": "2.0",
            "config": {
                "update_multi": true,
                "summary": { "content": summary },
            },
            "body": { "elements": [
                { "tag": "markdown", "content": summary },
            ] },
        }))
        .expect("valid card")
    }

    fn entry(payload: Value) -> OutboxEntry {
        OutboxEntry {
            id: "outbox-cards".to_string(),
            profile_id: ProfileId::new("bot"),
            conversation_id: None,
            aggregate_id: "turn-1".to_string(),
            aggregate_version: 1,
            destination: "oc_chat".to_string(),
            payload,
            status: OutboxStatus::Pending,
            attempts: 0,
            next_attempt_at: None,
            last_error: None,
            created_at: Utc::now(),
            sent_at: None,
        }
    }

    #[async_trait]
    impl PlatformPort for RecordingPlatform {
        async fn send_text(&self, _: &str, _: String) -> Result<MessageId, PlatformError> {
            Err(PlatformError::other("unexpected send_text"))
        }
        async fn send_dm_text(&self, _: &str, _: String) -> Result<MessageId, PlatformError> {
            Err(PlatformError::other("unexpected send_dm_text"))
        }
        async fn send_markdown(&self, _: &str, _: String) -> Result<MessageId, PlatformError> {
            Err(PlatformError::other("unexpected send_markdown"))
        }
        async fn send_card(
            &self,
            _: &str,
            card: &RenderedCard,
        ) -> Result<MessageId, PlatformError> {
            self.record(format!("send:{}", card_summary(card)));
            Ok(MessageId("om_sent".to_string()))
        }
        async fn reply_text(&self, _: &MessageId, _: String) -> Result<MessageId, PlatformError> {
            Err(PlatformError::other("unexpected reply_text"))
        }
        async fn reply_markdown(
            &self,
            _: &MessageId,
            _: String,
        ) -> Result<MessageId, PlatformError> {
            Err(PlatformError::other("unexpected reply_markdown"))
        }
        async fn reply_card(
            &self,
            parent: &MessageId,
            card: &RenderedCard,
        ) -> Result<MessageId, PlatformError> {
            self.record(format!("reply:{}:{}", parent.0, card_summary(card)));
            Ok(MessageId("om_reply".to_string()))
        }
        async fn send_card_keyed(
            &self,
            _: &str,
            card: &RenderedCard,
            idempotency_key: &str,
        ) -> Result<MessageId, PlatformError> {
            self.record(format!("send:{}", card_summary(card)));
            self.record_key(idempotency_key);
            Ok(MessageId("om_sent".to_string()))
        }
        async fn reply_card_keyed(
            &self,
            parent: &MessageId,
            card: &RenderedCard,
            idempotency_key: &str,
        ) -> Result<MessageId, PlatformError> {
            self.record(format!("reply:{}:{}", parent.0, card_summary(card)));
            self.record_key(idempotency_key);
            Ok(MessageId("om_reply".to_string()))
        }
        async fn send_card_reference(&self, _: &str, _: &str) -> Result<MessageId, PlatformError> {
            Err(PlatformError::other("unexpected send_card_reference"))
        }
        async fn reply_card_reference(
            &self,
            _: &MessageId,
            _: &str,
        ) -> Result<MessageId, PlatformError> {
            Err(PlatformError::other("unexpected reply_card_reference"))
        }
        async fn update_card_message(
            &self,
            message_id: &str,
            card: &RenderedCard,
        ) -> Result<(), PlatformError> {
            self.record(format!("update:{message_id}:{}", card_summary(card)));
            Ok(())
        }
        async fn create_card_entity(&self, _: &RenderedCard) -> Result<String, PlatformError> {
            Err(PlatformError::other("unexpected create_card_entity"))
        }
        async fn start_stream(
            &self,
            _: StreamTarget<'_>,
            _: RenderedCard,
            _: &str,
        ) -> Result<Box<dyn PlatformStream>, PlatformError> {
            Err(PlatformError::other("unexpected start_stream"))
        }
    }

    #[tokio::test]
    async fn cards_payload_updates_first_card_then_sends_continuations_in_order() {
        let platform = Arc::new(RecordingPlatform::default());
        let transport = PlatformOutboxTransport::new(platform.clone());
        let payload = json!({
            "kind": "cards",
            "scope": "oc_chat",
            "chat_id": "oc_chat",
            "source_message_id": "om_src",
            "message_id": "om_stream",
            "cards": [card("first"), card("second"), card("third")],
        });
        transport
            .deliver(&entry(payload), "idem-1")
            .await
            .expect("cards deliver");
        assert_eq!(
            platform.ops(),
            vec!["update:om_stream:first", "send:second", "send:third",]
        );
    }

    #[tokio::test]
    async fn cards_payload_without_update_target_replies_every_card_in_order() {
        let platform = Arc::new(RecordingPlatform::default());
        let transport = PlatformOutboxTransport::new(platform.clone());
        let payload = json!({
            "kind": "cards",
            "scope": "oc_chat:omt_topic",
            "chat_id": "oc_chat",
            "source_message_id": "om_src",
            "cards": [card("first"), card("second")],
        });
        transport
            .deliver(&entry(payload), "idem-2")
            .await
            .expect("threaded cards deliver");
        assert_eq!(
            platform.ops(),
            vec!["reply:om_src:first", "reply:om_src:second"]
        );
    }

    #[test]
    fn card_idempotency_keys_are_fixed_across_releases() {
        // FNV-1a golden values: changing the algorithm or input framing would
        // break deduplication of retries produced by an older build.
        assert_eq!(
            card_idempotency_key("oc_chat:turn-1:1", 0),
            "lk-d2d51241961e8250"
        );
        assert_eq!(
            card_idempotency_key("oc_chat:turn-1:1", 1),
            "lk-f1cfd94aa10dcc71"
        );
    }

    #[tokio::test]
    async fn six_cards_deliver_in_order_with_stable_idempotency_keys() {
        let platform = Arc::new(RecordingPlatform::default());
        let transport = PlatformOutboxTransport::new(platform.clone());
        let payload = json!({
            "kind": "cards",
            "scope": "oc_chat",
            "chat_id": "oc_chat",
            "source_message_id": "om_src",
            "message_id": "om_stream",
            "cards": [
                card("first"),
                card("second"),
                card("third"),
                card("fourth"),
                card("fifth"),
                card("sixth"),
            ],
        });
        let entry = entry(payload);
        transport
            .deliver(&entry, "idem-many")
            .await
            .expect("six cards deliver");
        assert_eq!(
            platform.ops(),
            vec![
                "update:om_stream:first",
                "send:second",
                "send:third",
                "send:fourth",
                "send:fifth",
                "send:sixth",
            ]
        );
        let keys = platform.keys();
        assert_eq!(keys.len(), 5, "one key per continuation card");
        let mut unique = keys.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(unique.len(), keys.len(), "keys must be distinct per card");
        assert!(
            keys.iter()
                .all(|key| !key.is_empty() && key.chars().count() <= 50),
            "keys must fit Lark's uuid limit: {keys:?}"
        );

        // A retry after a partial failure reuses the exact same keys, so Lark
        // de-duplicates the cards that already landed.
        transport
            .deliver(&entry, "idem-many")
            .await
            .expect("retry six cards deliver");
        let retried = platform.keys();
        assert_eq!(retried.len(), 10);
        assert_eq!(&retried[5..], keys.as_slice());
    }

    #[tokio::test]
    async fn cards_payload_without_cards_is_permanent_error() {
        let platform = Arc::new(RecordingPlatform::default());
        let transport = PlatformOutboxTransport::new(platform);
        let payload = json!({
            "kind": "cards",
            "scope": "oc_chat",
            "chat_id": "oc_chat",
            "cards": [],
        });
        let error = transport
            .deliver(&entry(payload), "idem-3")
            .await
            .expect_err("empty cards must fail");
        assert!(!error.retryable, "{error:?}");
    }
}
