//! Bridge-facing specialization of the core pending store over
//! `lark_channel::message::NormalizedMessage`.

pub use larkline_core::pending_store::{
    DEFAULT_PENDING_TTL, PENDING_FILE_VERSION, PendingLoadStats,
};

pub type PendingStore =
    larkline_core::pending_store::PendingStore<lark_channel::message::NormalizedMessage>;
pub type LoadedPending =
    larkline_core::pending_store::LoadedPending<lark_channel::message::NormalizedMessage>;

#[cfg(test)]
mod tests {
    use super::*;
    use lark_channel::message::NormalizedMessage;
    use serde_json::Value;
    use serde_json::json;
    use std::fs;
    use std::time::Duration;

    fn message(id: &str, chat_id: &str, text: &str) -> NormalizedMessage {
        serde_json::from_value(json!({
            "message_id": id,
            "chat_id": chat_id,
            "chat_type": "p2p",
            "sender_id": "ou_user",
            "sender": { "open_id": "ou_user", "sender_type": "user" },
            "text": text,
            "raw": { "event": { "secret": "do-not-persist" } },
            "raw_content": "{\"secret\":\"do-not-persist\"}"
        }))
        .expect("normalized message fixture")
    }

    #[test]
    fn round_trips_scopes_and_order() {
        let dir = tempfile::tempdir().unwrap();
        let store = PendingStore::new(dir.path().join("pending.json"));
        let now = 1_700_000_000_000;
        let scopes = vec![
            (
                "oc_a".to_string(),
                vec![
                    message("om_1", "oc_a", "first"),
                    message("om_2", "oc_a", "second"),
                ],
            ),
            (
                "oc_b:omt_1".to_string(),
                vec![message("om_3", "oc_b", "third")],
            ),
        ];
        store.save(&scopes, now).unwrap();

        let loaded = store.load(now + 1_000);
        assert_eq!(loaded.stats.restored, 3);
        assert_eq!(loaded.stats.expired, 0);
        assert_eq!(loaded.stats.invalid, 0);
        assert!(!loaded.stats.corrupt);
        assert_eq!(loaded.scopes.len(), 2);
        let (scope, messages) = &loaded.scopes[0];
        assert_eq!(scope, "oc_a");
        assert_eq!(
            messages
                .iter()
                .map(|message| message.text.as_str())
                .collect::<Vec<_>>(),
            vec!["first", "second"]
        );

        // The raw platform payload never reaches the file.
        let raw_file = fs::read_to_string(store.path()).unwrap();
        let parsed: Value = serde_json::from_str(&raw_file).unwrap();
        let stored_message = &parsed["scopes"]["oc_a"][0]["message"];
        assert!(stored_message.get("raw").is_none());
        assert!(stored_message.get("raw_content").is_none());
        assert!(stored_message.get("content").is_none());
        assert!(!raw_file.contains("do-not-persist"));
    }

    #[test]
    fn expires_a_stale_file() {
        let dir = tempfile::tempdir().unwrap();
        let store =
            PendingStore::new(dir.path().join("pending.json")).with_ttl(Duration::from_secs(60));
        let then = 1_700_000_000_000;
        store
            .save(
                &[("oc_a".to_string(), vec![message("om_1", "oc_a", "old")])],
                then,
            )
            .unwrap();

        let loaded = store.load(then + 61_000);
        assert!(loaded.scopes.is_empty());
        assert_eq!(loaded.stats.expired, 1);
    }

    #[test]
    fn expires_each_message_independently() {
        let dir = tempfile::tempdir().unwrap();
        let store =
            PendingStore::new(dir.path().join("pending.json")).with_ttl(Duration::from_secs(60));
        let then = 1_700_000_000_000;
        store
            .save(
                &[("oc_a".to_string(), vec![message("om_old", "oc_a", "old")])],
                then,
            )
            .unwrap();
        // A later queue mutation must not refresh the old message's age.
        store
            .save(
                &[(
                    "oc_a".to_string(),
                    vec![
                        message("om_old", "oc_a", "old"),
                        message("om_new", "oc_a", "new"),
                    ],
                )],
                then + 120_000,
            )
            .unwrap();

        let loaded = store.load(then + 130_000);
        assert_eq!(loaded.stats.expired, 1);
        assert_eq!(loaded.stats.restored, 1);
        assert_eq!(loaded.scopes.len(), 1);
        let (_, messages) = &loaded.scopes[0];
        assert_eq!(messages[0].text, "new");

        let raw_file = fs::read_to_string(store.path()).unwrap();
        let parsed: Value = serde_json::from_str(&raw_file).unwrap();
        assert_eq!(parsed["scopes"]["oc_a"][0]["queuedAtMs"], then);
        assert_eq!(parsed["scopes"]["oc_a"][1]["queuedAtMs"], then + 120_000);
    }

    #[test]
    fn a_corrupt_file_is_empty_and_does_not_panic() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pending.json");
        fs::write(&path, "{not json").unwrap();
        let loaded = PendingStore::new(&path).load(0);
        assert!(loaded.scopes.is_empty());
        assert!(loaded.stats.corrupt);
    }

    #[test]
    fn a_future_version_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pending.json");
        fs::write(
            &path,
            serde_json::to_vec(&json!({
                "version": PENDING_FILE_VERSION + 1,
                "savedAtMs": 1,
                "scopes": {}
            }))
            .unwrap(),
        )
        .unwrap();
        let loaded = PendingStore::new(&path).load(2);
        assert!(loaded.scopes.is_empty());
        assert!(loaded.stats.corrupt);
    }

    #[test]
    fn an_unreadable_message_is_skipped_without_losing_the_rest() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pending.json");
        let valid = serde_json::to_value(message("om_1", "oc_a", "ok")).unwrap();
        fs::write(
            &path,
            serde_json::to_vec(&json!({
                "version": PENDING_FILE_VERSION,
                "savedAtMs": 1_000,
                "scopes": { "oc_a": [
                    { "queuedAtMs": 1_000, "message": valid },
                    { "queuedAtMs": 1_000, "message": { "nope": true } }
                ] }
            }))
            .unwrap(),
        )
        .unwrap();
        let loaded = PendingStore::new(&path).load(2_000);
        assert_eq!(loaded.stats.restored, 1);
        assert_eq!(loaded.stats.invalid, 1);
        assert_eq!(loaded.scopes[0].1[0].text, "ok");
    }
}
