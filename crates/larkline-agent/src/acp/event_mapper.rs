//! Mapping from ACP `session/update` notifications and prompt results into
//! unified [`AgentEventEnvelope`]s.
//!
//! Translation reuses the pure [`AcpTranslator`] for ACP-specific parsing
//! (tool-call lifecycle, usage deltas, child sessions, unknown-update
//! counters), wrapping its unified [`AgentEvent`]s in envelopes with monotonic
//! per-session sequences while retaining the original ACP payload as
//! [`NativeEventPayload`]. Unknown or informational session updates are
//! preserved as native events instead of being dropped.

use chrono::Utc;
use serde_json::Value;

use larkline_kernel::domain::agent_event::{
    AgentEvent, AgentEventEnvelope, ConfigOption, ConfigOptionChoice, NativeEventPayload,
};
use larkline_kernel::domain::{EventId, TurnId};

use crate::acp::translate::{AcpTranslator, ConfigOption as AcpConfigOption};
use crate::event_context::EventContext;

/// ACP protocol name stored in `NativeEventPayload::protocol`.
pub const ACP_NATIVE_PROTOCOL: &str = "acp";

/// Stateful mapper for one ACP agent session.
///
/// Owns the sequence counter shared by all envelopes for the session and a
/// per-session [`AcpTranslator`] so tool state and usage baselines persist
/// across turns.
pub struct AcpEventMapper {
    context: EventContext,
    translator: AcpTranslator,
    sequence: u64,
}

impl std::fmt::Debug for AcpEventMapper {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AcpEventMapper")
            .field("context", &self.context)
            .field("sequence", &self.sequence)
            .field("translator_session", &self.translator.session_id())
            .finish()
    }
}

impl AcpEventMapper {
    pub fn new(context: EventContext) -> Self {
        let translator = AcpTranslator::new().with_locale(context.display_locale);
        Self {
            context,
            translator,
            sequence: 0,
        }
    }

    pub fn with_sequence(mut self, sequence: u64) -> Self {
        self.sequence = sequence;
        self
    }

    pub fn context(&self) -> &EventContext {
        &self.context
    }

    pub fn sequence(&self) -> u64 {
        self.sequence
    }

    pub fn set_turn_id(&mut self, turn_id: TurnId) {
        self.context.turn_id = turn_id;
    }

    /// Bind this mapper to its provider-native ACP session id. Notifications
    /// for any other non-child session are rejected before translation or
    /// sequence allocation.
    pub fn bind_native_session_id(&mut self, session_id: impl Into<String>) {
        self.translator.set_session_id(session_id);
    }

    fn active_turn_id(&self) -> Option<TurnId> {
        self.context
            .has_turn()
            .then(|| self.context.turn_id.clone())
    }

    pub fn translator(&self) -> &AcpTranslator {
        &self.translator
    }

    pub fn translator_mut(&mut self) -> &mut AcpTranslator {
        &mut self.translator
    }

    /// Current configuration options learned from session responses or
    /// `config_option_update` notifications.
    pub fn config_options(&self) -> Vec<ConfigOption> {
        self.translator
            .config_options()
            .iter()
            .map(convert_config_option)
            .collect()
    }

    /// Build an envelope for an event emitted by driver-side code (for example
    /// permission/question requests or lifecycle events) while keeping the
    /// session sequence monotonic.
    pub fn emit(
        &mut self,
        event: AgentEvent,
        native: Option<NativeEventPayload>,
    ) -> AgentEventEnvelope {
        self.sequence += 1;
        let turn_id = match event {
            AgentEvent::SessionStarted | AgentEvent::SessionResumed | AgentEvent::SessionEnded => {
                None
            }
            _ => self.active_turn_id(),
        };
        AgentEventEnvelope {
            event_id: EventId::new(uuid::Uuid::new_v4().to_string()),
            session_id: self.context.session_id.clone(),
            agent_session_id: self.context.agent_session_id.clone(),
            turn_id,
            provider_id: self.context.provider_id.clone(),
            sequence: self.sequence,
            occurred_at: Utc::now(),
            event,
            native,
        }
    }

    /// Translate one raw ACP `session/update` notification (full JSON-RPC
    /// envelope, `params` object, or bare update) into unified envelopes.
    pub fn translate_notification(&mut self, raw: &Value) -> Vec<AgentEventEnvelope> {
        let native = native_payload_for_update(raw);
        let ignored_before = self.translator.ignored_other_sessions();
        let events = self.translator.translate(raw);
        if self.translator.ignored_other_sessions() != ignored_before {
            return Vec::new();
        }
        if events.is_empty() {
            if let Some(event_type) = update_kind(raw) {
                if event_type == "config_option_update" {
                    let options = self.config_options();
                    if !options.is_empty() {
                        return vec![self.emit(
                            AgentEvent::ConfigOptionsUpdated { options },
                            native.or_else(|| native_payload_for_update(raw)),
                        )];
                    }
                }
                return vec![self.emit(
                    AgentEvent::Native,
                    Some(NativeEventPayload {
                        protocol: ACP_NATIVE_PROTOCOL.to_string(),
                        event_type,
                        payload: raw.clone(),
                    }),
                )];
            }
            return Vec::new();
        }
        let mut out = Vec::with_capacity(events.len());
        for event in events {
            out.push(self.emit(event, native.clone()));
        }
        out
    }

    /// Translate a successful `session/prompt` result (usage + terminal event).
    pub fn map_prompt_result(&mut self, result: &Value) -> Vec<AgentEventEnvelope> {
        let native = Some(NativeEventPayload {
            protocol: ACP_NATIVE_PROTOCOL.to_string(),
            event_type: "prompt_result".to_string(),
            payload: result.clone(),
        });
        let events = self.translator.finish_prompt(result);
        let mut out = Vec::with_capacity(events.len());
        for event in events {
            out.push(self.emit(event, native.clone()));
        }
        out
    }

    /// Translate a `session/prompt` protocol error into a terminal event.
    pub fn map_prompt_error(&mut self, error: &Value) -> Vec<AgentEventEnvelope> {
        let native = Some(NativeEventPayload {
            protocol: ACP_NATIVE_PROTOCOL.to_string(),
            event_type: "prompt_error".to_string(),
            payload: error.clone(),
        });
        let events = self.translator.fail_with_error(error);
        let mut out = Vec::with_capacity(events.len());
        for event in events {
            out.push(self.emit(event, native.clone()));
        }
        out
    }
}

fn convert_config_option(option: &AcpConfigOption) -> ConfigOption {
    ConfigOption {
        id: option.id.clone(),
        name: option.name.clone(),
        current: option.current_string().map(str::to_string),
        choices: option
            .options
            .iter()
            .map(|choice| ConfigOptionChoice {
                id: choice.value.clone(),
                name: choice.name.clone(),
                description: choice.description.clone(),
            })
            .collect(),
    }
}

fn update_kind(raw: &Value) -> Option<String> {
    let obj = raw.as_object()?;
    if let Some(method) = obj.get("method") {
        if method.as_str() != Some("session/update") {
            return None;
        }
        let params = obj.get("params")?.as_object()?;
        let update = params.get("update")?.as_object()?;
        return update
            .get("sessionUpdate")
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| Some("unknown".to_string()));
    }
    if let Some(update) = obj.get("update").and_then(Value::as_object) {
        return update
            .get("sessionUpdate")
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| Some("unknown".to_string()));
    }
    if let Some(kind) = obj.get("sessionUpdate").and_then(Value::as_str) {
        return Some(kind.to_string());
    }
    None
}

fn native_payload_for_update(raw: &Value) -> Option<NativeEventPayload> {
    let event_type = update_kind(raw)?;
    Some(NativeEventPayload {
        protocol: ACP_NATIVE_PROTOCOL.to_string(),
        event_type,
        payload: raw.clone(),
    })
}

/// Convenience for callers that only need one notification translated.
pub fn map_acp_notification(context: EventContext, raws: &[Value]) -> Vec<AgentEventEnvelope> {
    let mut mapper = AcpEventMapper::new(context);
    let mut out = Vec::new();
    for raw in raws {
        out.extend(mapper.translate_notification(raw));
    }
    out
}

/// Convenience for tests: construct an [`EventContext`].
pub fn acp_event_context(
    session_id: impl Into<String>,
    agent_session_id: impl Into<String>,
    turn_id: impl Into<String>,
    provider_id: impl Into<String>,
) -> EventContext {
    EventContext::new(
        larkline_kernel::domain::SessionId::new(session_id),
        larkline_kernel::domain::AgentSessionRecordId::new(agent_session_id),
        larkline_kernel::domain::TurnId::new(turn_id),
        larkline_kernel::domain::ProviderId::new(provider_id),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use larkline_kernel::domain::ProviderId;
    use serde_json::json;

    fn context() -> EventContext {
        EventContext::new("ses-1", "agent-ses-1", "turn-1", ProviderId::PI)
    }

    #[test]
    fn maps_text_and_tool_updates_with_native_payload_and_sequence() {
        let mut mapper = AcpEventMapper::new(context());
        let text_update = json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "native-1",
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "hello" }
                }
            }
        });
        let events = mapper.translate_notification(&text_update);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].sequence, 1);
        assert_eq!(events[0].session_id.as_str(), "ses-1");
        assert_eq!(events[0].provider_id.as_str(), "pi");
        match &events[0].event {
            AgentEvent::TextDelta { text, .. } => assert_eq!(text, "hello"),
            other => panic!("unexpected event: {other:?}"),
        }
        let native = events[0].native.as_ref().expect("native payload");
        assert_eq!(native.protocol, "acp");
        assert_eq!(native.event_type, "agent_message_chunk");
        assert_eq!(native.payload, text_update);

        let tool_update = json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "native-1",
                "update": {
                    "sessionUpdate": "tool_call",
                    "toolCallId": "call-1",
                    "title": "Read file",
                    "kind": "read",
                    "status": "pending",
                    "rawInput": { "path": "a.rs" }
                }
            }
        });
        let events = mapper.translate_notification(&tool_update);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].sequence, 2);
        match &events[0].event {
            AgentEvent::ToolStarted { tool } => {
                assert_eq!(tool.tool_call_id, "call-1");
                assert_eq!(tool.name, "Read");
                assert_eq!(tool.kind.as_deref(), Some("read"));
            }
            other => panic!("unexpected event: {other:?}"),
        }
        assert_eq!(
            events[0]
                .native
                .as_ref()
                .map(|native| native.event_type.as_str()),
            Some("tool_call")
        );
    }

    #[test]
    fn unknown_and_config_updates_are_preserved_as_native_or_config_events() {
        let mut mapper = AcpEventMapper::new(context());
        let unknown = json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "native-1",
                "update": { "sessionUpdate": "future_update", "payload": 42 }
            }
        });
        let events = mapper.translate_notification(&unknown);
        assert_eq!(events.len(), 1);
        assert!(matches!(events[0].event, AgentEvent::Native));
        let native = events[0].native.as_ref().expect("native payload");
        assert_eq!(native.event_type, "future_update");
        assert_eq!(native.payload["params"]["update"]["payload"], 42);

        let config_update = json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "native-1",
                "update": {
                    "sessionUpdate": "config_option_update",
                    "configOptions": [{
                        "id": "model",
                        "name": "Model",
                        "type": "select",
                        "currentValue": "m1",
                        "options": [{ "value": "m1", "name": "Model 1" }]
                    }]
                }
            }
        });
        let events = mapper.translate_notification(&config_update);
        assert_eq!(events.len(), 1);
        match &events[0].event {
            AgentEvent::ConfigOptionsUpdated { options } => {
                assert_eq!(options.len(), 1);
                assert_eq!(options[0].id, "model");
                assert_eq!(options[0].current.as_deref(), Some("m1"));
                assert_eq!(options[0].choices[0].id, "m1");
            }
            other => panic!("unexpected event: {other:?}"),
        }
        assert_eq!(mapper.translator().unknown_updates(), 1);
    }

    #[test]
    fn prompt_result_maps_usage_and_terminal_turn_completed() {
        let mut mapper = AcpEventMapper::new(context());
        let events = mapper.map_prompt_result(&json!({
            "stopReason": "end_turn",
            "usage": { "inputTokens": 3, "outputTokens": 4 }
        }));
        assert_eq!(events.len(), 2);
        assert!(matches!(events[0].event, AgentEvent::UsageUpdated { .. }));
        assert!(matches!(events[1].event, AgentEvent::TurnCompleted));
        assert_eq!(events[1].sequence, 2);
        let native = events[1].native.as_ref().expect("native payload");
        assert_eq!(native.event_type, "prompt_result");
    }
}
