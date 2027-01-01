//! Feishu transport for durable outbox entries.
//!
//! The core run loop persists final replies as JSON platform effects; this
//! adapter executes them through the same reply routing used by the legacy
//! path. Failures are reported retryable so the dispatcher applies backoff and
//! eventually dead-letters permanent configuration errors.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;

use larkline_contract::model::durable::OutboxEntry;
use larkline_contract::model::outbox::OutboxEffect;
use larkline_contract::ports::platform::PlatformPort;
use larkline_core::durable::outbox::{OutboxTransport, OutboxTransportError};
use larkline_core::presentation::reply::{self, StaticDeckDelivery, card_idempotency_key};

pub struct PlatformOutboxTransport {
    transport: Arc<dyn PlatformPort>,
}

impl PlatformOutboxTransport {
    pub fn new(transport: Arc<dyn PlatformPort>) -> Self {
        Self { transport }
    }
}

#[async_trait]
impl OutboxTransport for PlatformOutboxTransport {
    async fn deliver(
        &self,
        entry: &OutboxEntry,
        idempotency_key: &str,
    ) -> Result<(), OutboxTransportError> {
        let effect =
            OutboxEffect::from_payload(&entry.payload).map_err(OutboxTransportError::permanent)?;

        let result = match effect {
            OutboxEffect::Text { route, text } => {
                let key = card_idempotency_key(idempotency_key, 0);
                reply::send_text_keyed(
                    &*self.transport,
                    &route.scope,
                    &route.chat_id,
                    route.source_message_id.as_deref(),
                    text,
                    &key,
                )
                .await
                .map(|_| ())
            }
            OutboxEffect::Markdown { route, markdown } => {
                let key = card_idempotency_key(idempotency_key, 0);
                reply::send_markdown_keyed(
                    &*self.transport,
                    &route.scope,
                    &route.chat_id,
                    route.source_message_id.as_deref(),
                    markdown,
                    &key,
                )
                .await
                .map(|_| ())
            }
            OutboxEffect::Card { route, card } => {
                let key = card_idempotency_key(idempotency_key, 0);
                reply::send_card_keyed(
                    &*self.transport,
                    &route.scope,
                    &route.chat_id,
                    route.source_message_id.as_deref(),
                    &card,
                    &key,
                )
                .await
                .map(|_| ())
            }
            OutboxEffect::CardUpdate {
                route,
                message_id,
                card,
                continuation_message_ids,
                retired_card,
            } => {
                reply::deliver_static_deck(
                    &*self.transport,
                    StaticDeckDelivery {
                        scope: &route.scope,
                        chat_id: &route.chat_id,
                        source_message_id: route.source_message_id.as_deref(),
                        primary_message_id: Some(message_id.as_str()),
                        continuation_message_ids: &continuation_message_ids,
                        cards: std::slice::from_ref(&card),
                        retired_card: retired_card.as_ref(),
                        idempotency_key: Some(idempotency_key),
                    },
                )
                .await
            }
            OutboxEffect::Cards {
                route,
                message_id,
                cards,
                continuation_message_ids,
                retired_card,
            } => {
                reply::deliver_static_deck(
                    &*self.transport,
                    StaticDeckDelivery {
                        scope: &route.scope,
                        chat_id: &route.chat_id,
                        source_message_id: route.source_message_id.as_deref(),
                        primary_message_id: message_id.as_deref(),
                        continuation_message_ids: &continuation_message_ids,
                        cards: &cards,
                        retired_card: retired_card.as_ref(),
                        idempotency_key: Some(idempotency_key),
                    },
                )
                .await
            }
        };

        result.map_err(|error| {
            if error.is_permanent() {
                OutboxTransportError::permanent(error.to_string())
            } else if error.is_rate_limited() {
                OutboxTransportError::retryable_after(error.to_string(), Duration::from_secs(2))
            } else {
                OutboxTransportError::retryable(error.to_string())
            }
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
    use serde_json::{Value, json};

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
        async fn send_text_keyed(
            &self,
            _: &str,
            text: String,
            idempotency_key: &str,
        ) -> Result<MessageId, PlatformError> {
            self.record(format!("send_text:{text}"));
            self.record_key(idempotency_key);
            Ok(MessageId("om_text".to_string()))
        }
        async fn reply_text_keyed(
            &self,
            parent: &MessageId,
            text: String,
            idempotency_key: &str,
        ) -> Result<MessageId, PlatformError> {
            self.record(format!("reply_text:{}:{text}", parent.0));
            self.record_key(idempotency_key);
            Ok(MessageId("om_reply_text".to_string()))
        }
        async fn send_markdown_keyed(
            &self,
            _: &str,
            markdown: String,
            idempotency_key: &str,
        ) -> Result<MessageId, PlatformError> {
            self.record(format!("send_markdown:{markdown}"));
            self.record_key(idempotency_key);
            Ok(MessageId("om_md".to_string()))
        }
        async fn reply_markdown_keyed(
            &self,
            parent: &MessageId,
            markdown: String,
            idempotency_key: &str,
        ) -> Result<MessageId, PlatformError> {
            self.record(format!("reply_markdown:{}:{markdown}", parent.0));
            self.record_key(idempotency_key);
            Ok(MessageId("om_reply_md".to_string()))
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
    async fn cards_payload_reuses_live_continuation_cards_and_retires_orphans() {
        let platform = Arc::new(RecordingPlatform::default());
        let transport = PlatformOutboxTransport::new(platform.clone());
        let payload = json!({
            "kind": "cards",
            "scope": "oc_chat",
            "chat_id": "oc_chat",
            "source_message_id": "om_src",
            "message_id": "om_stream",
            "cards": [card("first"), card("second")],
            "continuation_message_ids": ["om_live_1", "om_live_2"],
            "retired_card": card("merged").as_value(),
        });
        transport
            .deliver(&entry(payload), "idem-live")
            .await
            .expect("cards deliver");
        assert_eq!(
            platform.ops(),
            vec![
                "update:om_stream:first",
                "update:om_live_1:second",
                "update:om_live_2:merged",
            ]
        );
        assert!(platform.keys().is_empty());
    }

    #[tokio::test]
    async fn cards_payload_sends_only_new_continuations_beyond_live_slots() {
        let platform = Arc::new(RecordingPlatform::default());
        let transport = PlatformOutboxTransport::new(platform.clone());
        let payload = json!({
            "kind": "cards",
            "scope": "oc_chat",
            "chat_id": "oc_chat",
            "source_message_id": "om_src",
            "message_id": "om_stream",
            "cards": [card("first"), card("second"), card("third")],
            "continuation_message_ids": ["om_live_1"],
            "retired_card": card("merged").as_value(),
        });
        transport
            .deliver(&entry(payload), "idem-grow")
            .await
            .expect("cards deliver");
        assert_eq!(
            platform.ops(),
            vec![
                "update:om_stream:first",
                "update:om_live_1:second",
                "send:third",
            ]
        );
        assert_eq!(platform.keys(), vec![card_idempotency_key("idem-grow", 2)]);
    }

    #[tokio::test]
    async fn card_update_retires_live_continuation_cards() {
        let platform = Arc::new(RecordingPlatform::default());
        let transport = PlatformOutboxTransport::new(platform.clone());
        let payload = json!({
            "kind": "card_update",
            "scope": "oc_chat",
            "chat_id": "oc_chat",
            "source_message_id": "om_src",
            "message_id": "om_stream",
            "card": card("final"),
            "continuation_message_ids": ["om_live_1"],
            "retired_card": card("merged").as_value(),
        });
        transport
            .deliver(&entry(payload), "idem-shrink")
            .await
            .expect("card_update deliver");
        assert_eq!(
            platform.ops(),
            vec!["update:om_stream:final", "update:om_live_1:merged"]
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

    #[tokio::test]
    async fn text_and_markdown_deliveries_use_deterministic_idempotency_keys() {
        let platform = Arc::new(RecordingPlatform::default());
        let transport = PlatformOutboxTransport::new(platform.clone());

        let text_payload = json!({
            "kind": "text",
            "scope": "oc_chat",
            "chat_id": "oc_chat",
            "text": "hello world",
        });
        transport
            .deliver(&entry(text_payload), "idem-text-1")
            .await
            .expect("text delivers with key");

        let md_payload = json!({
            "kind": "markdown",
            "scope": "oc_chat:omt_topic",
            "chat_id": "oc_chat",
            "source_message_id": "om_src",
            "markdown": "**bold**",
        });
        transport
            .deliver(&entry(md_payload), "idem-md-1")
            .await
            .expect("markdown delivers with key");

        assert_eq!(
            platform.ops(),
            vec!["send_text:hello world", "reply_markdown:om_src:**bold**"]
        );
        let keys = platform.keys();
        assert_eq!(keys.len(), 2);
        assert_eq!(keys[0], card_idempotency_key("idem-text-1", 0));
        assert_eq!(keys[1], card_idempotency_key("idem-md-1", 0));
    }

    #[tokio::test]
    async fn card_update_falls_back_to_fresh_keyed_card_when_target_unavailable() {
        struct MissingUpdatePlatform {
            sent: StdMutex<Vec<String>>,
            keys: StdMutex<Vec<String>>,
        }

        #[async_trait]
        impl PlatformPort for MissingUpdatePlatform {
            async fn send_text(&self, _: &str, _: String) -> Result<MessageId, PlatformError> {
                Err(PlatformError::other("unexpected"))
            }
            async fn send_dm_text(&self, _: &str, _: String) -> Result<MessageId, PlatformError> {
                Err(PlatformError::other("unexpected"))
            }
            async fn send_markdown(&self, _: &str, _: String) -> Result<MessageId, PlatformError> {
                Err(PlatformError::other("unexpected"))
            }
            async fn send_card(
                &self,
                _: &str,
                _: &RenderedCard,
            ) -> Result<MessageId, PlatformError> {
                Err(PlatformError::other("unexpected"))
            }
            async fn reply_text(
                &self,
                _: &MessageId,
                _: String,
            ) -> Result<MessageId, PlatformError> {
                Err(PlatformError::other("unexpected"))
            }
            async fn reply_markdown(
                &self,
                _: &MessageId,
                _: String,
            ) -> Result<MessageId, PlatformError> {
                Err(PlatformError::other("unexpected"))
            }
            async fn reply_card(
                &self,
                _: &MessageId,
                _: &RenderedCard,
            ) -> Result<MessageId, PlatformError> {
                Err(PlatformError::other("unexpected"))
            }
            async fn send_card_keyed(
                &self,
                chat_id: &str,
                card: &RenderedCard,
                idempotency_key: &str,
            ) -> Result<MessageId, PlatformError> {
                self.sent
                    .lock()
                    .unwrap()
                    .push(format!("{chat_id}:{}", card_summary(card)));
                self.keys.lock().unwrap().push(idempotency_key.to_string());
                Ok(MessageId("om_fallback".to_string()))
            }
            async fn send_card_reference(
                &self,
                _: &str,
                _: &str,
            ) -> Result<MessageId, PlatformError> {
                Err(PlatformError::other("unexpected"))
            }
            async fn reply_card_reference(
                &self,
                _: &MessageId,
                _: &str,
            ) -> Result<MessageId, PlatformError> {
                Err(PlatformError::other("unexpected"))
            }
            async fn update_card_message(
                &self,
                message_id: &str,
                _: &RenderedCard,
            ) -> Result<(), PlatformError> {
                Err(PlatformError::NotFound(format!(
                    "message {message_id} recalled"
                )))
            }
            async fn create_card_entity(&self, _: &RenderedCard) -> Result<String, PlatformError> {
                Err(PlatformError::other("unexpected"))
            }
            async fn start_stream(
                &self,
                _: StreamTarget<'_>,
                _: RenderedCard,
                _: &str,
            ) -> Result<Box<dyn PlatformStream>, PlatformError> {
                Err(PlatformError::other("unexpected"))
            }
        }

        let platform = Arc::new(MissingUpdatePlatform {
            sent: StdMutex::new(Vec::new()),
            keys: StdMutex::new(Vec::new()),
        });
        let transport = PlatformOutboxTransport::new(platform.clone());
        let payload = json!({
            "kind": "card_update",
            "scope": "oc_chat",
            "chat_id": "oc_chat",
            "message_id": "om_deleted",
            "card": card("final answer"),
        });
        transport
            .deliver(&entry(payload), "idem-fallback-1")
            .await
            .expect("unavailable update target must fall back to fresh keyed card");
        assert_eq!(
            platform.sent.lock().unwrap().as_slice(),
            &["oc_chat:final answer"]
        );
        assert_eq!(
            platform.keys.lock().unwrap().as_slice(),
            &[card_idempotency_key("idem-fallback-1", 0)]
        );
    }

    #[test]
    fn platform_error_classification_separates_permanent_from_retryable() {
        assert!(PlatformError::BadRequest("bad".into()).is_permanent());
        assert!(PlatformError::NotFound("missing".into()).is_permanent());
        assert!(PlatformError::PermissionDenied("denied".into()).is_permanent());
        assert!(!PlatformError::RateLimited("429".into()).is_permanent());
        assert!(!PlatformError::Other("timeout".into()).is_permanent());
    }

    #[tokio::test]
    async fn mid_deck_unavailable_continuation_triggers_suffix_rollover_preserving_order() {
        use larkline_kernel::domain::card::RenderedCard;

        struct MidMissingPlatform {
            ops: StdMutex<Vec<String>>,
            keys: StdMutex<Vec<String>>,
        }

        #[async_trait]
        impl PlatformPort for MidMissingPlatform {
            async fn send_text(&self, _: &str, _: String) -> Result<MessageId, PlatformError> {
                Err(PlatformError::other("unexpected"))
            }
            async fn send_dm_text(&self, _: &str, _: String) -> Result<MessageId, PlatformError> {
                Err(PlatformError::other("unexpected"))
            }
            async fn send_markdown(&self, _: &str, _: String) -> Result<MessageId, PlatformError> {
                Err(PlatformError::other("unexpected"))
            }
            async fn send_card(
                &self,
                _: &str,
                _: &RenderedCard,
            ) -> Result<MessageId, PlatformError> {
                Err(PlatformError::other("unexpected"))
            }
            async fn reply_text(
                &self,
                _: &MessageId,
                _: String,
            ) -> Result<MessageId, PlatformError> {
                Err(PlatformError::other("unexpected"))
            }
            async fn reply_markdown(
                &self,
                _: &MessageId,
                _: String,
            ) -> Result<MessageId, PlatformError> {
                Err(PlatformError::other("unexpected"))
            }
            async fn reply_card(
                &self,
                _: &MessageId,
                _: &RenderedCard,
            ) -> Result<MessageId, PlatformError> {
                Err(PlatformError::other("unexpected"))
            }
            async fn send_card_keyed(
                &self,
                _: &str,
                card: &RenderedCard,
                idempotency_key: &str,
            ) -> Result<MessageId, PlatformError> {
                self.ops
                    .lock()
                    .unwrap()
                    .push(format!("send:{}", card_summary(card)));
                self.keys.lock().unwrap().push(idempotency_key.to_string());
                Ok(MessageId("om_new".to_string()))
            }
            async fn send_card_reference(
                &self,
                _: &str,
                _: &str,
            ) -> Result<MessageId, PlatformError> {
                Err(PlatformError::other("unexpected"))
            }
            async fn reply_card_reference(
                &self,
                _: &MessageId,
                _: &str,
            ) -> Result<MessageId, PlatformError> {
                Err(PlatformError::other("unexpected"))
            }
            async fn update_card_message(
                &self,
                message_id: &str,
                card: &RenderedCard,
            ) -> Result<(), PlatformError> {
                if message_id == "om_live_1" {
                    return Err(PlatformError::NotFound("om_live_1 deleted".into()));
                }
                self.ops
                    .lock()
                    .unwrap()
                    .push(format!("update:{message_id}:{}", card_summary(card)));
                Ok(())
            }
            async fn create_card_entity(&self, _: &RenderedCard) -> Result<String, PlatformError> {
                Err(PlatformError::other("unexpected"))
            }
            async fn start_stream(
                &self,
                _: StreamTarget<'_>,
                _: RenderedCard,
                _: &str,
            ) -> Result<Box<dyn PlatformStream>, PlatformError> {
                Err(PlatformError::other("unexpected"))
            }
        }

        let platform = Arc::new(MidMissingPlatform {
            ops: StdMutex::new(Vec::new()),
            keys: StdMutex::new(Vec::new()),
        });
        let transport = PlatformOutboxTransport::new(platform.clone());
        let payload = json!({
            "kind": "cards",
            "scope": "oc_chat",
            "chat_id": "oc_chat",
            "message_id": "om_stream",
            "cards": [card("c0"), card("c1"), card("c2")],
            "continuation_message_ids": ["om_live_1", "om_live_2"],
            "retired_card": card("merged").as_value(),
        });
        transport
            .deliver(&entry(payload), "idem-rollover")
            .await
            .expect("suffix rollover must succeed");
        // c0 updated in place, c1+c2 sent fresh in order at bottom of chat,
        // old om_live_2 retired so chat never reads c0 -> c2 -> c1.
        assert_eq!(
            platform.ops.lock().unwrap().as_slice(),
            &[
                "update:om_stream:c0",
                "send:c1",
                "send:c2",
                "update:om_live_2:merged",
            ]
        );
        assert_eq!(
            platform.keys.lock().unwrap().as_slice(),
            &[
                card_idempotency_key("idem-rollover", 1),
                card_idempotency_key("idem-rollover", 2),
            ]
        );
    }
}
