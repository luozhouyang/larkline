//! Mapping from ACP `session/update` notifications and prompt results into
//! unified [`AgentEventEnvelope`]s.
//!
//! Translation reuses the pure [`AcpTranslator`] for ACP-specific parsing
//! (tool-call lifecycle, usage deltas, child sessions, unknown-update
//! counters), then converts the legacy event stream into unified events while
//! retaining the original ACP payload as [`NativeEventPayload`]. Unknown or
//! informational session updates are preserved as native events instead of
//! being dropped.

use chrono::Utc;
use serde_json::{Value, json};

use larkline_kernel::domain::agent_event::{
    AgentEvent, AgentEventEnvelope, ConfigOption, ConfigOptionChoice, ContentBlock,
    NativeEventPayload, ToolInfo, ToolResult,
};
use larkline_kernel::domain::interaction::{
    PermissionKind, PermissionOption, PermissionRequest, QuestionOption, QuestionRequest,
    UserQuestion,
};
use larkline_kernel::domain::{AgentError, EventId, InteractionId, PermissionOptionKind, TurnId};

use crate::acp::translate::{AcpTranslator, ConfigOption as AcpConfigOption};
use crate::event_map::EventMapContext;
use crate::types::{AgentEvent as LegacyEvent, TerminationReason};

/// ACP protocol name stored in `NativeEventPayload::protocol`.
pub const ACP_NATIVE_PROTOCOL: &str = "acp";

/// Stateful mapper for one ACP agent session.
///
/// Owns the sequence counter shared by all envelopes for the session and a
/// per-session [`AcpTranslator`] so tool state and usage baselines persist
/// across turns.
pub struct AcpEventMapper {
    context: EventMapContext,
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
    pub fn new(context: EventMapContext) -> Self {
        // The logical Larkline session id differs from the provider's native
        // ACP session id. Leave the translator unbound; it binds on the first
        // native session notification and ignores unrelated sessions after.
        let translator = AcpTranslator::new();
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

    pub fn context(&self) -> &EventMapContext {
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
        (!self.context.turn_id.as_str().is_empty()).then(|| self.context.turn_id.clone())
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
        let legacy_events = self.translator.translate(raw);
        if self.translator.ignored_other_sessions() != ignored_before {
            // The runtime broadcasts updates from every session sharing the
            // ACP process. Never translate, allocate sequence, or emit a
            // fallback Native/ConfigOptions event for a foreign session.
            return Vec::new();
        }
        if legacy_events.is_empty() {
            // Translator emitted no legacy events: config updates and other
            // informational/unknown updates are still surfaced as unified
            // events so no provider signal is silently lost.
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
        let mut out = Vec::with_capacity(legacy_events.len());
        for legacy in legacy_events {
            out.extend(self.map_legacy(legacy, native.clone()));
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
        let legacy_events = self.translator.finish_prompt(result);
        let mut out = Vec::new();
        for legacy in legacy_events {
            out.extend(self.map_legacy(legacy, native.clone()));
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
        let legacy_events = self.translator.fail_with_error(error);
        let mut out = Vec::new();
        for legacy in legacy_events {
            out.extend(self.map_legacy(legacy, native.clone()));
        }
        out
    }

    /// Map one legacy event into unified envelopes, attaching the given
    /// native payload to each produced envelope.
    pub fn map_legacy(
        &mut self,
        legacy: LegacyEvent,
        native: Option<NativeEventPayload>,
    ) -> Vec<AgentEventEnvelope> {
        let envelope_payload = native.clone();
        let event = match legacy {
            LegacyEvent::System {
                session_id,
                thread_id,
                cwd,
                model,
            } => {
                let payload = json!({
                    "session_id": session_id,
                    "thread_id": thread_id,
                    "cwd": cwd,
                    "model": model,
                });
                let native = Some(NativeEventPayload {
                    protocol: ACP_NATIVE_PROTOCOL.to_string(),
                    event_type: "system".to_string(),
                    payload,
                });
                return vec![self.emit(AgentEvent::Native, native)];
            }
            LegacyEvent::Text { delta } => AgentEvent::TextDelta {
                message_id: None,
                text: delta,
            },
            LegacyEvent::Thinking { delta } => AgentEvent::ThinkingDelta {
                message_id: None,
                text: delta,
            },
            LegacyEvent::ToolUse { id, name, input } => {
                let title = input
                    .get("title")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let kind = input
                    .get("kind")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let locations = input
                    .get("locations")
                    .and_then(Value::as_array)
                    .map(|locations| {
                        locations
                            .iter()
                            .filter_map(|location| {
                                location
                                    .get("path")
                                    .and_then(Value::as_str)
                                    .map(str::to_string)
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                AgentEvent::ToolStarted {
                    tool: ToolInfo {
                        tool_call_id: id,
                        name,
                        title,
                        kind,
                        input,
                        locations,
                    },
                }
            }
            LegacyEvent::ToolResult {
                id,
                output,
                is_error,
            } => AgentEvent::ToolCompleted {
                tool_call_id: id,
                result: ToolResult {
                    content: vec![ContentBlock::text(output)],
                    is_error,
                },
            },
            LegacyEvent::PermissionRequest {
                request_id,
                tool_name,
                display_name,
                input,
                description,
                suggestions,
                tool_use_id: _,
            } => {
                let mut options = vec![
                    PermissionOption {
                        id: "allow_once".into(),
                        label: "允许一次".into(),
                        kind: PermissionOptionKind::AllowOnce,
                        provider_option_id: Some("allow_once".into()),
                        description: None,
                    },
                    PermissionOption {
                        id: "deny_once".into(),
                        label: "拒绝".into(),
                        kind: PermissionOptionKind::RejectOnce,
                        provider_option_id: Some("deny_once".into()),
                        description: None,
                    },
                ];
                if !suggestions.is_empty() {
                    options.insert(
                        1,
                        PermissionOption {
                            id: "allow_always".into(),
                            label: "本会话始终允许".into(),
                            kind: PermissionOptionKind::AllowAlways,
                            provider_option_id: Some("allow_always".into()),
                            description: None,
                        },
                    );
                }
                let resource = input
                    .get("file_path")
                    .or_else(|| input.get("path"))
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let command = input
                    .get("command")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let request = PermissionRequest {
                    id: InteractionId::new(request_id),
                    session_id: self.context.session_id.clone(),
                    agent_session_id: self.context.agent_session_id.clone(),
                    turn_id: self.context.turn_id.clone(),
                    provider_id: self.context.provider_id.clone(),
                    kind: if command.is_some() {
                        PermissionKind::Command
                    } else {
                        PermissionKind::Tool
                    },
                    title: display_name.unwrap_or_else(|| tool_name.clone()),
                    description,
                    resource,
                    command,
                    options,
                    expires_at: None,
                };
                AgentEvent::PermissionRequested { request }
            }
            LegacyEvent::QuestionRequest {
                request_id,
                tool_name,
                questions,
                raw_input,
            } => {
                let questions = questions
                    .into_iter()
                    .map(|question| UserQuestion {
                        id: question.id,
                        header: Some(question.header),
                        question: question.question,
                        options: question
                            .options
                            .into_iter()
                            .map(|option| QuestionOption {
                                label: option.label,
                                description: Some(option.description),
                            })
                            .collect(),
                        multi_select: question.multi_select,
                        is_other: question.is_other,
                        is_secret: question.is_secret,
                    })
                    .collect();
                let request = QuestionRequest {
                    id: InteractionId::new(request_id),
                    session_id: self.context.session_id.clone(),
                    agent_session_id: self.context.agent_session_id.clone(),
                    turn_id: self.context.turn_id.clone(),
                    provider_id: self.context.provider_id.clone(),
                    title: tool_name,
                    questions,
                    expires_at: None,
                };
                let _ = raw_input;
                AgentEvent::QuestionRequested { request }
            }
            LegacyEvent::Notice { message } => {
                let native = Some(NativeEventPayload {
                    protocol: ACP_NATIVE_PROTOCOL.to_string(),
                    event_type: "notice".to_string(),
                    payload: json!({ "message": message }),
                });
                return vec![self.emit(AgentEvent::Native, native)];
            }
            LegacyEvent::PermissionCancelled { request_id } => {
                let native = Some(NativeEventPayload {
                    protocol: ACP_NATIVE_PROTOCOL.to_string(),
                    event_type: "permission_cancelled".to_string(),
                    payload: json!({ "request_id": request_id }),
                });
                return vec![self.emit(AgentEvent::Native, native)];
            }
            LegacyEvent::InteractionPending { request_id } => {
                let native = Some(NativeEventPayload {
                    protocol: ACP_NATIVE_PROTOCOL.to_string(),
                    event_type: "interaction_pending".to_string(),
                    payload: json!({ "request_id": request_id }),
                });
                return vec![self.emit(AgentEvent::Native, native)];
            }
            LegacyEvent::InteractionResolved { request_id } => {
                let native = Some(NativeEventPayload {
                    protocol: ACP_NATIVE_PROTOCOL.to_string(),
                    event_type: "interaction_resolved".to_string(),
                    payload: json!({ "request_id": request_id }),
                });
                return vec![self.emit(AgentEvent::Native, native)];
            }
            LegacyEvent::FinalText { content } => AgentEvent::TextDelta {
                message_id: None,
                text: content,
            },
            LegacyEvent::Usage {
                input_tokens,
                output_tokens,
                cached_input_tokens,
                reasoning_output_tokens,
                cost_usd,
            } => AgentEvent::UsageUpdated {
                usage: larkline_kernel::domain::agent_event::UsageInfo {
                    input_tokens,
                    output_tokens,
                    cached_input_tokens,
                    reasoning_output_tokens,
                    cost_usd,
                },
            },
            LegacyEvent::Done {
                session_id,
                thread_id,
                termination_reason,
            } => {
                let event = match termination_reason {
                    TerminationReason::Normal => AgentEvent::TurnCompleted,
                    TerminationReason::Interrupted | TerminationReason::Timeout => {
                        AgentEvent::TurnCancelled
                    }
                    TerminationReason::Failed => AgentEvent::TurnFailed {
                        error: AgentError::new("agent reported failure"),
                    },
                };
                let native = native.or_else(|| {
                    Some(NativeEventPayload {
                        protocol: ACP_NATIVE_PROTOCOL.to_string(),
                        event_type: "done".to_string(),
                        payload: json!({
                            "session_id": session_id,
                            "thread_id": thread_id,
                            "termination_reason": format!("{termination_reason:?}"),
                        }),
                    })
                });
                let mut envelope = self.emit(event, native);
                envelope.turn_id = self.active_turn_id();
                return vec![envelope];
            }
            LegacyEvent::Error {
                message,
                termination_reason,
            } => {
                let event = match termination_reason {
                    TerminationReason::Interrupted | TerminationReason::Timeout => {
                        AgentEvent::TurnCancelled
                    }
                    _ => AgentEvent::TurnFailed {
                        error: AgentError::new(message.clone()),
                    },
                };
                let native = native.or_else(|| {
                    Some(NativeEventPayload {
                        protocol: ACP_NATIVE_PROTOCOL.to_string(),
                        event_type: "error".to_string(),
                        payload: json!({
                            "message": message,
                            "termination_reason": format!("{termination_reason:?}"),
                        }),
                    })
                });
                let mut envelope = self.emit(event, native);
                envelope.turn_id = self.active_turn_id();
                return vec![envelope];
            }
        };
        vec![self.emit(event, envelope_payload)]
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
pub fn map_acp_notification(context: EventMapContext, raws: &[Value]) -> Vec<AgentEventEnvelope> {
    let mut mapper = AcpEventMapper::new(context);
    let mut out = Vec::new();
    for raw in raws {
        out.extend(mapper.translate_notification(raw));
    }
    out
}

/// Convenience for tests: construct an [`EventMapContext`].
pub fn acp_event_context(
    session_id: impl Into<String>,
    agent_session_id: impl Into<String>,
    turn_id: impl Into<String>,
    provider_id: impl Into<String>,
) -> EventMapContext {
    EventMapContext::new(session_id, agent_session_id, turn_id, provider_id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use larkline_kernel::domain::ProviderId;
    use serde_json::json;

    fn context() -> EventMapContext {
        EventMapContext::new("ses-1", "agent-ses-1", "turn-1", ProviderId::PI)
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
