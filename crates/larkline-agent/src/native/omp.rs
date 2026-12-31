//! Oh My Pi (OMP) native JSONL/stdio provider driver.
//!
//! OMP is deliberately modeled as an independent provider (`omp`) with its
//! own JSONL framing, request correlation and event parser. It never shares
//! Pi's ACP assumptions and does not use the ACP SDK.
//!
//! The public protocol shape implemented here is intentionally permissive:
//! line-delimited JSON objects are classified into responses, server requests
//! and events, then mapped to unified [`AgentEvent`](larkline_kernel::domain::agent_event::AgentEvent)
//! values. Unknown events are preserved as `Native` payloads instead of being
//! dropped.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, Mutex as StdMutex, MutexGuard};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};

use crate::event_context::EventContext;
use larkline_contract::ports::agent_driver::{
    AgentDriver, AgentEventSink, AgentSessionHandle, ConfigSnapshot, DriverContext,
    ResumeSessionRequest, SendMessageRequest, SetConfigRequest, StartSessionRequest, TurnHandle,
};
use larkline_kernel::domain::AgentCapabilities;
use larkline_kernel::domain::AgentError;
use larkline_kernel::domain::agent_event::{
    AgentEvent as UnifiedEvent, ContentBlock, MessageRole, NativeEventPayload, ToolInfo,
    ToolResult, UsageInfo,
};
use larkline_kernel::domain::error::AgentErrorKind;
use larkline_kernel::domain::ids::{
    AgentSessionRecordId, InteractionId, ProviderId, SessionId, TurnId,
};
use larkline_kernel::domain::interaction::{
    PermissionDecision, PermissionKind, PermissionOption, PermissionRequest, QuestionOption,
    QuestionRequest, QuestionResponse, UserQuestion,
};
use larkline_kernel::domain::permission::{PermissionOptionKind, RunPermissions};
use larkline_kernel::domain::runtime::{AgentTransport, ProviderDescriptor};

use super::{NativeEnvelopeEmitter, SpawnedProcess, build_config_snapshot, render_prompt};

pub const OMP_PROVIDER_ID: &str = ProviderId::OMP;
pub const OMP_DEFAULT_ARGS: &[&str] = &["--jsonl"];
pub const OMP_DEFAULT_RESUME_ARGS: &[&str] = &["--resume", "{session_id}"];

/// Configuration for the OMP native driver.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OmpNativeConfig {
    pub binary: PathBuf,
    /// Base arguments for a new session. Defaults to `["--jsonl"]`.
    pub args: Vec<String>,
    /// Extra arguments appended when resuming a known session. The
    /// `{session_id}` placeholder is replaced with the native session id.
    pub resume_args: Vec<String>,
    pub transport: AgentTransport,
}

impl Default for OmpNativeConfig {
    fn default() -> Self {
        Self {
            binary: PathBuf::from("omp"),
            args: OMP_DEFAULT_ARGS.iter().map(|s| s.to_string()).collect(),
            resume_args: OMP_DEFAULT_RESUME_ARGS
                .iter()
                .map(|s| s.to_string())
                .collect(),
            transport: AgentTransport::NativeStdio,
        }
    }
}

impl OmpNativeConfig {
    pub fn with_binary(mut self, binary: impl Into<PathBuf>) -> Self {
        self.binary = binary.into();
        self
    }

    pub fn with_args(mut self, args: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.args = args.into_iter().map(Into::into).collect();
        self
    }

    pub fn with_resume_args(mut self, args: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.resume_args = args.into_iter().map(Into::into).collect();
        self
    }

    pub fn with_transport(mut self, transport: AgentTransport) -> Self {
        self.transport = transport;
        self
    }

    /// Resolve argv for a new or resumed OMP turn.
    pub fn resolved_args(&self, native_session_id: Option<&str>) -> Vec<String> {
        let mut args = self.args.clone();
        if let Some(session_id) = native_session_id {
            for template in &self.resume_args {
                args.push(template.replace("{session_id}", session_id));
            }
        }
        args
    }

    pub fn descriptor(&self) -> ProviderDescriptor {
        ProviderDescriptor {
            id: ProviderId::new(OMP_PROVIDER_ID),
            display_name: ProviderId::new("omp").display_name(),
            version: None,
            transport: self.transport,
            binary: self.binary.clone(),
        }
    }

    pub fn capabilities_snapshot(&self) -> AgentCapabilities {
        omp_capabilities(larkline_i18n::Localizer::default())
    }
}

/// Conservative capability snapshot for OMP.
///
/// OMP is an independent, experimental native provider. Capabilities that
/// require a confirmed protocol contract stay disabled or unknown rather
/// than claiming ACP/Pi parity.
pub fn omp_capabilities(locale: larkline_i18n::Localizer) -> AgentCapabilities {
    let mut caps =
        larkline_kernel::domain::capabilities::static_capabilities(ProviderId::new("omp"), locale);
    caps.available = true;
    caps.unavailable_reason = None;
    caps.streaming = true;
    caps.thinking = larkline_kernel::domain::capabilities::CapabilitySupport::Unknown;
    caps.tool_updates = true;
    caps.permission_requests = false;
    caps.user_questions = false;
    caps.image_input = false;
    caps.file_attachments = false;
    caps.session_resume = true;
    // OMP does not publish a model/effort catalog; only advertise selection
    // when real non-default options exist.
    caps.model_selection = caps.models.iter().any(|option| option.id.is_some());
    caps.effort_selection = caps.efforts.iter().any(|option| option.id.is_some());
    caps.mode_selection = false;
    caps.plan_updates = false;
    caps.diff_updates = false;
    caps.usage = true;
    caps.subagents = false;
    caps.native_extensions = vec![
        "omp.jsonl".into(),
        "omp.request_correlation".into(),
        "omp.session_metadata".into(),
        "omp.cancel_kill".into(),
        "omp.experimental".into(),
    ];
    caps
}

// ---------------------------------------------------------------------------
// Lightweight JSONL classifier + request correlator
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub enum OmpFrame {
    /// Response to a client request (correlated by `id`).
    Response {
        id: Value,
        result: Option<Value>,
        error: Option<Value>,
    },
    /// Server-initiated request (`id` + `method`) that needs a response.
    ServerRequest {
        id: Value,
        method: String,
        params: Value,
    },
    /// Notification/event frame.
    Event(Value),
    Unknown,
}

/// Classify one parsed JSONL frame without assuming strict JSON-RPC fields.
pub fn classify_omp_frame(value: &Value) -> OmpFrame {
    let Some(object) = value.as_object() else {
        return OmpFrame::Unknown;
    };
    if let Some(method) = object.get("method").and_then(Value::as_str) {
        let params = object.get("params").cloned().unwrap_or(Value::Null);
        if let Some(id) = object.get("id") {
            return OmpFrame::ServerRequest {
                id: id.clone(),
                method: method.to_string(),
                params,
            };
        }
        return OmpFrame::Event(value.clone());
    }
    let type_str = object.get("type").and_then(Value::as_str).unwrap_or("");
    if object.contains_key("result")
        || object.contains_key("error")
        || matches!(
            type_str,
            "response" | "response_result" | "response_error" | "rpc_response"
        )
    {
        return OmpFrame::Response {
            id: object.get("id").cloned().unwrap_or(Value::Null),
            result: object.get("result").cloned(),
            error: object.get("error").cloned(),
        };
    }
    OmpFrame::Event(value.clone())
}

/// One pending client request tracked by [`OmpRequestCorrelator`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingOmpRequest {
    pub id: u64,
    pub method: String,
    pub turn_id: Option<TurnId>,
}

/// Lightweight request-id allocator/correlator for OMP JSONL streams.
#[derive(Debug, Default)]
pub struct OmpRequestCorrelator {
    next_id: u64,
    pending: HashMap<u64, PendingOmpRequest>,
}

impl OmpRequestCorrelator {
    pub fn new() -> Self {
        Self {
            next_id: 1,
            pending: HashMap::new(),
        }
    }

    pub fn allocate_id(&mut self) -> u64 {
        let id = self.next_id.max(1);
        self.next_id = id + 1;
        id
    }

    pub fn register(&mut self, method: impl Into<String>, turn_id: Option<TurnId>) -> u64 {
        let id = self.allocate_id();
        self.pending.insert(
            id,
            PendingOmpRequest {
                id,
                method: method.into(),
                turn_id,
            },
        );
        id
    }

    pub fn resolve(&mut self, id: u64) -> Option<PendingOmpRequest> {
        self.pending.remove(&id)
    }

    pub fn resolve_value(&mut self, id: &Value) -> Option<PendingOmpRequest> {
        parse_u64(id).and_then(|id| self.resolve(id))
    }

    pub fn pending_len(&self) -> usize {
        self.pending.len()
    }

    pub fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }
}

fn parse_u64(value: &Value) -> Option<u64> {
    match value {
        Value::Number(number) => number.as_u64(),
        Value::String(text) => text.trim().parse().ok(),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// OMP event parser and unified event mapping
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OmpSessionMetadata {
    pub session_id: Option<String>,
    pub model: Option<String>,
    pub cwd: Option<String>,
}

impl OmpSessionMetadata {
    pub fn is_empty(&self) -> bool {
        self.session_id.is_none() && self.model.is_none() && self.cwd.is_none()
    }
}

/// A mapped unified event plus the optional provider-private payload that
/// belongs on the envelope.
#[derive(Debug, Clone, PartialEq)]
pub struct OmpMappedEvent {
    pub event: UnifiedEvent,
    pub native: Option<NativeEventPayload>,
}

impl OmpMappedEvent {
    fn plain(event: UnifiedEvent) -> Self {
        Self {
            event,
            native: None,
        }
    }

    fn native(event_type: &str, payload: &Value) -> Self {
        Self {
            event: UnifiedEvent::Native,
            native: Some(NativeEventPayload {
                protocol: "omp".into(),
                event_type: event_type.to_string(),
                payload: payload.clone(),
            }),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct OmpParsedEvent {
    pub events: Vec<OmpMappedEvent>,
    pub metadata: Option<OmpSessionMetadata>,
    pub terminal: bool,
}

/// Stateful OMP JSONL event parser.
#[derive(Debug, Default)]
pub struct OmpEventParser {
    finished: bool,
}

impl OmpEventParser {
    pub fn new() -> Self {
        Self { finished: false }
    }

    pub fn is_finished(&self) -> bool {
        self.finished
    }

    pub fn parse_line(&mut self, line: &str, context: &EventContext) -> Option<OmpParsedEvent> {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return None;
        }
        let value: Value = serde_json::from_str(trimmed).ok()?;
        Some(self.parse_value(&value, context))
    }

    pub fn parse_value(&mut self, value: &Value, context: &EventContext) -> OmpParsedEvent {
        let mut out = OmpParsedEvent::default();
        if self.finished {
            return out;
        }
        let outer = value;
        let payload = outer
            .get("data")
            .filter(|v| v.is_object())
            .or_else(|| outer.get("payload").filter(|v| v.is_object()))
            .or_else(|| outer.get("params").filter(|v| v.is_object()))
            .unwrap_or(outer);
        let type_str = outer
            .get("type")
            .or_else(|| outer.get("event"))
            .or_else(|| outer.get("kind"))
            .and_then(Value::as_str)
            .unwrap_or("native");
        let kind = type_str.to_ascii_lowercase();

        if let Some(metadata) = extract_metadata(payload, outer)
            && matches!(
                kind.as_str(),
                "session"
                    | "session_started"
                    | "session_resumed"
                    | "session_metadata"
                    | "system"
                    | "init"
                    | "initialized"
            )
        {
            out.metadata = Some(metadata);
            out.events.push(OmpMappedEvent::native(type_str, outer));
            return out;
        }

        match kind.as_str() {
            "text"
            | "text_delta"
            | "assistant_delta"
            | "message_delta"
            | "content_delta"
            | "agent_message_delta"
            | "assistant.text" => {
                if let Some(text) =
                    string_in(payload, outer, &["delta", "text", "content", "message"])
                {
                    out.events
                        .push(OmpMappedEvent::plain(UnifiedEvent::TextDelta {
                            message_id: string_in(
                                payload,
                                outer,
                                &["message_id", "messageId", "message", "id"],
                            ),
                            text,
                        }));
                }
            }
            "thinking" | "thinking_delta" | "reasoning" | "reasoning_delta" => {
                if let Some(text) = string_in(
                    payload,
                    outer,
                    &["delta", "text", "thinking", "content", "reasoning"],
                ) {
                    out.events
                        .push(OmpMappedEvent::plain(UnifiedEvent::ThinkingDelta {
                            message_id: string_in(
                                payload,
                                outer,
                                &["message_id", "messageId", "id"],
                            ),
                            text,
                        }));
                }
            }
            "message_started" | "message_start" | "assistant_start" => {
                out.events
                    .push(OmpMappedEvent::plain(UnifiedEvent::MessageStarted {
                        message_id: string_in(payload, outer, &["message_id", "messageId", "id"]),
                        role: MessageRole::Assistant,
                    }));
            }
            "message_completed" | "message_complete" | "message_end" | "assistant_done" => {
                out.events
                    .push(OmpMappedEvent::plain(UnifiedEvent::MessageCompleted {
                        message_id: string_in(payload, outer, &["message_id", "messageId", "id"]),
                    }));
            }
            "tool_call" | "tool_use" | "tool_started" | "tool_call_started" | "tool.call"
            | "tool_use_started" => {
                let tool_call_id = string_in(
                    payload,
                    outer,
                    &["tool_call_id", "toolCallId", "call_id", "id", "tool_use_id"],
                )
                .unwrap_or_else(|| self.next_synthetic_id("tool"));
                let mut name =
                    string_in(payload, outer, &["name", "tool_name", "toolName", "tool"])
                        .unwrap_or_else(|| "tool".to_string());
                if name.is_empty() {
                    name = "tool".into();
                }
                let input = payload
                    .get("input")
                    .or_else(|| payload.get("arguments"))
                    .or_else(|| payload.get("args"))
                    .or_else(|| outer.get("input"))
                    .cloned()
                    .unwrap_or(Value::Null);
                out.events
                    .push(OmpMappedEvent::plain(UnifiedEvent::ToolStarted {
                        tool: ToolInfo {
                            tool_call_id,
                            name,
                            title: string_in(payload, outer, &["title", "display_name"]),
                            kind: string_in(payload, outer, &["tool_kind", "kind"]),
                            input,
                            locations: Vec::new(),
                        },
                    }));
            }
            "tool_result"
            | "tool_completed"
            | "tool_call_completed"
            | "tool.output"
            | "tool_result_completed" => {
                let tool_call_id = string_in(
                    payload,
                    outer,
                    &["tool_call_id", "toolCallId", "call_id", "id", "tool_use_id"],
                )
                .unwrap_or_default();
                let is_error =
                    bool_in(payload, outer, &["is_error", "isError", "error"]).unwrap_or(false);
                let content = tool_output_content(payload, outer);
                out.events
                    .push(OmpMappedEvent::plain(UnifiedEvent::ToolCompleted {
                        tool_call_id,
                        result: ToolResult { content, is_error },
                    }));
            }
            "tool_output" | "tool_output_delta" | "tool_delta" => {
                let tool_call_id = string_in(
                    payload,
                    outer,
                    &["tool_call_id", "toolCallId", "call_id", "id", "tool_use_id"],
                )
                .unwrap_or_default();
                let text = string_in(payload, outer, &["output", "text", "delta", "content"])
                    .unwrap_or_default();
                out.events
                    .push(OmpMappedEvent::plain(UnifiedEvent::ToolOutput {
                        tool_call_id,
                        output: ContentBlock::text(text),
                    }));
            }
            "usage" | "usage_updated" | "token_usage" => {
                let usage_value = payload.get("usage").unwrap_or(payload);
                let usage = UsageInfo {
                    input_tokens: u64_in(
                        usage_value,
                        outer,
                        &[
                            "input_tokens",
                            "inputTokens",
                            "prompt_tokens",
                            "promptTokens",
                        ],
                    ),
                    output_tokens: u64_in(
                        usage_value,
                        outer,
                        &[
                            "output_tokens",
                            "outputTokens",
                            "completion_tokens",
                            "completionTokens",
                        ],
                    ),
                    cached_input_tokens: u64_in(
                        usage_value,
                        outer,
                        &[
                            "cached_input_tokens",
                            "cachedInputTokens",
                            "cache_read_input_tokens",
                        ],
                    ),
                    reasoning_output_tokens: u64_in(
                        usage_value,
                        outer,
                        &[
                            "reasoning_output_tokens",
                            "reasoningOutputTokens",
                            "reasoning_tokens",
                        ],
                    ),
                    cost_usd: f64_in(usage_value, outer, &["cost_usd", "costUsd", "cost"]),
                };
                out.events
                    .push(OmpMappedEvent::plain(UnifiedEvent::UsageUpdated { usage }));
            }
            "done" | "turn_completed" | "completed" | "finished" | "result" => {
                let failed = bool_in(payload, outer, &["success", "ok"])
                    .map(|ok| !ok)
                    .unwrap_or(false)
                    || payload.get("error").is_some_and(|e| !e.is_null())
                    || outer.get("error").is_some_and(|e| !e.is_null());
                if failed {
                    let message = string_in(payload, outer, &["error", "message", "reason"])
                        .unwrap_or_else(|| "omp turn failed".to_string());
                    out.events
                        .push(OmpMappedEvent::plain(UnifiedEvent::TurnFailed {
                            error: AgentError::new(message),
                        }));
                } else {
                    out.events
                        .push(OmpMappedEvent::plain(UnifiedEvent::TurnCompleted));
                }
                out.terminal = true;
                self.finished = true;
            }
            "error" | "turn_failed" | "failed" => {
                let message = string_in(payload, outer, &["message", "error", "reason", "detail"])
                    .unwrap_or_else(|| "omp error".to_string());
                out.events
                    .push(OmpMappedEvent::plain(UnifiedEvent::TurnFailed {
                        error: AgentError::new(message),
                    }));
                out.terminal = true;
                self.finished = true;
            }
            "permission_request" | "permission_requested" | "approval_request" | "permission" => {
                let request = self.build_permission_request(payload, outer, context);
                out.events
                    .push(OmpMappedEvent::plain(UnifiedEvent::PermissionRequested {
                        request,
                    }));
            }
            "question_request" | "question_requested" | "user_question" | "question"
            | "user_input_request" => {
                let request = self.build_question_request(payload, outer, context);
                out.events
                    .push(OmpMappedEvent::plain(UnifiedEvent::QuestionRequested {
                        request,
                    }));
            }
            _ => {
                out.events.push(OmpMappedEvent::native(type_str, outer));
            }
        }
        out
    }

    // Interaction ids land in the durable store, which outlives the parser
    // and process; a per-parser counter would collide across restarts.
    fn next_synthetic_id(&mut self, prefix: &str) -> String {
        format!("{prefix}-{}", uuid::Uuid::new_v4())
    }

    fn request_id(&mut self, payload: &Value, outer: &Value) -> String {
        string_in(
            payload,
            outer,
            &["request_id", "requestId", "id", "tool_call_id"],
        )
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| self.next_synthetic_id("request"))
    }

    fn build_permission_request(
        &mut self,
        payload: &Value,
        outer: &Value,
        context: &EventContext,
    ) -> PermissionRequest {
        let request_id = self.request_id(payload, outer);
        let command = string_in(payload, outer, &["command", "cmd"]);
        let resource = string_in(payload, outer, &["path", "file_path", "resource", "uri"]);
        let title = string_in(
            payload,
            outer,
            &["title", "display_name", "tool_name", "name"],
        )
        .unwrap_or_else(|| "Permission".to_string());
        PermissionRequest {
            id: InteractionId::new(request_id),
            session_id: context.session_id.clone(),
            agent_session_id: context.agent_session_id.clone(),
            turn_id: context.turn_id.clone(),
            provider_id: context.provider_id,
            kind: if command.is_some() {
                PermissionKind::Command
            } else {
                PermissionKind::Tool
            },
            title,
            description: string_in(
                payload,
                outer,
                &["description", "reason", "message", "detail"],
            ),
            resource,
            command,
            options: parse_permission_options(payload, outer, context.localizer()),
            expires_at: None,
        }
    }

    fn build_question_request(
        &mut self,
        payload: &Value,
        outer: &Value,
        context: &EventContext,
    ) -> QuestionRequest {
        let request_id = self.request_id(payload, outer);
        let options_source = payload.get("options").or_else(|| outer.get("options"));
        let mut questions = Vec::new();
        for source in [payload, outer] {
            if let Some(array) = source.get("questions").and_then(Value::as_array) {
                for (index, item) in array.iter().enumerate() {
                    let id = item
                        .get("id")
                        .and_then(value_to_string)
                        .unwrap_or_else(|| format!("question_{index}"));
                    let question_text = item
                        .get("question")
                        .or_else(|| item.get("text"))
                        .or_else(|| item.get("prompt"))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    if question_text.is_empty() {
                        continue;
                    }
                    let options = item
                        .get("options")
                        .and_then(Value::as_array)
                        .map(|options| {
                            options
                                .iter()
                                .filter_map(|option| match option {
                                    Value::String(label) => Some(QuestionOption {
                                        label: label.clone(),
                                        description: None,
                                    }),
                                    Value::Object(obj) => Some(QuestionOption {
                                        label: obj
                                            .get("label")
                                            .and_then(Value::as_str)
                                            .unwrap_or("")
                                            .to_string(),
                                        description: obj
                                            .get("description")
                                            .and_then(Value::as_str)
                                            .map(str::to_string),
                                    }),
                                    _ => None,
                                })
                                .filter(|option| !option.label.is_empty())
                                .collect()
                        })
                        .unwrap_or_default();
                    questions.push(UserQuestion {
                        id,
                        header: item
                            .get("header")
                            .and_then(Value::as_str)
                            .map(str::to_string),
                        question: question_text,
                        options,
                        multi_select: item
                            .get("multi_select")
                            .or_else(|| item.get("multiSelect"))
                            .and_then(Value::as_bool)
                            .unwrap_or(false),
                        is_other: item
                            .get("is_other")
                            .or_else(|| item.get("isOther"))
                            .and_then(Value::as_bool)
                            .unwrap_or(false),
                        is_secret: item
                            .get("is_secret")
                            .or_else(|| item.get("isSecret"))
                            .and_then(Value::as_bool)
                            .unwrap_or(false),
                    });
                }
                if !questions.is_empty() {
                    break;
                }
            }
        }
        if questions.is_empty()
            && let Some(text) = string_in(payload, outer, &["question", "prompt", "message"])
        {
            let options = options_source
                .and_then(Value::as_array)
                .map(|options| {
                    options
                        .iter()
                        .filter_map(|option| match option {
                            Value::String(label) => Some(QuestionOption {
                                label: label.clone(),
                                description: None,
                            }),
                            Value::Object(obj) => Some(QuestionOption {
                                label: obj
                                    .get("label")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_string(),
                                description: obj
                                    .get("description")
                                    .and_then(Value::as_str)
                                    .map(str::to_string),
                            }),
                            _ => None,
                        })
                        .filter(|option| !option.label.is_empty())
                        .collect()
                })
                .unwrap_or_default();
            questions.push(UserQuestion {
                id: "question_0".into(),
                header: string_in(payload, outer, &["header", "title"]),
                question: text,
                options,
                multi_select: false,
                is_other: false,
                is_secret: false,
            });
        }
        let title = string_in(payload, outer, &["title", "header", "name"])
            .unwrap_or_else(|| "Question".to_string());
        QuestionRequest {
            id: InteractionId::new(request_id),
            session_id: context.session_id.clone(),
            agent_session_id: context.agent_session_id.clone(),
            turn_id: context.turn_id.clone(),
            provider_id: context.provider_id,
            title,
            questions,
            expires_at: None,
        }
    }
}

fn value_to_string(value: &Value) -> Option<String> {
    match value {
        Value::String(text) if !text.is_empty() => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        Value::Bool(flag) => Some(flag.to_string()),
        _ => None,
    }
}

fn string_in(payload: &Value, outer: &Value, keys: &[&str]) -> Option<String> {
    for scope in [payload, outer] {
        for key in keys {
            if let Some(value) = scope.get(*key)
                && let Some(text) = value_to_string(value)
            {
                return Some(text);
            }
        }
    }
    None
}

fn u64_in(payload: &Value, outer: &Value, keys: &[&str]) -> Option<u64> {
    for scope in [payload, outer] {
        for key in keys {
            if let Some(value) = scope.get(*key) {
                match value {
                    Value::Number(number) => {
                        if let Some(value) = number.as_u64() {
                            return Some(value);
                        }
                    }
                    Value::String(text) => {
                        if let Ok(value) = text.trim().parse::<u64>() {
                            return Some(value);
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    None
}

fn f64_in(payload: &Value, outer: &Value, keys: &[&str]) -> Option<f64> {
    for scope in [payload, outer] {
        for key in keys {
            if let Some(value) = scope.get(*key) {
                match value {
                    Value::Number(number) => {
                        if let Some(value) = number.as_f64() {
                            return Some(value);
                        }
                    }
                    Value::String(text) => {
                        if let Ok(value) = text.trim().parse::<f64>() {
                            return Some(value);
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    None
}

fn bool_in(payload: &Value, outer: &Value, keys: &[&str]) -> Option<bool> {
    for scope in [payload, outer] {
        for key in keys {
            if let Some(value) = scope.get(*key) {
                if let Some(flag) = value.as_bool() {
                    return Some(flag);
                }
                if let Some(text) = value.as_str() {
                    match text.trim().to_ascii_lowercase().as_str() {
                        "true" | "yes" | "1" | "ok" | "success" => return Some(true),
                        "false" | "no" | "0" | "error" | "failed" => return Some(false),
                        _ => {}
                    }
                }
            }
        }
    }
    None
}

fn extract_metadata(payload: &Value, outer: &Value) -> Option<OmpSessionMetadata> {
    let session_id = string_in(payload, outer, &["session_id", "sessionId", "session"]);
    let model = string_in(payload, outer, &["model", "model_id", "modelId"]);
    let cwd = string_in(
        payload,
        outer,
        &["cwd", "workspace", "working_directory", "workingDirectory"],
    );
    if session_id.is_none() && model.is_none() && cwd.is_none() {
        return None;
    }
    Some(OmpSessionMetadata {
        session_id,
        model,
        cwd,
    })
}

fn tool_output_content(payload: &Value, outer: &Value) -> Vec<ContentBlock> {
    let output = payload
        .get("output")
        .or_else(|| payload.get("content"))
        .or_else(|| payload.get("result"))
        .or_else(|| outer.get("output"))
        .or_else(|| outer.get("content"))
        .or_else(|| outer.get("result"));
    let Some(output) = output else {
        return Vec::new();
    };
    match output {
        Value::Null => Vec::new(),
        Value::String(text) => vec![ContentBlock::text(text.clone())],
        Value::Object(object) => {
            if let Some(text) = object.get("text").and_then(Value::as_str) {
                vec![ContentBlock::text(text)]
            } else {
                vec![ContentBlock::Json {
                    value: output.clone(),
                }]
            }
        }
        Value::Array(items) => {
            let mut blocks = Vec::new();
            for item in items {
                match item {
                    Value::String(text) => blocks.push(ContentBlock::text(text.clone())),
                    _ => blocks.push(ContentBlock::Json {
                        value: item.clone(),
                    }),
                }
            }
            blocks
        }
        other => vec![ContentBlock::Json {
            value: other.clone(),
        }],
    }
}

fn classify_permission_option(
    id: &str,
    kind_hint: Option<&str>,
    label: &str,
) -> PermissionOptionKind {
    let combined = format!(
        "{} {} {}",
        id.to_ascii_lowercase(),
        kind_hint.unwrap_or_default().to_ascii_lowercase(),
        label.to_ascii_lowercase()
    );
    let denies = combined.contains("deny")
        || combined.contains("reject")
        || combined.contains("disallow")
        || combined.contains("拒绝")
        || combined == "no"
        || combined.starts_with("no_")
        || combined.ends_with("_no")
        || combined.contains(" no ");
    let for_session_or_always =
        combined.contains("always") || combined.contains("session") || combined.contains("始终");
    let allows = combined.contains("allow")
        || combined.contains("approve")
        || combined.contains("accept")
        || combined.contains("grant")
        || combined.contains("允许")
        || combined == "yes"
        || combined.starts_with("yes_");
    // Deny/reject checks MUST precede always/session checks: `reject_always`
    // and `deny_session` are rejections, never AllowAlways.
    if denies {
        if for_session_or_always {
            PermissionOptionKind::RejectAlways
        } else {
            PermissionOptionKind::RejectOnce
        }
    } else if for_session_or_always {
        PermissionOptionKind::AllowAlways
    } else if allows {
        PermissionOptionKind::AllowOnce
    } else {
        PermissionOptionKind::Other
    }
}

fn parse_permission_options(
    payload: &Value,
    outer: &Value,
    locale: larkline_i18n::Localizer,
) -> Vec<PermissionOption> {
    let options = payload
        .get("options")
        .or_else(|| payload.get("permission_options"))
        .or_else(|| outer.get("options"))
        .and_then(Value::as_array);
    if let Some(options) = options
        && !options.is_empty()
    {
        let parsed: Vec<PermissionOption> = options
            .iter()
            .enumerate()
            .filter_map(|(index, option)| {
                let (id, label, description, hint) = match option {
                    Value::String(text) => (text.clone(), text.clone(), None, None),
                    Value::Object(object) => {
                        let id = object
                            .get("id")
                            .and_then(Value::as_str)
                            .map(str::to_string)
                            .unwrap_or_else(|| format!("option_{index}"));
                        let label = object
                            .get("label")
                            .or_else(|| object.get("name"))
                            .and_then(Value::as_str)
                            .unwrap_or(&id)
                            .to_string();
                        let description = object
                            .get("description")
                            .and_then(Value::as_str)
                            .map(str::to_string);
                        let hint = object
                            .get("kind")
                            .or_else(|| object.get("option_kind"))
                            .and_then(Value::as_str)
                            .map(str::to_string);
                        (id, label, description, hint)
                    }
                    _ => return None,
                };
                let kind = classify_permission_option(&id, hint.as_deref(), &label);
                Some(PermissionOption {
                    id: id.clone(),
                    label,
                    kind,
                    provider_option_id: Some(id),
                    description,
                })
            })
            .collect();
        if !parsed.is_empty() {
            return parsed;
        }
    }
    vec![
        PermissionOption {
            id: "allow_once".into(),
            label: locale.t("agent.permission.allow_once", &[]),
            kind: PermissionOptionKind::AllowOnce,
            provider_option_id: Some("allow_once".into()),
            description: None,
        },
        PermissionOption {
            id: "allow_always".into(),
            label: locale.t("agent.permission.allow_always", &[]),
            kind: PermissionOptionKind::AllowAlways,
            provider_option_id: Some("allow_always".into()),
            description: None,
        },
        PermissionOption {
            id: "deny_once".into(),
            label: locale.t("agent.permission.reject", &[]),
            kind: PermissionOptionKind::RejectOnce,
            provider_option_id: Some("deny_once".into()),
            description: None,
        },
    ]
}

// ---------------------------------------------------------------------------
// OMP Native Driver
// ---------------------------------------------------------------------------

struct OmpDriverState {
    sessions: HashMap<SessionId, OmpSessionState>,
}

struct OmpSessionState {
    handle: AgentSessionHandle,
    context: DriverContext,
    cwd: PathBuf,
    model: Option<String>,
    effort: Option<String>,
    permissions: RunPermissions,
    options: BTreeMap<String, String>,
    event_sink: Arc<dyn AgentEventSink>,
    native_session_id: Option<String>,
    sequence: u64,
    session_started_emitted: bool,
    active: HashMap<TurnId, ActiveOmpTurn>,
}

struct ActiveOmpTurn {
    commands: mpsc::Sender<OmpTurnCommand>,
}

enum OmpTurnCommand {
    RespondPermission {
        request_id: String,
        decision: PermissionDecision,
        provider_option_id: Option<String>,
        reply: oneshot::Sender<Result<(), AgentError>>,
    },
    RespondQuestion {
        response: QuestionResponse,
        reply: oneshot::Sender<Result<(), AgentError>>,
    },
    DeclineInteraction {
        request_id: String,
        reply: oneshot::Sender<Result<(), AgentError>>,
    },
    Cancel {
        turn_id: TurnId,
        reply: oneshot::Sender<Result<(), AgentError>>,
    },
}

enum PendingOmpServerRequest {
    Permission {
        raw_id: Value,
        options: Vec<PermissionOption>,
    },
    Question {
        raw_id: Value,
    },
}

fn lock_omp(state: &StdMutex<OmpDriverState>) -> MutexGuard<'_, OmpDriverState> {
    state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Independent Oh My Pi native provider driver.
pub struct OmpNativeDriver {
    config: OmpNativeConfig,
    state: Arc<StdMutex<OmpDriverState>>,
}

impl OmpNativeDriver {
    pub fn new(config: OmpNativeConfig) -> Self {
        Self {
            config,
            state: Arc::new(StdMutex::new(OmpDriverState {
                sessions: HashMap::new(),
            })),
        }
    }

    pub fn config(&self) -> &OmpNativeConfig {
        &self.config
    }
}

#[async_trait]
impl AgentDriver for OmpNativeDriver {
    async fn describe(&self) -> Result<ProviderDescriptor, AgentError> {
        Ok(self.config.descriptor())
    }

    async fn capabilities(&self, context: &DriverContext) -> Result<AgentCapabilities, AgentError> {
        Ok(omp_capabilities(larkline_i18n::Localizer::new(
            context.display_locale,
        )))
    }

    async fn start_session(
        &self,
        request: StartSessionRequest,
    ) -> Result<AgentSessionHandle, AgentError> {
        let agent_session_id = request.agent_session_id.clone();
        let handle = AgentSessionHandle {
            session_id: request.context.session_id.clone(),
            agent_session_id: agent_session_id.clone(),
            provider_id: ProviderId::new(OMP_PROVIDER_ID),
            transport: self.config.transport,
            native_session_id: None,
        };
        let cwd = if request.cwd.as_os_str().is_empty() {
            request.context.cwd.clone()
        } else {
            request.cwd
        };
        let state = OmpSessionState {
            handle: handle.clone(),
            context: request.context,
            cwd,
            model: request.model,
            effort: request.effort,
            permissions: request.permissions,
            options: BTreeMap::new(),
            event_sink: request.event_sink,
            native_session_id: None,
            sequence: 0,
            session_started_emitted: false,
            active: HashMap::new(),
        };
        let mut guard = lock_omp(&self.state);
        if guard.sessions.contains_key(&handle.session_id) {
            return Err(AgentError::with_kind(
                AgentErrorKind::InvalidState,
                format!(
                    "session {} is already registered with this driver",
                    handle.session_id
                ),
            ));
        }
        if guard
            .sessions
            .values()
            .any(|session| session.handle.agent_session_id == agent_session_id)
        {
            return Err(AgentError::with_kind(
                AgentErrorKind::InvalidState,
                format!("agent session {agent_session_id} is already registered"),
            ));
        }
        guard.sessions.insert(handle.session_id.clone(), state);
        Ok(handle)
    }

    async fn resume_session(
        &self,
        request: ResumeSessionRequest,
    ) -> Result<AgentSessionHandle, AgentError> {
        let agent_session_id = request.agent_session_id.clone();
        let native_session_id = request.native_session_id;
        let handle = AgentSessionHandle {
            session_id: request.context.session_id.clone(),
            agent_session_id: agent_session_id.clone(),
            provider_id: ProviderId::new(OMP_PROVIDER_ID),
            transport: self.config.transport,
            native_session_id: Some(native_session_id.clone()),
        };
        let cwd = if request.cwd.as_os_str().is_empty() {
            request.context.cwd.clone()
        } else {
            request.cwd
        };
        let state = OmpSessionState {
            handle: handle.clone(),
            context: request.context,
            cwd,
            model: request.model,
            effort: request.effort,
            permissions: request.permissions,
            options: BTreeMap::new(),
            event_sink: request.event_sink,
            native_session_id: Some(native_session_id),
            sequence: 0,
            session_started_emitted: false,
            active: HashMap::new(),
        };
        let mut guard = lock_omp(&self.state);
        if guard.sessions.contains_key(&handle.session_id) {
            return Err(AgentError::with_kind(
                AgentErrorKind::InvalidState,
                format!(
                    "session {} is already registered with this driver",
                    handle.session_id
                ),
            ));
        }
        if guard
            .sessions
            .values()
            .any(|session| session.handle.agent_session_id == agent_session_id)
        {
            return Err(AgentError::with_kind(
                AgentErrorKind::InvalidState,
                format!("agent session {agent_session_id} is already registered"),
            ));
        }
        guard.sessions.insert(handle.session_id.clone(), state);
        Ok(handle)
    }

    async fn end_session(&self, session: &AgentSessionHandle) -> Result<(), AgentError> {
        let Some(state) = lock_omp(&self.state).sessions.remove(&session.session_id) else {
            return Ok(());
        };
        let active: Vec<(TurnId, mpsc::Sender<OmpTurnCommand>)> = state
            .active
            .iter()
            .map(|(turn_id, active)| (turn_id.clone(), active.commands.clone()))
            .collect();
        for (turn_id, commands) in active {
            let (reply_tx, reply_rx) = oneshot::channel();
            if commands
                .send(OmpTurnCommand::Cancel {
                    turn_id,
                    reply: reply_tx,
                })
                .await
                .is_ok()
            {
                let _ = tokio::time::timeout(Duration::from_secs(5), reply_rx).await;
            }
        }
        let mut emitter = NativeEnvelopeEmitter::new(
            state.handle.session_id.clone(),
            state.handle.agent_session_id.clone(),
            state.handle.provider_id,
            state.sequence,
        );
        let envelope = emitter.emit(None, UnifiedEvent::SessionEnded, None);
        let _ = state.event_sink.publish(envelope).await;
        Ok(())
    }

    async fn send_message(
        &self,
        session: &AgentSessionHandle,
        request: SendMessageRequest,
    ) -> Result<TurnHandle, AgentError> {
        let turn_id = request.turn_id.clone();
        let rendered = render_prompt(&request.content);
        let snapshot = {
            let mut guard = lock_omp(&self.state);
            let state = guard.sessions.get_mut(&session.session_id).ok_or_else(|| {
                AgentError::with_kind(
                    AgentErrorKind::InvalidState,
                    format!("unknown session {}", session.session_id),
                )
            })?;
            if !state.active.is_empty() {
                return Err(AgentError::with_kind(
                    AgentErrorKind::InvalidState,
                    "a turn is already active for this session",
                ));
            }
            let first_session_event = if !state.session_started_emitted {
                state.session_started_emitted = true;
                Some(if state.native_session_id.is_some() {
                    UnifiedEvent::SessionResumed
                } else {
                    UnifiedEvent::SessionStarted
                })
            } else {
                None
            };
            let snapshot = OmpTurnSnapshot {
                session_id: state.handle.session_id.clone(),
                agent_session_id: state.handle.agent_session_id.clone(),
                provider_id: state.handle.provider_id,
                context: state.context.clone(),
                cwd: state.cwd.clone(),
                model: state.model.clone(),
                effort: state.effort.clone(),
                permissions: state.permissions,
                options: state.options.clone(),
                event_sink: state.event_sink.clone(),
                native_session_id: state.native_session_id.clone(),
                sequence: state.sequence,
                first_session_event,
            };
            let (tx, rx) = mpsc::channel::<OmpTurnCommand>(8);
            state
                .active
                .insert(turn_id.clone(), ActiveOmpTurn { commands: tx });
            (snapshot, rx)
        };
        let (snapshot, command_rx) = snapshot;
        let args = self
            .config
            .resolved_args(snapshot.native_session_id.as_deref());
        let process = match SpawnedProcess::spawn(&self.config.binary, &args, &snapshot.cwd) {
            Ok(process) => process,
            Err(err) => {
                lock_omp(&self.state)
                    .sessions
                    .get_mut(&session.session_id)
                    .map(|state| state.active.remove(&turn_id));
                return Err(err);
            }
        };
        let state = self.state.clone();
        let session_id = session.session_id.clone();
        let cleanup_turn_id = turn_id.clone();
        let task_turn_id = turn_id.clone();
        tokio::spawn(async move {
            run_omp_turn(OmpTurnRun {
                process,
                snapshot,
                turn_id: task_turn_id,
                prompt: rendered.text,
                images: rendered.images,
                commands: command_rx,
                state,
                session_id,
                cleanup_turn_id,
            })
            .await;
        });
        Ok(TurnHandle {
            turn_id,
            session_id: session.session_id.clone(),
            agent_session_id: session.agent_session_id.clone(),
        })
    }

    async fn cancel_turn(
        &self,
        session: &AgentSessionHandle,
        turn: &TurnHandle,
    ) -> Result<(), AgentError> {
        let commands = {
            let guard = lock_omp(&self.state);
            let Some(state) = guard.sessions.get(&session.session_id) else {
                return Ok(());
            };
            state
                .active
                .get(&turn.turn_id)
                .map(|active| active.commands.clone())
        };
        let Some(commands) = commands else {
            return Ok(());
        };
        let (reply_tx, reply_rx) = oneshot::channel();
        commands
            .send(OmpTurnCommand::Cancel {
                turn_id: turn.turn_id.clone(),
                reply: reply_tx,
            })
            .await
            .map_err(|_| {
                AgentError::with_kind(AgentErrorKind::InvalidState, "omp turn task is not running")
            })?;
        tokio::time::timeout(Duration::from_secs(10), reply_rx)
            .await
            .map_err(|_| AgentError::with_kind(AgentErrorKind::Timeout, "omp cancel timed out"))?
            .map_err(|_| {
                AgentError::with_kind(AgentErrorKind::InvalidState, "omp turn task ended early")
            })?
    }

    async fn respond_permission(
        &self,
        session: &AgentSessionHandle,
        request_id: &str,
        decision: PermissionDecision,
        provider_option_id: Option<String>,
    ) -> Result<(), AgentError> {
        let commands = self.active_commands(session).await?;
        let (reply_tx, reply_rx) = oneshot::channel();
        commands
            .send(OmpTurnCommand::RespondPermission {
                request_id: request_id.to_string(),
                decision,
                provider_option_id,
                reply: reply_tx,
            })
            .await
            .map_err(|_| {
                AgentError::with_kind(AgentErrorKind::InvalidState, "omp turn task is not running")
            })?;
        reply_rx.await.map_err(|_| {
            AgentError::with_kind(AgentErrorKind::InvalidState, "omp turn task ended early")
        })?
    }

    async fn respond_question(
        &self,
        session: &AgentSessionHandle,
        response: QuestionResponse,
    ) -> Result<(), AgentError> {
        let commands = self.active_commands(session).await?;
        let (reply_tx, reply_rx) = oneshot::channel();
        commands
            .send(OmpTurnCommand::RespondQuestion {
                response,
                reply: reply_tx,
            })
            .await
            .map_err(|_| {
                AgentError::with_kind(AgentErrorKind::InvalidState, "omp turn task is not running")
            })?;
        reply_rx.await.map_err(|_| {
            AgentError::with_kind(AgentErrorKind::InvalidState, "omp turn task ended early")
        })?
    }

    async fn decline_interaction(
        &self,
        session: &AgentSessionHandle,
        request_id: &str,
    ) -> Result<(), AgentError> {
        let commands = self.active_commands(session).await?;
        let (reply_tx, reply_rx) = oneshot::channel();
        commands
            .send(OmpTurnCommand::DeclineInteraction {
                request_id: request_id.to_string(),
                reply: reply_tx,
            })
            .await
            .map_err(|_| {
                AgentError::with_kind(AgentErrorKind::InvalidState, "omp turn task is not running")
            })?;
        reply_rx.await.map_err(|_| {
            AgentError::with_kind(AgentErrorKind::InvalidState, "omp turn task ended early")
        })?
    }

    async fn set_config(
        &self,
        session: &AgentSessionHandle,
        request: SetConfigRequest,
    ) -> Result<ConfigSnapshot, AgentError> {
        let mut guard = lock_omp(&self.state);
        let state = guard.sessions.get_mut(&session.session_id).ok_or_else(|| {
            AgentError::with_kind(
                AgentErrorKind::InvalidState,
                format!("unknown session {}", session.session_id),
            )
        })?;
        if let Some(model) = request.model {
            state.model = model;
        }
        if let Some(effort) = request.effort {
            state.effort = effort;
        }
        for (key, value) in request.options {
            state.options.insert(key, value);
        }
        let caps = omp_capabilities(larkline_i18n::Localizer::default());
        Ok(build_config_snapshot(
            &caps,
            &state.model,
            &state.effort,
            &state.options,
        ))
    }

    fn session_native_id(&self, session: &AgentSessionHandle) -> Option<String> {
        lock_omp(&self.state)
            .sessions
            .get(&session.session_id)
            .and_then(|state| state.native_session_id.clone())
            .or_else(|| session.native_session_id.clone())
    }

    async fn shutdown(&self) -> Result<(), AgentError> {
        let sessions: Vec<AgentSessionHandle> = lock_omp(&self.state)
            .sessions
            .values()
            .map(|state| state.handle.clone())
            .collect();
        for session in sessions {
            self.end_session(&session).await?;
        }
        Ok(())
    }
}

impl OmpNativeDriver {
    async fn active_commands(
        &self,
        session: &AgentSessionHandle,
    ) -> Result<mpsc::Sender<OmpTurnCommand>, AgentError> {
        let guard = lock_omp(&self.state);
        let state = guard.sessions.get(&session.session_id).ok_or_else(|| {
            AgentError::with_kind(
                AgentErrorKind::InvalidState,
                format!("unknown session {}", session.session_id),
            )
        })?;
        state
            .active
            .values()
            .next()
            .map(|active| active.commands.clone())
            .ok_or_else(|| AgentError::with_kind(AgentErrorKind::InvalidState, "no active turn"))
    }
}

struct OmpTurnSnapshot {
    session_id: SessionId,
    agent_session_id: AgentSessionRecordId,
    provider_id: ProviderId,
    context: DriverContext,
    cwd: PathBuf,
    model: Option<String>,
    effort: Option<String>,
    permissions: RunPermissions,
    options: BTreeMap<String, String>,
    event_sink: Arc<dyn AgentEventSink>,
    native_session_id: Option<String>,
    sequence: u64,
    first_session_event: Option<UnifiedEvent>,
}

struct OmpTurnRun {
    process: SpawnedProcess,
    snapshot: OmpTurnSnapshot,
    turn_id: TurnId,
    prompt: String,
    images: Vec<String>,
    commands: mpsc::Receiver<OmpTurnCommand>,
    state: Arc<StdMutex<OmpDriverState>>,
    session_id: SessionId,
    cleanup_turn_id: TurnId,
}

async fn run_omp_turn(run: OmpTurnRun) {
    let OmpTurnRun {
        mut process,
        snapshot,
        turn_id,
        prompt,
        images,
        mut commands,
        state,
        session_id,
        cleanup_turn_id,
    } = run;
    let _ = (
        &snapshot.context,
        &snapshot.cwd,
        &snapshot.permissions,
        &snapshot.options,
    );
    let mut emitter = NativeEnvelopeEmitter::new(
        snapshot.session_id.clone(),
        snapshot.agent_session_id.clone(),
        snapshot.provider_id,
        snapshot.sequence,
    );
    let mut parser = OmpEventParser::new();
    let mut correlator = OmpRequestCorrelator::new();
    let mut pending_requests: HashMap<String, PendingOmpServerRequest> = HashMap::new();
    let mut native_session_id = snapshot.native_session_id.clone();
    let mut terminal = false;
    let mut cancelled = false;
    let context = EventContext {
        session_id: snapshot.session_id.clone(),
        agent_session_id: snapshot.agent_session_id.clone(),
        turn_id: turn_id.clone(),
        provider_id: snapshot.provider_id,
        display_locale: snapshot.context.display_locale,
    };

    if let Some(event) = snapshot.first_session_event {
        let envelope = emitter.emit(None, event, None);
        let _ = snapshot.event_sink.publish(envelope).await;
    }
    let envelope = emitter.emit(Some(turn_id.clone()), UnifiedEvent::TurnStarted, None);
    let _ = snapshot.event_sink.publish(envelope).await;

    let request_id = correlator.register("prompt", Some(turn_id.clone()));
    let mut params = serde_json::Map::new();
    params.insert("prompt".into(), Value::String(prompt));
    if !images.is_empty() {
        params.insert("images".into(), json!(images));
    }
    if let Some(model) = &snapshot.model {
        params.insert("model".into(), json!(model));
    }
    if let Some(effort) = &snapshot.effort {
        params.insert("effort".into(), json!(effort));
    }
    if let Some(session) = &native_session_id {
        params.insert("session_id".into(), json!(session));
    }
    let frame = json!({
        "id": request_id,
        "method": "prompt",
        "params": Value::Object(params),
    });
    if let Err(err) = process.send_value(&frame) {
        let envelope = emitter.emit(
            Some(turn_id.clone()),
            UnifiedEvent::TurnFailed { error: err },
            None,
        );
        let _ = snapshot.event_sink.publish(envelope).await;
        terminal = true;
    }

    while !terminal {
        tokio::select! {
            biased;
            command = commands.recv() => {
                match command {
                    Some(OmpTurnCommand::RespondPermission { request_id, decision, provider_option_id, reply }) => {
                        let Some(pending) = pending_requests.remove(&request_id) else {
                            let _ = reply.send(Err(AgentError::with_kind(
                                AgentErrorKind::InvalidState,
                                format!("no pending omp permission request {request_id}"),
                            )));
                            continue;
                        };
                        let PendingOmpServerRequest::Permission { raw_id, options } = pending else {
                            let _ = reply.send(Err(AgentError::with_kind(
                                AgentErrorKind::InvalidState,
                                format!("pending omp request {request_id} is not a permission request"),
                            )));
                            continue;
                        };
                        let (allows, option_id) = resolve_omp_permission_response(
                            &decision,
                            provider_option_id.as_deref(),
                            &options,
                        );
                        let response =
                            omp_permission_response_frame(&raw_id, allows, option_id.as_deref());
                        let result = process.send_value(&response);
                        let _ = reply.send(result);
                    }
                    Some(OmpTurnCommand::RespondQuestion { response, reply }) => {
                        let request_id = response.id.as_str().to_string();
                        let Some(pending) = pending_requests.remove(&request_id) else {
                            let _ = reply.send(Err(AgentError::with_kind(
                                AgentErrorKind::InvalidState,
                                format!("no pending omp question request {request_id}"),
                            )));
                            continue;
                        };
                        let PendingOmpServerRequest::Question { raw_id } = pending else {
                            let _ = reply.send(Err(AgentError::with_kind(
                                AgentErrorKind::InvalidState,
                                format!("pending omp request {request_id} is not a question request"),
                            )));
                            continue;
                        };
                        let answers: serde_json::Map<String, Value> = response
                            .answers
                            .iter()
                            .map(|answer| {
                                (
                                    answer.question_id.clone(),
                                    json!({ "answers": answer.answers }),
                                )
                            })
                            .collect();
                        let response = json!({
                            "id": raw_id,
                            "result": { "answers": Value::Object(answers) }
                        });
                        let result = process.send_value(&response);
                        let _ = reply.send(result);
                    }
                    Some(OmpTurnCommand::DeclineInteraction { request_id, reply }) => {
                        let Some(pending) = pending_requests.remove(&request_id) else {
                            let _ = reply.send(Err(AgentError::with_kind(
                                AgentErrorKind::InvalidState,
                                format!("no pending omp interaction {request_id}"),
                            )));
                            continue;
                        };
                        let result = match pending {
                            PendingOmpServerRequest::Permission { raw_id, options } => {
                                let (allows, option_id) = resolve_omp_permission_response(
                                    &PermissionDecision::DenyOnce,
                                    None,
                                    &options,
                                );
                                let response = omp_permission_response_frame(
                                    &raw_id,
                                    allows,
                                    option_id.as_deref(),
                                );
                                process.send_value(&response)
                            }
                            PendingOmpServerRequest::Question { raw_id } => {
                                let response = omp_question_decline_frame(&raw_id);
                                process.send_value(&response)
                            }
                        };
                        let _ = reply.send(result);
                    }
                    Some(OmpTurnCommand::Cancel { turn_id: requested_turn, reply }) => {
                        if requested_turn != turn_id && requested_turn.as_str() != "shutdown" {
                            let _ = reply.send(Ok(()));
                            continue;
                        }
                        let cancel_id = correlator.allocate_id();
                        let cancel_frame = json!({
                            "id": cancel_id,
                            "method": "cancel",
                            "params": {
                                "turn_id": turn_id,
                                "request_id": request_id,
                                "session_id": native_session_id,
                            }
                        });
                        let _ = process.send_value(&cancel_frame);
                        process.close_stdin();
                        process.kill().await;
                        let envelope = emitter.emit(
                            Some(turn_id.clone()),
                            UnifiedEvent::TurnCancelled,
                            None,
                        );
                        let _ = snapshot.event_sink.publish(envelope).await;
                        cancelled = true;
                        terminal = true;
                        let _ = reply.send(Ok(()));
                    }
                    None => {
                        // No command sender remains; keep draining events until
                        // the process terminates on its own.
                        break;
                    }
                }
            }
            line = process.next_line() => {
                match line {
                    Some(line) => {
                        let trimmed = line.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        let Ok(value) = serde_json::from_str::<Value>(trimmed) else {
                            tracing::debug!(line = %trimmed, "non-json omp output");
                            continue;
                        };
                        match classify_omp_frame(&value) {
                            OmpFrame::Event(value) => {
                                let parsed = parser.parse_value(&value, &context);
                                if let Some(metadata) = parsed.metadata
                                    && let Some(session) = metadata.session_id {
                                        native_session_id = Some(session.clone());
                                        let mut guard = lock_omp(&state);
                                        if let Some(session_state) = guard.sessions.get_mut(&session_id) {
                                            session_state.native_session_id = Some(session);
                                        }
                                    }
                                for mapped in parsed.events {
                                    let envelope = emitter.emit(
                                        Some(turn_id.clone()),
                                        mapped.event,
                                        mapped.native,
                                    );
                                    let _ = snapshot.event_sink.publish(envelope).await;
                                }
                                if parsed.terminal {
                                    terminal = true;
                                }
                            }
                            OmpFrame::Response { id, result, error } => {
                                let pending = correlator.resolve_value(&id);
                                let matched_prompt = pending.as_ref().is_some_and(|pending| {
                                    pending.id == request_id
                                });
                                if !matched_prompt {
                                    continue;
                                }
                                if let Some(error) = error {
                                    let message = error
                                        .get("message")
                                        .and_then(Value::as_str)
                                        .map(str::to_string)
                                        .unwrap_or_else(|| error.to_string());
                                    let envelope = emitter.emit(
                                        Some(turn_id.clone()),
                                        UnifiedEvent::TurnFailed {
                                            error: AgentError::new(message),
                                        },
                                        None,
                                    );
                                    let _ = snapshot.event_sink.publish(envelope).await;
                                } else {
                                    if let Some(result) = &result
                                        && let Some(metadata) = extract_metadata(result, result)
                                        && let Some(session) = metadata.session_id
                                    {
                                        native_session_id = Some(session.clone());
                                        let envelope = emitter.emit(
                                            Some(turn_id.clone()),
                                            UnifiedEvent::Native,
                                            Some(NativeEventPayload {
                                                protocol: "omp".into(),
                                                event_type: "session_metadata".into(),
                                                payload: json!({
                                                    "session_id": session,
                                                    "result": result,
                                                }),
                                            }),
                                        );
                                        let _ = snapshot.event_sink.publish(envelope).await;
                                    }
                                    let envelope = emitter.emit(
                                        Some(turn_id.clone()),
                                        UnifiedEvent::TurnCompleted,
                                        None,
                                    );
                                    let _ = snapshot.event_sink.publish(envelope).await;
                                }
                                terminal = true;
                            }
                            OmpFrame::ServerRequest { id, method, params } => {
                                let lower = method.to_ascii_lowercase();
                                let is_permission = lower.contains("permission")
                                    || lower.contains("approval")
                                    || lower.contains("approve");
                                let is_question = lower.contains("question")
                                    || lower.contains("user_input")
                                    || lower.contains("input_request")
                                    || lower.contains("ask");
                                if is_permission || is_question {
                                    let synthetic = json!({
                                        "type": if is_permission { "permission_request" } else { "question_request" },
                                        "request_id": id,
                                        "payload": params,
                                        "method": method,
                                    });
                                    let parsed = parser.parse_value(&synthetic, &context);
                                    for mapped in parsed.events {
                                        if let UnifiedEvent::PermissionRequested { request } = &mapped.event {
                                            pending_requests.insert(
                                                request.id.as_str().to_string(),
                                                PendingOmpServerRequest::Permission {
                                                    raw_id: id.clone(),
                                                    options: request.options.clone(),
                                                },
                                            );
                                        } else if let UnifiedEvent::QuestionRequested { request } = &mapped.event {
                                            pending_requests.insert(
                                                request.id.as_str().to_string(),
                                                PendingOmpServerRequest::Question {
                                                    raw_id: id.clone(),
                                                },
                                            );
                                        }
                                        let envelope = emitter.emit(
                                            Some(turn_id.clone()),
                                            mapped.event,
                                            mapped.native,
                                        );
                                        let _ = snapshot.event_sink.publish(envelope).await;
                                    }
                                } else {
                                    let envelope = emitter.emit(
                                        Some(turn_id.clone()),
                                        UnifiedEvent::Native,
                                        Some(NativeEventPayload {
                                            protocol: "omp".into(),
                                            event_type: method.clone(),
                                            payload: params.clone(),
                                        }),
                                    );
                                    let _ = snapshot.event_sink.publish(envelope).await;
                                    let response = json!({
                                        "id": id,
                                        "error": {
                                            "code": -32601,
                                            "message": "larkline does not support this omp request"
                                        }
                                    });
                                    let _ = process.send_value(&response);
                                }
                            }
                            OmpFrame::Unknown => {
                                tracing::debug!(?value, "ignored omp frame");
                            }
                        }
                    }
                    None => {
                        if !terminal && !cancelled {
                            let envelope = emitter.emit(
                                Some(turn_id.clone()),
                                UnifiedEvent::TurnFailed {
                                    error: AgentError::with_kind(
                                        AgentErrorKind::ProcessExited,
                                        "omp process exited before a terminal event",
                                    ),
                                },
                                None,
                            );
                            let _ = snapshot.event_sink.publish(envelope).await;
                        }
                        terminal = true;
                    }
                }
            }
        }
    }

    if !cancelled {
        process.close_stdin();
        process.kill().await;
    }
    let sequence = emitter.sequence();
    let mut guard = lock_omp(&state);
    if let Some(session_state) = guard.sessions.get_mut(&session_id) {
        session_state.sequence = sequence;
        session_state.native_session_id = native_session_id;
        session_state.active.remove(&cleanup_turn_id);
    }
}

fn resolve_omp_permission_response(
    decision: &PermissionDecision,
    provider_option_id: Option<&str>,
    options: &[PermissionOption],
) -> (bool, Option<String>) {
    let option_id = match decision {
        PermissionDecision::ProviderOption { option_id } => Some(option_id.clone()),
        _ => provider_option_id
            .map(str::to_string)
            .or_else(|| decision.default_option_id(options))
            .or_else(|| match decision {
                // A safe deny may select any offered rejection when no
                // canonical reject_once id exists.
                PermissionDecision::DenyOnce => options
                    .iter()
                    .find(|option| {
                        matches!(
                            option.kind,
                            PermissionOptionKind::RejectOnce | PermissionOptionKind::RejectAlways
                        )
                    })
                    .map(|option| {
                        option
                            .provider_option_id
                            .clone()
                            .unwrap_or_else(|| option.id.clone())
                    }),
                _ => None,
            }),
    };
    let option_allows = option_id.as_deref().and_then(|id| {
        options
            .iter()
            .find(|option| option.id == id || option.provider_option_id.as_deref() == Some(id))
            .and_then(|option| match option.kind {
                PermissionOptionKind::AllowOnce | PermissionOptionKind::AllowAlways => Some(true),
                PermissionOptionKind::RejectOnce | PermissionOptionKind::RejectAlways => {
                    Some(false)
                }
                _ => None,
            })
    });
    let allows = option_allows.unwrap_or_else(|| match decision {
        PermissionDecision::AllowOnce | PermissionDecision::AllowAlways => true,
        PermissionDecision::DenyOnce | PermissionDecision::DenyAlways => false,
        PermissionDecision::ProviderOption { option_id } => matches!(
            classify_permission_option(option_id, None, ""),
            PermissionOptionKind::AllowOnce | PermissionOptionKind::AllowAlways
        ),
    });
    (allows, option_id)
}

fn omp_permission_response_frame(raw_id: &Value, allows: bool, option_id: Option<&str>) -> Value {
    json!({
        "id": raw_id,
        "result": {
            "allow": allows,
            "decision": if allows { "allow" } else { "deny" },
            "option_id": option_id,
        }
    })
}

fn omp_question_decline_frame(raw_id: &Value) -> Value {
    // Empty answers is the protocol's valid "no answer" result; the server
    // can finish the turn instead of waiting forever on a headless run.
    json!({
        "id": raw_id,
        "result": { "answers": {} }
    })
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use larkline_kernel::domain::agent_event::AgentEvent as UnifiedEvent;

    fn context() -> EventContext {
        EventContext::new("s1", "a1", "t1", "omp")
    }

    #[test]
    fn omp_is_an_independent_provider_with_experimental_capabilities() {
        assert_ne!(
            ProviderId::new(OMP_PROVIDER_ID),
            ProviderId::new(ProviderId::PI)
        );
        assert_eq!(ProviderId::new("omp").provider_id(), "omp");
        assert_eq!(ProviderId::new("omp").binary_name(), "omp");

        let config = OmpNativeConfig::default()
            .with_binary("/opt/omp")
            .with_args(["--jsonl", "--verbose"])
            .with_resume_args(["--resume", "{session_id}"]);
        let descriptor = config.descriptor();
        assert_eq!(descriptor.id.as_str(), "omp");
        assert_eq!(descriptor.display_name, "Oh My Pi");
        assert_eq!(descriptor.transport, AgentTransport::NativeStdio);
        assert_eq!(descriptor.binary, PathBuf::from("/opt/omp"));
        assert_eq!(
            config.resolved_args(Some("sess-9")),
            vec!["--jsonl", "--verbose", "--resume", "sess-9"]
        );
        assert_eq!(config.resolved_args(None), vec!["--jsonl", "--verbose"]);

        let caps = config.capabilities_snapshot();
        assert_eq!(caps.agent, ProviderId::new("omp"));
        assert_eq!(
            caps.thinking,
            larkline_kernel::domain::capabilities::CapabilitySupport::Unknown
        );
        assert!(caps.streaming);
        assert!(caps.tool_updates);
        assert!(!caps.permission_requests);
        assert!(!caps.user_questions);
        assert!(!caps.image_input);
        assert!(caps.session_resume);
        assert!(!caps.model_selection);
        assert!(!caps.effort_selection);
        assert!(caps.native_extensions.contains(&"omp.experimental".into()));
        assert!(
            caps.native_extensions
                .contains(&"omp.request_correlation".into())
        );
        assert_eq!(caps.models.len(), 1);
        assert!(caps.models[0].is_default);
    }

    #[test]
    fn omp_parser_maps_streaming_text_tools_usage_and_terminal_events() {
        let mut parser = OmpEventParser::new();
        let context = context();

        let parsed = parser.parse_value(
            &json!({"type":"text_delta","message_id":"m1","delta":"hello"}),
            &context,
        );
        assert_eq!(parsed.events.len(), 1);
        assert_eq!(
            parsed.events[0].event,
            UnifiedEvent::TextDelta {
                message_id: Some("m1".into()),
                text: "hello".into()
            }
        );

        let parsed = parser.parse_value(&json!({"type":"thinking_delta","delta":"hmm"}), &context);
        assert!(matches!(
            &parsed.events[0].event,
            UnifiedEvent::ThinkingDelta { text, .. } if text == "hmm"
        ));

        let parsed = parser.parse_value(
            &json!({
                "type":"tool_call",
                "id":"call_1",
                "name":"bash",
                "input":{"command":"ls"}
            }),
            &context,
        );
        assert!(matches!(
            &parsed.events[0].event,
            UnifiedEvent::ToolStarted { tool }
                if tool.tool_call_id == "call_1"
                    && tool.name == "bash"
                    && tool.input["command"] == "ls"
        ));

        let parsed = parser.parse_value(
            &json!({
                "type":"tool_result",
                "tool_call_id":"call_1",
                "output":"a\nb",
                "is_error":false
            }),
            &context,
        );
        assert!(matches!(
            &parsed.events[0].event,
            UnifiedEvent::ToolCompleted { tool_call_id, result }
                if tool_call_id == "call_1" && !result.is_error
                    && result.content == vec![ContentBlock::text("a\nb")]
        ));

        let parsed = parser.parse_value(
            &json!({
                "type":"usage",
                "usage":{
                    "input_tokens":12,
                    "output_tokens":4,
                    "cached_input_tokens":2,
                    "cost_usd":0.01
                }
            }),
            &context,
        );
        assert!(matches!(
            &parsed.events[0].event,
            UnifiedEvent::UsageUpdated { usage }
                if usage.input_tokens == Some(12)
                    && usage.output_tokens == Some(4)
                    && usage.cached_input_tokens == Some(2)
        ));

        let parsed = parser.parse_value(&json!({"type":"turn_completed"}), &context);
        assert!(parsed.terminal);
        assert!(parser.is_finished());
        assert_eq!(parsed.events[0].event, UnifiedEvent::TurnCompleted);
    }

    #[test]
    fn omp_parser_tracks_session_metadata_and_preserves_unknown_events() {
        let mut parser = OmpEventParser::new();
        let context = context();
        let parsed = parser.parse_value(
            &json!({
                "type":"session_started",
                "session_id":"omp_sess_1",
                "model":"omp-model",
                "cwd":"/work"
            }),
            &context,
        );
        let metadata = parsed.metadata.expect("metadata");
        assert_eq!(metadata.session_id.as_deref(), Some("omp_sess_1"));
        assert_eq!(metadata.model.as_deref(), Some("omp-model"));
        assert_eq!(metadata.cwd.as_deref(), Some("/work"));
        assert_eq!(parsed.events[0].event, UnifiedEvent::Native);
        assert_eq!(
            parsed.events[0].native.as_ref().expect("native").event_type,
            "session_started"
        );

        let parsed = parser.parse_value(&json!({"type":"custom_event","value":7}), &context);
        assert_eq!(parsed.events[0].event, UnifiedEvent::Native);
        let native = parsed.events[0].native.as_ref().expect("native payload");
        assert_eq!(native.protocol, "omp");
        assert_eq!(native.event_type, "custom_event");
        assert_eq!(native.payload["value"], 7);
    }

    #[test]
    fn omp_synthetic_interaction_ids_are_unique_across_parsers() {
        fn permission_id(parser: &mut OmpEventParser, context: &EventContext) -> String {
            let parsed = parser.parse_value(
                &json!({
                    "type": "permission_request",
                    "tool_name": "bash",
                    "command": "ls"
                }),
                context,
            );
            let UnifiedEvent::PermissionRequested { request } = &parsed.events[0].event else {
                panic!(
                    "expected permission request, got {:?}",
                    parsed.events[0].event
                );
            };
            request.id.as_str().to_string()
        }

        let context = context();
        let mut first_parser = OmpEventParser::new();
        let first = permission_id(&mut first_parser, &context);
        let second = permission_id(&mut first_parser, &context);
        let mut restarted_parser = OmpEventParser::new();
        let after_restart = permission_id(&mut restarted_parser, &context);

        assert_ne!(first, second, "ids must not repeat within one parser");
        assert_ne!(
            first, after_restart,
            "a new parser must not collide with durable historical ids"
        );
        for id in [&first, &second, &after_restart] {
            let suffix = id
                .strip_prefix("request-")
                .unwrap_or_else(|| panic!("unexpected synthetic id: {id}"));
            uuid::Uuid::parse_str(suffix).expect("synthetic id suffix is a UUID");
        }
    }

    #[test]
    fn omp_parser_maps_permission_and_question_requests() {
        let mut parser = OmpEventParser::new();
        let context = context();
        let parsed = parser.parse_value(
            &json!({
                "type":"permission_request",
                "request_id":"perm_1",
                "tool_name":"bash",
                "command":"rm -rf tmp",
                "description":"clean temp files",
                "options":[
                    {"id":"allow_once","label":"Allow"},
                    {"id":"allow_always","label":"Always"}
                ]
            }),
            &context,
        );
        let UnifiedEvent::PermissionRequested { request } = &parsed.events[0].event else {
            panic!(
                "expected permission request, got {:?}",
                parsed.events[0].event
            );
        };
        assert_eq!(request.id.as_str(), "perm_1");
        assert_eq!(request.kind, PermissionKind::Command);
        assert_eq!(request.provider_id.as_str(), "omp");
        assert_eq!(request.command.as_deref(), Some("rm -rf tmp"));
        assert_eq!(request.options.len(), 2);
        assert_eq!(request.options[1].kind, PermissionOptionKind::AllowAlways);

        let parsed = parser.parse_value(
            &json!({
                "type":"question_request",
                "request_id":"q_1",
                "title":"Need input",
                "questions":[{
                    "id":"q_fruit",
                    "header":"Fruit",
                    "question":"Which fruit?",
                    "options":[{"label":"Apple","description":"red"}]
                }]
            }),
            &context,
        );
        let UnifiedEvent::QuestionRequested { request } = &parsed.events[0].event else {
            panic!(
                "expected question request, got {:?}",
                parsed.events[0].event
            );
        };
        assert_eq!(request.id.as_str(), "q_1");
        assert_eq!(request.questions.len(), 1);
        assert_eq!(request.questions[0].id, "q_fruit");
        assert_eq!(request.questions[0].options[0].label, "Apple");
    }

    #[test]
    fn omp_frames_classify_and_correlate_requests() {
        let response = json!({"id": 3, "result": {"ok": true}});
        assert!(matches!(
            classify_omp_frame(&response),
            OmpFrame::Response {
                result: Some(_),
                ..
            }
        ));
        let server_request = json!({"id": 7, "method": "permission/request", "params": {"x": 1}});
        assert!(matches!(
            classify_omp_frame(&server_request),
            OmpFrame::ServerRequest { method, .. } if method == "permission/request"
        ));
        let event = json!({"type": "text_delta", "delta": "hi"});
        assert!(matches!(classify_omp_frame(&event), OmpFrame::Event(_)));
        assert!(matches!(
            classify_omp_frame(&json!({"method": "turn_started"})),
            OmpFrame::Event(_)
        ));
        assert!(matches!(
            classify_omp_frame(&json!([1, 2, 3])),
            OmpFrame::Unknown
        ));

        let mut correlator = OmpRequestCorrelator::new();
        let turn_id = TurnId::new("t1");
        let id = correlator.register("prompt", Some(turn_id.clone()));
        assert_eq!(id, 1);
        assert_eq!(correlator.pending_len(), 1);
        let pending = correlator
            .resolve_value(&json!("1"))
            .expect("string id resolves");
        assert_eq!(pending.method, "prompt");
        assert_eq!(pending.turn_id, Some(turn_id));
        assert!(correlator.is_empty());
        assert_eq!(correlator.register("cancel", None), 2);
    }

    #[test]
    fn omp_line_parser_ignores_non_json_and_empty_lines() {
        let mut parser = OmpEventParser::new();
        let context = context();
        assert!(parser.parse_line("", &context).is_none());
        assert!(parser.parse_line("not json", &context).is_none());
        let parsed = parser
            .parse_line(r#"{"type":"done"}"#, &context)
            .expect("done");
        assert!(parsed.terminal);
    }

    #[test]
    fn omp_permission_option_classification_prioritizes_deny_and_session_semantics() {
        let parsed = parse_permission_options(
            &json!({
                "options": [
                    {"id": "allow_once", "label": "Allow"},
                    {"id": "allow_always", "label": "Always"},
                    {"id": "allow_session", "label": "Session"},
                    {"id": "deny_once", "label": "Deny"},
                    {"id": "reject_once", "label": "Reject"},
                    {"id": "deny_always", "label": "Deny always"},
                    {"id": "reject_always", "label": "Reject always"},
                    {"id": "deny_session", "label": "Deny session"},
                    {"id": "custom", "label": "Custom", "kind": "reject_always"},
                    {"id": "custom-allow", "label": "Custom", "kind": "allow_session"}
                ]
            }),
            &json!({}),
            larkline_i18n::Localizer::default(),
        );
        let kinds: Vec<PermissionOptionKind> = parsed.iter().map(|option| option.kind).collect();
        assert_eq!(
            kinds,
            vec![
                PermissionOptionKind::AllowOnce,
                PermissionOptionKind::AllowAlways,
                PermissionOptionKind::AllowAlways,
                PermissionOptionKind::RejectOnce,
                PermissionOptionKind::RejectOnce,
                PermissionOptionKind::RejectAlways,
                PermissionOptionKind::RejectAlways,
                PermissionOptionKind::RejectAlways,
                PermissionOptionKind::RejectAlways,
                PermissionOptionKind::AllowAlways,
            ]
        );
    }

    #[test]
    fn omp_provider_option_responses_preserve_allow_and_deny_semantics() {
        let options = vec![
            PermissionOption {
                id: "allow_once".into(),
                label: "Allow".into(),
                kind: PermissionOptionKind::AllowOnce,
                provider_option_id: Some("allow_once".into()),
                description: None,
            },
            PermissionOption {
                id: "allow_always".into(),
                label: "Always".into(),
                kind: PermissionOptionKind::AllowAlways,
                provider_option_id: Some("allow_always".into()),
                description: None,
            },
            PermissionOption {
                id: "deny_once".into(),
                label: "Deny".into(),
                kind: PermissionOptionKind::RejectOnce,
                provider_option_id: Some("deny_once".into()),
                description: None,
            },
            PermissionOption {
                id: "reject_always".into(),
                label: "Never".into(),
                kind: PermissionOptionKind::RejectAlways,
                provider_option_id: Some("reject_always".into()),
                description: None,
            },
        ];

        let (allows, option_id) = resolve_omp_permission_response(
            &PermissionDecision::ProviderOption {
                option_id: "allow_always".into(),
            },
            None,
            &options,
        );
        assert!(allows);
        assert_eq!(option_id.as_deref(), Some("allow_always"));

        let (allows, option_id) = resolve_omp_permission_response(
            &PermissionDecision::ProviderOption {
                option_id: "reject_always".into(),
            },
            None,
            &options,
        );
        assert!(!allows);
        assert_eq!(option_id.as_deref(), Some("reject_always"));

        let (allows, option_id) = resolve_omp_permission_response(
            &PermissionDecision::ProviderOption {
                option_id: "deny_session".into(),
            },
            None,
            &options,
        );
        assert!(!allows);
        assert_eq!(option_id.as_deref(), Some("deny_session"));

        let (allows, option_id) =
            resolve_omp_permission_response(&PermissionDecision::DenyOnce, None, &options);
        assert!(!allows);
        assert_eq!(option_id.as_deref(), Some("deny_once"));

        let (allows, option_id) =
            resolve_omp_permission_response(&PermissionDecision::AllowOnce, None, &options);
        assert!(allows);
        assert_eq!(option_id.as_deref(), Some("allow_once"));

        let frame = omp_permission_response_frame(&json!(7), false, Some("reject_always"));
        assert_eq!(frame["result"]["allow"], json!(false));
        assert_eq!(frame["result"]["decision"], json!("deny"));
        assert_eq!(frame["result"]["option_id"], json!("reject_always"));
        let decline = omp_question_decline_frame(&json!(9));
        assert_eq!(decline["result"]["answers"], json!({}));
    }

    #[test]
    fn omp_driver_constructs_and_reports_descriptor() {
        let driver = OmpNativeDriver::new(
            OmpNativeConfig::default()
                .with_binary("/opt/omp")
                .with_args(["--jsonl", "--trace"]),
        );
        assert_eq!(driver.config().binary, PathBuf::from("/opt/omp"));
        // A stopped driver still answers static queries without spawning.
        assert!(context().has_turn());
    }
}
