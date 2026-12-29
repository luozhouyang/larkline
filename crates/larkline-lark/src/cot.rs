//! Chain-of-thought (COT) process messages (`im/v1/message_cot`).
//!
//! Port of `CotClient` from `src/bot/cot.ts`. Feishu renders a live "过程消息"
//! bubble from a stream of structured events; the bubble is created once per
//! run, appended to with batched [`CotEvent`]s, and completed (or failed) when
//! the run settles.
//!
//! Three wire details matter and are carried over verbatim:
//!
//! * `message_cot` only accepts `receive_id_type=chat_id`. A thread id
//!   (`omt_…`) is **not** a valid receive type for this endpoint; topic
//!   placement comes from `origin_message_id`, whose thread the bubble
//!   inherits.
//! * Create returns `cot_id` + `message_id`; both are needed for every later
//!   call. A `code=0` response missing either id is treated as a failure (a
//!   retry could create a duplicate bubble).
//! * `complete` takes the reason as a query parameter. The TypeScript bridge
//!   only ever sends `done` or `error`; there is no separate cancel endpoint,
//!   so a cancelled/interrupted run completes through
//!   [`CotCompleteReason::Error`].
//!
//! The trait [`CotTransport`] exists so the bridge publisher can be tested
//! against an in-memory fake without a network or an HTTP server.

use async_trait::async_trait;
use reqwest::Method;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::rest::{RestClient, RestError, RestResult};

/// Create endpoint. `receive_id_type=chat_id` is part of the path.
pub const COT_CREATE_PATH: &str = "/open-apis/im/v1/message_cot?receive_id_type=chat_id";
/// Append endpoint (one batch of events per call).
pub const COT_UPDATE_PATH: &str = "/open-apis/im/v1/message_cot";

pub use larkline_contract::model::cot::{
    CotCompleteReason, CotEvent, CotEventType, CotRef, now_ms,
};

/// The three COT operations the publisher needs.
///
/// Implemented for [`CotClient`] over the real REST client, and by the bridge
/// test suite with an in-memory fake.
#[async_trait]
pub trait CotTransport: Send + Sync {
    /// Create the bubble and return its reference.
    async fn create(&self, chat_id: &str, origin_message_id: Option<&str>) -> RestResult<CotRef>;

    /// Append one batch of events to the bubble.
    async fn update(&self, reference: &CotRef, events: &[CotEvent]) -> RestResult<()>;

    /// Complete the bubble with `reason`.
    async fn complete(&self, reference: &CotRef, reason: CotCompleteReason) -> RestResult<()>;
}

/// Typed client for the COT endpoints.
#[derive(Clone)]
pub struct CotClient {
    rest: RestClient,
}

impl CotClient {
    /// Wrap a REST client (the tenant token cache is shared).
    pub fn new(rest: RestClient) -> Self {
        Self { rest }
    }

    /// Underlying REST client (for callers that need the raw surface).
    pub fn rest(&self) -> &RestClient {
        &self.rest
    }

    /// Create the bubble for `chat_id`, originating from `origin_message_id`.
    ///
    /// `receive_id_type` is always `chat_id`; the origin message only decides
    /// which thread the bubble inherits (see the module docs).
    pub async fn create(
        &self,
        chat_id: &str,
        origin_message_id: Option<&str>,
    ) -> RestResult<CotRef> {
        let body = create_body(chat_id, origin_message_id);
        let data = self.rest.post(COT_CREATE_PATH, &body).await?;
        parse_created(&data)
    }

    /// Append `events` to `reference`. An empty batch is a no-op, like TS.
    pub async fn update(&self, reference: &CotRef, events: &[CotEvent]) -> RestResult<()> {
        if events.is_empty() {
            return Ok(());
        }
        let body = update_body(reference, events);
        self.rest
            .request(Method::PUT, COT_UPDATE_PATH, Some(&body), &[])
            .await
            .map(|_| ())
    }

    /// Cancel the bubble.
    ///
    /// There is no separate cancel endpoint: the TypeScript publisher reports
    /// a stopped/interrupted run by completing with `reason=error`
    /// (`finish('error')`), so `cancel` is that operation by name.
    pub async fn cancel(&self, reference: &CotRef) -> RestResult<()> {
        self.complete(reference, CotCompleteReason::Error).await
    }

    /// Complete (or fail) the bubble.
    pub async fn complete(&self, reference: &CotRef, reason: CotCompleteReason) -> RestResult<()> {
        let reason = reason.as_str();
        self.rest
            .request(
                Method::POST,
                &complete_path(&reference.cot_id),
                None,
                &[
                    ("message_id", reference.message_id.as_str()),
                    ("reason", reason),
                ],
            )
            .await
            .map(|_| ())
    }
}

#[async_trait]
impl CotTransport for CotClient {
    async fn create(&self, chat_id: &str, origin_message_id: Option<&str>) -> RestResult<CotRef> {
        CotClient::create(self, chat_id, origin_message_id).await
    }

    async fn update(&self, reference: &CotRef, events: &[CotEvent]) -> RestResult<()> {
        CotClient::update(self, reference, events).await
    }

    async fn complete(&self, reference: &CotRef, reason: CotCompleteReason) -> RestResult<()> {
        CotClient::complete(self, reference, reason).await
    }
}

/// Request body for `create`.
fn create_body(chat_id: &str, origin_message_id: Option<&str>) -> Value {
    match origin_message_id {
        Some(origin) => json!({ "receive_id": chat_id, "origin_message_id": origin }),
        None => json!({ "receive_id": chat_id }),
    }
}

/// Request body for `update`.
fn update_body(reference: &CotRef, events: &[CotEvent]) -> Value {
    json!({
        "cot_id": reference.cot_id,
        "message_id": reference.message_id,
        "events": events,
    })
}

/// Path (including the escaped id) for `complete`.
fn complete_path(cot_id: &str) -> String {
    format!(
        "/open-apis/im/v1/message_cot/complete/{}",
        encode_path_segment(cot_id)
    )
}

/// Parse the create response, tolerating camelCase ids.
fn parse_created(data: &Value) -> RestResult<CotRef> {
    #[derive(Deserialize)]
    struct Created {
        #[serde(alias = "cotId")]
        cot_id: Option<String>,
        #[serde(alias = "messageId")]
        message_id: Option<String>,
    }

    let parsed: Created = serde_json::from_value(data.clone()).unwrap_or(Created {
        cot_id: None,
        message_id: None,
    });
    match (parsed.cot_id, parsed.message_id) {
        (Some(cot_id), Some(message_id)) if !cot_id.is_empty() && !message_id.is_empty() => {
            Ok(CotRef { cot_id, message_id })
        }
        _ => Err(RestError::Message(format!(
            "create message_cot response is missing ids: {}",
            truncate(&data.to_string(), 200)
        ))),
    }
}

/// Percent-encode one path segment, keeping RFC 3986 unreserved characters.
///
/// The TypeScript client uses `encodeURIComponent`; a COT id is normally
/// `cot_…`, so this only matters for defensive hygiene.
fn encode_path_segment(value: &str) -> String {
    const UNRESERVED: &[u8] = b"-._~";
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || UNRESERVED.contains(&byte) {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn truncate(value: &str, max: usize) -> String {
    if value.chars().count() <= max {
        value.to_string()
    } else {
        let mut out: String = value.chars().take(max).collect();
        out.push('…');
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reference() -> CotRef {
        CotRef::new("cot_abc", "om_bubble")
    }

    fn event(event_type: CotEventType, content: Value, timestamp: i64) -> CotEvent {
        CotEvent::json(event_type, content, timestamp)
    }

    #[test]
    fn create_request_targets_the_chat_receive_type_and_keeps_the_origin() {
        // TS test: `receive_id_type=chat_id` is in the path and `thread_id`
        // never appears; the origin message id carries topic placement.
        assert!(COT_CREATE_PATH.contains("receive_id_type=chat_id"));
        assert!(!COT_CREATE_PATH.contains("thread_id"));

        assert_eq!(
            create_body("oc_chat", Some("om_origin")),
            json!({ "receive_id": "oc_chat", "origin_message_id": "om_origin" })
        );
        // Without an origin the key is omitted (not sent as null).
        assert_eq!(
            create_body("oc_chat", None),
            json!({ "receive_id": "oc_chat" })
        );
    }

    #[test]
    fn update_body_carries_the_ref_and_the_event_batch() {
        let events = vec![event(
            CotEventType::TextMessageContent,
            json!({ "messageId": "text-run-1", "delta": "hi" }),
            1234,
        )];
        assert_eq!(
            update_body(&reference(), &events),
            json!({
                "cot_id": "cot_abc",
                "message_id": "om_bubble",
                "events": [{
                    "event_type": "TEXT_MESSAGE_CONTENT",
                    "content": "{\"messageId\":\"text-run-1\",\"delta\":\"hi\"}",
                    "timestamp": 1234,
                }],
            })
        );
    }

    #[test]
    fn complete_path_escapes_the_cot_id_and_uses_the_ts_reasons() {
        assert_eq!(
            complete_path("cot_abc"),
            "/open-apis/im/v1/message_cot/complete/cot_abc"
        );
        // Ids with an unsafe byte are escaped like `encodeURIComponent`.
        assert_eq!(
            complete_path("cot a/b"),
            "/open-apis/im/v1/message_cot/complete/cot%20a%2Fb"
        );
        // The complete call keeps the message id and reason in the query.
        assert_eq!(CotCompleteReason::Done.as_str(), "done");
        assert_eq!(CotCompleteReason::Error.as_str(), "error");
        assert_eq!(CotCompleteReason::from(true), CotCompleteReason::Done);
        assert_eq!(CotCompleteReason::from(false), CotCompleteReason::Error);
    }

    #[test]
    fn event_types_match_the_typescript_strings() {
        assert_eq!(CotEventType::RunStarted.as_str(), "RUN_STARTED");
        assert_eq!(CotEventType::StepStarted.as_str(), "STEP_STARTED");
        assert_eq!(CotEventType::StepFinished.as_str(), "STEP_FINISHED");
        assert_eq!(
            CotEventType::ReasoningMessageStart.as_str(),
            "REASONING_MESSAGE_START"
        );
        assert_eq!(
            CotEventType::ReasoningMessageContent.as_str(),
            "REASONING_MESSAGE_CONTENT"
        );
        assert_eq!(
            CotEventType::ReasoningMessageEnd.as_str(),
            "REASONING_MESSAGE_END"
        );
        assert_eq!(CotEventType::ToolCallStart.as_str(), "TOOL_CALL_START");
        assert_eq!(CotEventType::ToolCallArgs.as_str(), "TOOL_CALL_ARGS");
        assert_eq!(CotEventType::ToolCallEnd.as_str(), "TOOL_CALL_END");
        assert_eq!(CotEventType::ToolCallResult.as_str(), "TOOL_CALL_RESULT");
        assert_eq!(
            CotEventType::TextMessageStart.as_str(),
            "TEXT_MESSAGE_START"
        );
        assert_eq!(CotEventType::TextMessageEnd.as_str(), "TEXT_MESSAGE_END");
        assert_eq!(CotEventType::RunFinished.as_str(), "RUN_FINISHED");
        assert_eq!(CotEventType::RunError.as_str(), "RUN_ERROR");
    }

    #[test]
    fn events_serialize_with_a_json_string_content() {
        let event = event(CotEventType::RunStarted, json!({ "runId": "run-1" }), 42);
        assert_eq!(event.content, "{\"runId\":\"run-1\"}");
        assert_eq!(event.content_value()["runId"], "run-1");
        assert_eq!(
            serde_json::to_value(&event).unwrap(),
            json!({
                "event_type": "RUN_STARTED",
                "content": "{\"runId\":\"run-1\"}",
                "timestamp": 42,
            })
        );
    }

    #[test]
    fn created_response_requires_both_ids() {
        let parsed = parse_created(&json!({ "cot_id": "cot_1", "message_id": "om_1" })).unwrap();
        assert_eq!(parsed, CotRef::new("cot_1", "om_1"));

        // camelCase is accepted, like the TS `created.cotId ?? created.cot_id`.
        let camel = parse_created(&json!({ "cotId": "cot_2", "messageId": "om_2" })).unwrap();
        assert_eq!(camel, CotRef::new("cot_2", "om_2"));

        // A response missing either id must not be used: a retry could leave
        // two bubbles spinning.
        for payload in [
            json!({ "cot_id": "cot_1" }),
            json!({ "message_id": "om_1" }),
            json!({ "unexpected": "shape" }),
            json!({ "cot_id": "", "message_id": "om_1" }),
        ] {
            let error = parse_created(&payload).unwrap_err();
            assert!(
                error.to_string().contains("missing ids"),
                "payload {payload} produced {error}"
            );
        }
    }

    #[test]
    fn path_escaping_keeps_unreserved_characters() {
        assert_eq!(encode_path_segment("cot_1-2.3~4"), "cot_1-2.3~4");
        assert_eq!(encode_path_segment("a b+c"), "a%20b%2Bc");
    }

    #[test]
    fn timestamps_are_milliseconds() {
        let before = now_ms();
        assert!(before > 1_600_000_000_000, "now_ms must be milliseconds");
    }
}
