//! Strongly-typed outbound platform effect payloads persisted in the durable
//! outbox.
//!
//! Both `larkline-core` (producer / crash-recovery reconstructor) and
//! `larkline-cli` (transport adapter) share this schema so field drift or
//! malformed card payloads fail fast with a clear permanent error instead of
//! being silently ignored at runtime.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use larkline_kernel::domain::card::RenderedCard;

/// Routing metadata for one outbound platform reply.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutboxReplyRoute {
    pub scope: String,
    pub chat_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_message_id: Option<String>,
}

/// Platform side-effect persisted in `outbox.payload` and delivered by the
/// outbox transport.
///
/// The wire format uses `"kind"` as an adjacent tag so legacy v0.10.0 rows
/// (`"text"`, `"markdown"`, `"card"`, `"card_update"`, `"cards"`) deserialize
/// without migration.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum OutboxEffect {
    Text {
        #[serde(flatten)]
        route: OutboxReplyRoute,
        text: String,
    },
    Markdown {
        #[serde(flatten)]
        route: OutboxReplyRoute,
        markdown: String,
    },
    Card {
        #[serde(flatten)]
        route: OutboxReplyRoute,
        card: RenderedCard,
    },
    CardUpdate {
        #[serde(flatten)]
        route: OutboxReplyRoute,
        message_id: String,
        card: RenderedCard,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        continuation_message_ids: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        retired_card: Option<RenderedCard>,
    },
    Cards {
        #[serde(flatten)]
        route: OutboxReplyRoute,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message_id: Option<String>,
        cards: Vec<RenderedCard>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        continuation_message_ids: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        retired_card: Option<RenderedCard>,
    },
}

impl OutboxEffect {
    /// Wire kind tag (`"text"`, `"markdown"`, `"card"`, `"card_update"`, `"cards"`).
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Text { .. } => "text",
            Self::Markdown { .. } => "markdown",
            Self::Card { .. } => "card",
            Self::CardUpdate { .. } => "card_update",
            Self::Cards { .. } => "cards",
        }
    }

    pub fn route(&self) -> &OutboxReplyRoute {
        match self {
            Self::Text { route, .. }
            | Self::Markdown { route, .. }
            | Self::Card { route, .. }
            | Self::CardUpdate { route, .. }
            | Self::Cards { route, .. } => route,
        }
    }

    /// Decode and validate a persisted outbox payload.
    pub fn from_payload(value: &Value) -> Result<Self, String> {
        let effect: Self = serde_json::from_value(value.clone())
            .map_err(|error| format!("invalid outbox effect payload: {error}"))?;
        if let Self::Cards { cards, .. } = &effect
            && cards.is_empty()
        {
            return Err("cards outbox effect must contain at least one card".to_string());
        }
        Ok(effect)
    }

    /// Serialize into the JSON representation stored in `outbox.payload`.
    pub fn into_payload(&self) -> Value {
        serde_json::to_value(self).expect("OutboxEffect serialization must not fail")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sample_card(text: &str) -> RenderedCard {
        RenderedCard::from_value(json!({
            "schema": "2.0",
            "config": { "update_multi": true },
            "body": { "elements": [{ "tag": "markdown", "content": text }] }
        }))
        .expect("valid card")
    }

    #[test]
    fn round_trips_cards_effect_with_live_continuations() {
        let effect = OutboxEffect::Cards {
            route: OutboxReplyRoute {
                scope: "oc_chat".into(),
                chat_id: "oc_chat".into(),
                source_message_id: Some("om_src".into()),
            },
            message_id: Some("om_first".into()),
            cards: vec![sample_card("one"), sample_card("two")],
            continuation_message_ids: vec!["om_c1".into()],
            retired_card: Some(sample_card("merged")),
        };
        let payload = effect.into_payload();
        assert_eq!(payload["kind"], "cards");
        assert_eq!(payload["message_id"], "om_first");
        let decoded = OutboxEffect::from_payload(&payload).expect("decode");
        assert_eq!(decoded, effect);
    }

    #[test]
    fn decodes_legacy_v010_payloads_without_migration() {
        let legacy = json!({
            "kind": "card_update",
            "scope": "oc_chat",
            "chat_id": "oc_chat",
            "source_message_id": "om_src",
            "message_id": "om_live",
            "card": sample_card("final").as_value(),
        });
        let decoded = OutboxEffect::from_payload(&legacy).expect("decode legacy");
        assert!(matches!(
            decoded,
            OutboxEffect::CardUpdate {
                ref message_id,
                ref continuation_message_ids,
                retired_card: None,
                ..
            } if message_id == "om_live" && continuation_message_ids.is_empty()
        ));
    }

    #[test]
    fn rejects_empty_cards_effect() {
        let empty = json!({
            "kind": "cards",
            "scope": "oc_chat",
            "chat_id": "oc_chat",
            "cards": []
        });
        assert!(OutboxEffect::from_payload(&empty).is_err());
    }
}
