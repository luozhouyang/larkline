//! Mapping from historical CLI event structs to the unified event model.
//!
//! This adapter keeps existing translators intact while giving new
//! orchestrators and the durable event pipeline a single provider-neutral
//! stream. Provider-private detail is attached as `native` payload.

use chrono::Utc;
use larkline_kernel::domain::agent_event::{
    AgentEvent, AgentEventEnvelope, ContentBlock, NativeEventPayload, ToolInfo, ToolResult,
    UsageInfo,
};
use larkline_kernel::domain::interaction::{
    PermissionKind, PermissionOption, PermissionRequest, QuestionOption, QuestionRequest,
    UserQuestion,
};
use larkline_kernel::domain::{
    AgentError, AgentSessionRecordId, EventId, InteractionId, PermissionOptionKind, ProviderId,
    SessionId, TurnId,
};
use serde_json::{Value, json};

use crate::domain::event::{AgentEvent as LegacyEvent, TerminationReason};

#[derive(Debug, Clone)]
pub struct EventMapContext {
    pub session_id: SessionId,
    pub agent_session_id: AgentSessionRecordId,
    pub turn_id: TurnId,
    pub provider_id: ProviderId,
}

impl EventMapContext {
    pub fn new(
        session_id: impl Into<String>,
        agent_session_id: impl Into<String>,
        turn_id: impl Into<String>,
        provider_id: impl Into<String>,
    ) -> Self {
        Self {
            session_id: SessionId::new(session_id),
            agent_session_id: AgentSessionRecordId::new(agent_session_id),
            turn_id: TurnId::new(turn_id),
            provider_id: ProviderId::new(provider_id),
        }
    }
}

/// Stateful mapper assigning a monotonic Larkline sequence per agent session.
pub struct EventMapper {
    context: EventMapContext,
    sequence: u64,
    started: bool,
}

impl EventMapper {
    pub fn new(context: EventMapContext) -> Self {
        Self {
            context,
            sequence: 0,
            started: false,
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

    fn envelope(
        &mut self,
        event: AgentEvent,
        native: Option<NativeEventPayload>,
    ) -> AgentEventEnvelope {
        self.sequence += 1;
        AgentEventEnvelope {
            event_id: EventId::new(uuid::Uuid::new_v4().to_string()),
            session_id: self.context.session_id.clone(),
            agent_session_id: self.context.agent_session_id.clone(),
            turn_id: Some(self.context.turn_id.clone()),
            provider_id: self.context.provider_id.clone(),
            sequence: self.sequence,
            occurred_at: Utc::now(),
            event,
            native,
        }
    }

    /// Emit the initial session/turn lifecycle pair exactly once. Callers can
    /// use this before the first provider event is available.
    pub fn begin(&mut self) -> Vec<AgentEventEnvelope> {
        if self.started {
            return Vec::new();
        }
        self.started = true;
        vec![
            self.envelope(AgentEvent::SessionStarted, None),
            self.envelope(AgentEvent::TurnStarted, None),
        ]
    }

    pub fn map(&mut self, legacy: LegacyEvent) -> Vec<AgentEventEnvelope> {
        if !self.started {
            let mut out = self.begin();
            out.extend(self.map_legacy(legacy));
            return out;
        }
        self.map_legacy(legacy)
    }

    fn map_legacy(&mut self, legacy: LegacyEvent) -> Vec<AgentEventEnvelope> {
        let event_type = legacy_event_type(&legacy).to_string();
        match legacy {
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
                vec![self.envelope(
                    AgentEvent::Native,
                    Some(NativeEventPayload {
                        protocol: "native".into(),
                        event_type,
                        payload,
                    }),
                )]
            }
            LegacyEvent::Text { delta } => vec![self.envelope(
                AgentEvent::TextDelta {
                    message_id: None,
                    text: delta,
                },
                None,
            )],
            LegacyEvent::Thinking { delta } => vec![self.envelope(
                AgentEvent::ThinkingDelta {
                    message_id: None,
                    text: delta,
                },
                None,
            )],
            LegacyEvent::ToolUse { id, name, input } => {
                let title = input
                    .get("title")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                vec![self.envelope(
                    AgentEvent::ToolStarted {
                        tool: ToolInfo {
                            tool_call_id: id,
                            name,
                            title,
                            kind: None,
                            input,
                            locations: Vec::new(),
                        },
                    },
                    None,
                )]
            }
            LegacyEvent::ToolResult {
                id,
                output,
                is_error,
            } => vec![self.envelope(
                AgentEvent::ToolCompleted {
                    tool_call_id: id,
                    result: ToolResult {
                        content: vec![ContentBlock::text(output)],
                        is_error,
                    },
                },
                None,
            )],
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
                vec![self.envelope(
                    AgentEvent::PermissionRequested { request },
                    Some(NativeEventPayload {
                        protocol: "native".into(),
                        event_type,
                        payload: json!({ "tool_name": tool_name, "input": input }),
                    }),
                )]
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
                    title: tool_name.clone(),
                    questions,
                    expires_at: None,
                };
                vec![self.envelope(
                    AgentEvent::QuestionRequested { request },
                    Some(NativeEventPayload {
                        protocol: "native".into(),
                        event_type,
                        payload: json!({ "tool_name": tool_name, "raw_input": raw_input }),
                    }),
                )]
            }
            LegacyEvent::Notice { message } => vec![self.envelope(
                AgentEvent::Native,
                Some(NativeEventPayload {
                    protocol: "native".into(),
                    event_type,
                    payload: json!({ "message": message }),
                }),
            )],
            LegacyEvent::PermissionCancelled { request_id } => vec![self.envelope(
                AgentEvent::Native,
                Some(NativeEventPayload {
                    protocol: "native".into(),
                    event_type,
                    payload: json!({ "request_id": request_id, "cancelled": true }),
                }),
            )],
            LegacyEvent::InteractionPending { request_id } => vec![self.envelope(
                AgentEvent::Native,
                Some(NativeEventPayload {
                    protocol: "native".into(),
                    event_type,
                    payload: json!({ "request_id": request_id, "pending": true }),
                }),
            )],
            LegacyEvent::InteractionResolved { request_id } => vec![self.envelope(
                AgentEvent::Native,
                Some(NativeEventPayload {
                    protocol: "native".into(),
                    event_type,
                    payload: json!({ "request_id": request_id, "resolved": true }),
                }),
            )],
            LegacyEvent::FinalText { content } => vec![self.envelope(
                AgentEvent::TextDelta {
                    message_id: None,
                    text: content,
                },
                None,
            )],
            LegacyEvent::Usage {
                input_tokens,
                output_tokens,
                cached_input_tokens,
                reasoning_output_tokens,
                cost_usd,
            } => vec![self.envelope(
                AgentEvent::UsageUpdated {
                    usage: UsageInfo {
                        input_tokens,
                        output_tokens,
                        cached_input_tokens,
                        reasoning_output_tokens,
                        cost_usd,
                    },
                },
                None,
            )],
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
                vec![self.envelope(
                    event,
                    Some(NativeEventPayload {
                        protocol: "native".into(),
                        event_type,
                        payload: json!({
                            "session_id": session_id,
                            "thread_id": thread_id,
                            "termination_reason": format!("{termination_reason:?}"),
                        }),
                    }),
                )]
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
                vec![self.envelope(
                    event,
                    Some(NativeEventPayload {
                        protocol: "native".into(),
                        event_type,
                        payload: json!({
                            "message": message,
                            "termination_reason": format!("{termination_reason:?}"),
                        }),
                    }),
                )]
            }
        }
    }
}

fn legacy_event_type(event: &LegacyEvent) -> &'static str {
    match event {
        LegacyEvent::System { .. } => "system",
        LegacyEvent::Text { .. } => "text",
        LegacyEvent::Thinking { .. } => "thinking",
        LegacyEvent::ToolUse { .. } => "tool_use",
        LegacyEvent::ToolResult { .. } => "tool_result",
        LegacyEvent::PermissionRequest { .. } => "permission_request",
        LegacyEvent::QuestionRequest { .. } => "question_request",
        LegacyEvent::Notice { .. } => "notice",
        LegacyEvent::PermissionCancelled { .. } => "permission_cancelled",
        LegacyEvent::InteractionPending { .. } => "interaction_pending",
        LegacyEvent::InteractionResolved { .. } => "interaction_resolved",
        LegacyEvent::FinalText { .. } => "final_text",
        LegacyEvent::Usage { .. } => "usage",
        LegacyEvent::Done { .. } => "done",
        LegacyEvent::Error { .. } => "error",
    }
}

/// Convenience for tests and simple mappers.
pub fn map_legacy_event(
    context: EventMapContext,
    sequence_start: u64,
    event: LegacyEvent,
) -> Vec<AgentEventEnvelope> {
    let mut mapper = EventMapper::new(context).with_sequence(sequence_start);
    mapper.map(event)
}

/// Convert legacy permission response into a unified decision used by tests.
pub fn legacy_response_is_allow(_: &crate::domain::event::PermissionResponse) -> bool {
    true
}
