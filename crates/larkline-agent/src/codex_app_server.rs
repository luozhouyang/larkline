//! `codex app-server` JSON-RPC protocol.
//!
//! `codex exec` has no inbound channel for approvals, so the bridge uses the
//! app-server transport whenever Codex runs under a sandbox that can ask for
//! approval (read-only / workspace-write). The server speaks newline-delimited
//! JSON-RPC without a `jsonrpc` field: requests carry `id` + `method`, responses
//! carry `id` + `result`/`error`, and notifications carry `method` only.
//!
//! This module is deliberately runtime-free: it builds frames and translates
//! notifications/approval requests directly into unified [`AgentEvent`]s.

use std::collections::{HashMap, HashSet};

use serde_json::{Value, json};

use crate::event_context::truncate_chars;
use larkline_kernel::domain::agent_event::{AgentEvent, ContentBlock, ToolInfo, ToolResult};
use larkline_kernel::domain::interaction::{
    PermissionKind, PermissionOption, PermissionRequest, QuestionOption, QuestionRequest,
    UserQuestion,
};
use larkline_kernel::domain::permission::SandboxMode;
use larkline_kernel::domain::{AgentError, InteractionId, PermissionOptionKind};

use crate::event_context::EventContext;
use larkline_i18n::Localizer;

/// Client name/version reported by `initialize`.
pub const CLIENT_NAME: &str = "larkline";
pub const CLIENT_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Approval policy for threads the bridge drives: Codex asks only when it
/// needs to leave its sandbox or perform a sensitive action.
pub const APPROVAL_POLICY: &str = "on-request";

/// Everything needed to start or resume a Codex thread.
#[derive(Debug, Clone)]
pub struct CodexThreadConfig {
    pub cwd: String,
    pub sandbox: SandboxMode,
    pub model: Option<String>,
    /// Reasoning effort sent as the `model_reasoning_effort` config override.
    pub effort: Option<String>,
    /// Bridge instructions; sent as `developerInstructions` so Codex keeps its
    /// own base instructions.
    pub developer_instructions: Option<String>,
}

pub fn initialize_request(id: u64) -> Value {
    json!({
        "id": id,
        "method": "initialize",
        "params": {
            "clientInfo": { "name": CLIENT_NAME, "version": CLIENT_VERSION },
            "capabilities": { "experimentalApi": true }
        }
    })
}

pub fn thread_start_request(id: u64, config: &CodexThreadConfig) -> Value {
    let mut params = json!({
        "cwd": config.cwd,
        "sandbox": config.sandbox.as_str(),
        "approvalPolicy": APPROVAL_POLICY,
        "ephemeral": false,
        "config": { "shell_environment_policy": { "inherit": "all" } },
    });
    if let Some(model) = &config.model {
        params["model"] = json!(model);
    }
    if let Some(effort) = &config.effort {
        params["config"]["model_reasoning_effort"] = json!(effort);
    }
    if let Some(instructions) = &config.developer_instructions {
        params["developerInstructions"] = json!(instructions);
    }
    json!({ "id": id, "method": "thread/start", "params": params })
}

pub fn thread_resume_request(id: u64, thread_id: &str, config: &CodexThreadConfig) -> Value {
    let mut params = json!({
        "threadId": thread_id,
        "cwd": config.cwd,
        "sandbox": config.sandbox.as_str(),
        "approvalPolicy": APPROVAL_POLICY,
        "config": { "shell_environment_policy": { "inherit": "all" } },
    });
    if let Some(model) = &config.model {
        params["model"] = json!(model);
    }
    if let Some(effort) = &config.effort {
        params["config"]["model_reasoning_effort"] = json!(effort);
    }
    if let Some(instructions) = &config.developer_instructions {
        params["developerInstructions"] = json!(instructions);
    }
    json!({ "id": id, "method": "thread/resume", "params": params })
}

pub fn turn_start_request(id: u64, thread_id: &str, prompt: &str, images: &[String]) -> Value {
    let mut input = vec![json!({ "type": "text", "text": prompt })];
    for path in images {
        input.push(json!({ "type": "localImage", "path": path }));
    }
    json!({
        "id": id,
        "method": "turn/start",
        "params": { "threadId": thread_id, "input": input }
    })
}

pub fn turn_interrupt_request(id: u64, thread_id: &str, turn_id: &str) -> Value {
    json!({
        "id": id,
        "method": "turn/interrupt",
        "params": { "threadId": thread_id, "turnId": turn_id }
    })
}

/// Successful response to a server-initiated request.
pub fn success_response(id: &Value, result: Value) -> Value {
    json!({ "id": id, "result": result })
}

/// Error response to a server request the bridge does not implement.
pub fn error_response(id: &Value, code: i64, message: &str) -> Value {
    json!({
        "id": id,
        "error": { "code": code, "message": message }
    })
}

/// Approval response for command/file requests.
pub fn approval_response(id: &Value, allow: bool) -> Value {
    success_response(
        id,
        json!({ "decision": if allow { "accept" } else { "decline" } }),
    )
}

/// Session-scoped approval response for command/file requests.
pub fn approval_response_for_session(id: &Value, allow: bool) -> Value {
    success_response(
        id,
        json!({ "decision": if allow { "acceptForSession" } else { "decline" } }),
    )
}

/// Response to `item/permissions/requestApproval`.
pub fn permissions_response(id: &Value, allow: bool, requested: &Value) -> Value {
    permissions_response_with_scope(id, allow, requested, "turn")
}

/// Session-scoped permission grant for `item/permissions/requestApproval`.
pub fn permissions_response_for_session(id: &Value, allow: bool, requested: &Value) -> Value {
    permissions_response_with_scope(id, allow, requested, "session")
}

fn permissions_response_with_scope(
    id: &Value,
    allow: bool,
    requested: &Value,
    scope: &str,
) -> Value {
    let permissions = if allow { requested.clone() } else { json!({}) };
    success_response(id, json!({ "permissions": permissions, "scope": scope }))
}

/// Translate one server notification or request directly into unified events.
#[derive(Debug, Default)]
pub struct CodexAppServerTranslator {
    context: EventContext,
    thread_id: Option<String>,
    turn_id: Option<String>,
    finished: bool,
    started_items: HashSet<String>,
    completed_items: HashSet<String>,
    reasoning_items_with_deltas: HashSet<String>,
    /// `changes` of file-change items, keyed by item id. The approval request
    /// only carries the item id; keeping the item lets the card show the files
    /// the user is approving.
    file_changes: HashMap<String, Value>,
    /// Text of the last completed `agentMessage`. Codex may emit commentary
    /// messages before tools; only the last one before `turn/completed` is the
    /// final answer.
    last_agent_message: Option<String>,
    agent_message_delta_items: HashSet<String>,
}

impl CodexAppServerTranslator {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_context(mut self, context: EventContext) -> Self {
        self.context = context;
        self
    }

    pub fn set_context(&mut self, context: EventContext) {
        self.context = context;
    }

    pub fn set_thread_id(&mut self, thread_id: impl Into<String>) {
        self.thread_id = Some(thread_id.into());
    }

    pub fn thread_id(&self) -> Option<&str> {
        self.thread_id.as_deref()
    }

    pub fn turn_id(&self) -> Option<&str> {
        self.turn_id.as_deref()
    }

    pub fn is_finished(&self) -> bool {
        self.finished
    }

    pub fn translate_notification(&mut self, method: &str, params: &Value) -> Vec<AgentEvent> {
        let locale = self.context.localizer();
        if self.thread_id.is_none()
            && let Some(thread_id) = params.get("threadId").and_then(Value::as_str)
        {
            self.thread_id = Some(thread_id.to_string());
        }
        match method {
            "thread/started" => {
                let thread = params.get("thread").unwrap_or(params);
                let id = thread.get("id").and_then(Value::as_str);
                if self.thread_id.is_none() {
                    self.thread_id = id.map(str::to_string);
                }
                Vec::new()
            }
            "turn/started" => {
                self.turn_id = params
                    .get("turn")
                    .and_then(|turn| turn.get("id"))
                    .and_then(Value::as_str)
                    .map(str::to_string);
                Vec::new()
            }
            "turn/completed" => {
                if self.finished {
                    return Vec::new();
                }
                self.finished = true;
                let turn = params.get("turn").unwrap_or(params);
                let status = turn
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or("failed");
                match status {
                    "completed" => {
                        let mut events = Vec::new();
                        if let Some(text) = self.last_agent_message.take()
                            && !text.is_empty()
                        {
                            events.push(AgentEvent::TextDelta {
                                message_id: None,
                                text,
                            });
                        }
                        events.push(AgentEvent::TurnCompleted);
                        events
                    }
                    "interrupted" => vec![AgentEvent::TurnCancelled],
                    _ => {
                        let message = turn
                            .get("error")
                            .and_then(|error| error.get("message"))
                            .and_then(Value::as_str)
                            .unwrap_or("codex turn failed");
                        vec![AgentEvent::TurnFailed {
                            error: AgentError::new(truncate_chars(message, 400)),
                        }]
                    }
                }
            }
            "error" => {
                let message = params
                    .get("error")
                    .and_then(|error| error.get("message"))
                    .and_then(Value::as_str)
                    .unwrap_or("Codex returned an error");
                let will_retry = params
                    .get("willRetry")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if will_retry {
                    vec![AgentEvent::Notice {
                        message: larkline_i18n::tr!(
                            locale,
                            "agent.codex.retry",
                            message = truncate_chars(message, 300)
                        ),
                    }]
                } else {
                    self.finished = true;
                    vec![AgentEvent::TurnFailed {
                        error: AgentError::new(truncate_chars(message, 400)),
                    }]
                }
            }
            "item/agentMessage/delta" => {
                let Some(delta) = params.get("delta").and_then(Value::as_str) else {
                    return Vec::new();
                };
                if delta.is_empty() {
                    return Vec::new();
                }
                if let Some(item_id) = params.get("itemId").and_then(Value::as_str) {
                    self.agent_message_delta_items.insert(item_id.to_string());
                }
                // The completed item is a fallback for providers that do not
                // stream deltas; once this item streams, never replay it at
                // turn/completed.
                self.last_agent_message = None;
                vec![AgentEvent::TextDelta {
                    message_id: params
                        .get("itemId")
                        .and_then(Value::as_str)
                        .map(str::to_string),
                    text: delta.to_string(),
                }]
            }
            "item/reasoning/summaryTextDelta" | "item/reasoning/textDelta" => {
                let Some(delta) = params.get("delta").and_then(Value::as_str) else {
                    return Vec::new();
                };
                if delta.is_empty() {
                    return Vec::new();
                }
                if let Some(item_id) = params.get("itemId").and_then(Value::as_str) {
                    self.reasoning_items_with_deltas.insert(item_id.to_string());
                }
                vec![AgentEvent::ThinkingDelta {
                    message_id: params
                        .get("itemId")
                        .and_then(Value::as_str)
                        .map(str::to_string),
                    text: delta.to_string(),
                }]
            }
            "item/started" => self.translate_item(params, false),
            "item/completed" => self.translate_item(params, true),
            _ => Vec::new(),
        }
    }

    fn translate_item(&mut self, params: &Value, completed: bool) -> Vec<AgentEvent> {
        let locale = self.context.localizer();
        let Some(item) = params.get("item") else {
            return Vec::new();
        };
        let id = item.get("id").and_then(Value::as_str).unwrap_or_default();
        let kind = item.get("type").and_then(Value::as_str).unwrap_or_default();
        match kind {
            "agentMessage" => {
                if completed {
                    let text = item.get("text").and_then(Value::as_str).unwrap_or_default();
                    if text.is_empty() || !self.completed_items.insert(id.to_string()) {
                        return Vec::new();
                    }
                    if self.agent_message_delta_items.contains(id) {
                        self.last_agent_message = None;
                    } else {
                        self.last_agent_message = Some(text.to_string());
                    }
                }
                Vec::new()
            }
            "reasoning" => {
                if completed {
                    if self.reasoning_items_with_deltas.contains(id) {
                        return Vec::new();
                    }
                    let text = join_strings(item.get("summary"))
                        .or_else(|| join_strings(item.get("content")))
                        .unwrap_or_default();
                    if text.is_empty() || !self.completed_items.insert(id.to_string()) {
                        Vec::new()
                    } else {
                        vec![AgentEvent::ThinkingDelta {
                            message_id: None,
                            text,
                        }]
                    }
                } else {
                    Vec::new()
                }
            }
            "commandExecution" => {
                if completed {
                    if !self.completed_items.insert(id.to_string()) {
                        return Vec::new();
                    }
                    let status = item
                        .get("status")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let output = item
                        .get("aggregatedOutput")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let output = if output.is_empty() {
                        item.get("exitCode")
                            .map(|code| format!("exit code: {code}"))
                            .unwrap_or_default()
                    } else {
                        output.to_string()
                    };
                    vec![AgentEvent::ToolCompleted {
                        tool_call_id: id.to_string(),
                        result: ToolResult {
                            content: vec![ContentBlock::text(output)],
                            is_error: status != "completed",
                        },
                    }]
                } else {
                    if !self.started_items.insert(id.to_string()) {
                        return Vec::new();
                    }
                    vec![AgentEvent::ToolStarted {
                        tool: ToolInfo {
                            tool_call_id: id.to_string(),
                            name: "Bash".to_string(),
                            title: None,
                            kind: Some("execute".into()),
                            input: json!({
                                "command": item.get("command").cloned().unwrap_or(Value::Null),
                                "cwd": item.get("cwd").cloned().unwrap_or(Value::Null),
                            }),
                            locations: Vec::new(),
                        },
                    }]
                }
            }
            "fileChange" => {
                if completed {
                    if !self.completed_items.insert(id.to_string()) {
                        return Vec::new();
                    }
                    let status = item
                        .get("status")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let files = item
                        .get("changes")
                        .and_then(Value::as_array)
                        .map(|changes| changes.len())
                        .unwrap_or(0);
                    let (output, is_error) = match status {
                        "completed" => (
                            larkline_i18n::tr!(
                                locale,
                                "agent.codex.file_change.completed",
                                files = files
                            ),
                            false,
                        ),
                        "declined" => (locale.t("agent.codex.file_change.declined", &[]), true),
                        _ => (
                            larkline_i18n::tr!(
                                locale,
                                "agent.codex.file_change.failed",
                                files = files
                            ),
                            true,
                        ),
                    };
                    vec![AgentEvent::ToolCompleted {
                        tool_call_id: id.to_string(),
                        result: ToolResult {
                            content: vec![ContentBlock::text(output)],
                            is_error,
                        },
                    }]
                } else {
                    if !self.started_items.insert(id.to_string()) {
                        return Vec::new();
                    }
                    let changes = item.get("changes").cloned().unwrap_or(Value::Null);
                    self.file_changes.insert(id.to_string(), changes.clone());
                    vec![AgentEvent::ToolStarted {
                        tool: ToolInfo {
                            tool_call_id: id.to_string(),
                            name: "apply_patch".to_string(),
                            title: None,
                            kind: Some("edit".into()),
                            input: changes,
                            locations: Vec::new(),
                        },
                    }]
                }
            }
            "mcpToolCall" => {
                let name = format!(
                    "{}:{}",
                    item.get("server").and_then(Value::as_str).unwrap_or("mcp"),
                    item.get("tool").and_then(Value::as_str).unwrap_or("tool")
                );
                if completed {
                    if !self.completed_items.insert(id.to_string()) {
                        return Vec::new();
                    }
                    let status = item
                        .get("status")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let output = item
                        .get("result")
                        .or_else(|| item.get("error"))
                        .map(|value| value.to_string())
                        .unwrap_or_default();
                    vec![AgentEvent::ToolCompleted {
                        tool_call_id: id.to_string(),
                        result: ToolResult {
                            content: vec![ContentBlock::text(truncate_chars(&output, 2_000))],
                            is_error: status != "completed",
                        },
                    }]
                } else {
                    if !self.started_items.insert(id.to_string()) {
                        return Vec::new();
                    }
                    vec![AgentEvent::ToolStarted {
                        tool: ToolInfo {
                            tool_call_id: id.to_string(),
                            name,
                            title: None,
                            kind: Some("mcp".into()),
                            input: item.get("arguments").cloned().unwrap_or(Value::Null),
                            locations: Vec::new(),
                        },
                    }]
                }
            }
            "webSearch" => {
                if completed {
                    if !self.completed_items.insert(id.to_string()) {
                        return Vec::new();
                    }
                    vec![AgentEvent::ToolCompleted {
                        tool_call_id: id.to_string(),
                        result: ToolResult::text(
                            locale.t("agent.codex.web_search.done", &[]),
                            false,
                        ),
                    }]
                } else {
                    if !self.started_items.insert(id.to_string()) {
                        return Vec::new();
                    }
                    vec![AgentEvent::ToolStarted {
                        tool: ToolInfo {
                            tool_call_id: id.to_string(),
                            name: "web_search".to_string(),
                            title: None,
                            kind: Some("fetch".into()),
                            input: json!({ "query": item.get("query").cloned().unwrap_or(Value::Null) }),
                            locations: Vec::new(),
                        },
                    }]
                }
            }
            _ => Vec::new(),
        }
    }

    /// Translate a server request into a unified permission/question event.
    pub fn translate_server_request(
        &mut self,
        id: &Value,
        method: &str,
        params: &Value,
    ) -> Option<AgentEvent> {
        let locale = self.context.localizer();
        let request_id = request_id_string(id);
        match method {
            "item/commandExecution/requestApproval" => {
                let command = params
                    .get("command")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                Some(AgentEvent::PermissionRequested {
                    request: PermissionRequest {
                        id: InteractionId::new(request_id),
                        session_id: self.context.session_id.clone(),
                        agent_session_id: self.context.agent_session_id.clone(),
                        turn_id: self.context.turn_id.clone(),
                        provider_id: self.context.provider_id.clone(),
                        kind: PermissionKind::Command,
                        title: "Bash".to_string(),
                        description: params
                            .get("reason")
                            .and_then(Value::as_str)
                            .map(str::to_string),
                        resource: params
                            .get("cwd")
                            .and_then(Value::as_str)
                            .map(str::to_string),
                        command,
                        options: standard_permission_options(locale),
                        expires_at: None,
                    },
                })
            }
            "item/fileChange/requestApproval" => {
                let item_id = params.get("itemId").cloned().unwrap_or(Value::Null);
                let changes = item_id
                    .as_str()
                    .and_then(|id| self.file_changes.get(id))
                    .cloned()
                    .unwrap_or(Value::Null);
                let resource = changes.as_array().and_then(|items| {
                    items.iter().find_map(|item| {
                        item.get("path")
                            .or_else(|| item.get("file_path"))
                            .and_then(Value::as_str)
                            .map(str::to_string)
                    })
                });
                Some(AgentEvent::PermissionRequested {
                    request: PermissionRequest {
                        id: InteractionId::new(request_id),
                        session_id: self.context.session_id.clone(),
                        agent_session_id: self.context.agent_session_id.clone(),
                        turn_id: self.context.turn_id.clone(),
                        provider_id: self.context.provider_id.clone(),
                        kind: PermissionKind::FileWrite,
                        title: "apply_patch".to_string(),
                        description: params
                            .get("reason")
                            .and_then(Value::as_str)
                            .map(str::to_string),
                        resource,
                        command: None,
                        options: standard_permission_options(locale),
                        expires_at: None,
                    },
                })
            }
            "item/permissions/requestApproval" => Some(AgentEvent::PermissionRequested {
                request: PermissionRequest {
                    id: InteractionId::new(request_id),
                    session_id: self.context.session_id.clone(),
                    agent_session_id: self.context.agent_session_id.clone(),
                    turn_id: self.context.turn_id.clone(),
                    provider_id: self.context.provider_id.clone(),
                    kind: PermissionKind::Tool,
                    title: "permissions".to_string(),
                    description: params
                        .get("reason")
                        .and_then(Value::as_str)
                        .map(str::to_string),
                    resource: params
                        .get("itemId")
                        .and_then(Value::as_str)
                        .map(str::to_string),
                    command: None,
                    options: standard_permission_options(locale),
                    expires_at: None,
                },
            }),
            "item/tool/requestUserInput" => {
                let questions = parse_request_user_input(params);
                if questions.is_empty() {
                    return None;
                }
                Some(AgentEvent::QuestionRequested {
                    request: QuestionRequest {
                        id: InteractionId::new(request_id),
                        session_id: self.context.session_id.clone(),
                        agent_session_id: self.context.agent_session_id.clone(),
                        turn_id: self.context.turn_id.clone(),
                        provider_id: self.context.provider_id.clone(),
                        title: "request_user_input".to_string(),
                        questions,
                        expires_at: None,
                    },
                })
            }
            _ => None,
        }
    }

    /// Event emitted when the process exits without `turn/completed`.
    pub fn finish(&mut self) -> Vec<AgentEvent> {
        if self.finished {
            return Vec::new();
        }
        self.finished = true;
        vec![AgentEvent::TurnCompleted]
    }
}

fn standard_permission_options(locale: Localizer) -> Vec<PermissionOption> {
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

fn parse_request_user_input(params: &Value) -> Vec<UserQuestion> {
    params
        .get("questions")
        .and_then(Value::as_array)
        .map(|questions| {
            questions
                .iter()
                .filter_map(|question| {
                    let question = question.as_object()?;
                    let id = question.get("id").and_then(Value::as_str)?;
                    let text = question.get("question").and_then(Value::as_str)?;
                    let options = question
                        .get("options")
                        .and_then(Value::as_array)
                        .map(|options| {
                            options
                                .iter()
                                .filter_map(|option| {
                                    let option = option.as_object()?;
                                    Some(QuestionOption {
                                        label: option
                                            .get("label")
                                            .and_then(Value::as_str)?
                                            .to_string(),
                                        description: option
                                            .get("description")
                                            .and_then(Value::as_str)
                                            .filter(|value| !value.is_empty())
                                            .map(str::to_string),
                                    })
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    Some(UserQuestion {
                        id: id.to_string(),
                        header: question
                            .get("header")
                            .and_then(Value::as_str)
                            .filter(|value| !value.is_empty())
                            .map(str::to_string),
                        question: text.to_string(),
                        options,
                        multi_select: false,
                        is_other: question
                            .get("isOther")
                            .and_then(Value::as_bool)
                            .unwrap_or(false),
                        is_secret: question
                            .get("isSecret")
                            .and_then(Value::as_bool)
                            .unwrap_or(false),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

fn join_strings(value: Option<&Value>) -> Option<String> {
    let values = value?.as_array()?;
    let joined = values
        .iter()
        .filter_map(Value::as_str)
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    (!joined.is_empty()).then_some(joined)
}

/// Request ids are strings or integers; the card stores one string and the
/// process keeps the original value for the response.
pub fn request_id_string(id: &Value) -> String {
    match id {
        Value::String(text) => text.clone(),
        Value::Number(number) => number.to_string(),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use larkline_kernel::domain::permission::SandboxMode;

    #[test]
    fn thread_and_turn_requests_use_the_protocol_shape() {
        let config = CodexThreadConfig {
            cwd: "/work".into(),
            sandbox: SandboxMode::WorkspaceWrite,
            model: Some("gpt-5".into()),
            effort: Some("high".into()),
            developer_instructions: Some("bridge".into()),
        };
        let start = thread_start_request(1, &config);
        assert_eq!(start["method"], "thread/start");
        assert_eq!(start["params"]["sandbox"], "workspace-write");
        assert_eq!(start["params"]["model"], "gpt-5");
        assert_eq!(start["params"]["config"]["model_reasoning_effort"], "high");
        assert_eq!(start["params"]["developerInstructions"], "bridge");

        let turn = turn_start_request(2, "thread-1", "hello", &["/tmp/a.png".into()]);
        assert_eq!(turn["method"], "turn/start");
        assert_eq!(turn["params"]["input"][0]["text"], "hello");
        assert_eq!(turn["params"]["input"][1]["path"], "/tmp/a.png");
    }

    #[test]
    fn notifications_and_requests_translate_to_unified_events() {
        let context = EventContext::new("s1", "a1", "t1", "codex");
        let mut translator = CodexAppServerTranslator::new().with_context(context);
        translator.set_thread_id("thread-1");
        assert_eq!(translator.thread_id(), Some("thread-1"));

        let started = translator.translate_notification(
            "item/started",
            &json!({
                "item": {
                    "id": "cmd-1",
                    "type": "commandExecution",
                    "command": "ls",
                    "cwd": "/work"
                }
            }),
        );
        assert!(matches!(
            started.as_slice(),
            [AgentEvent::ToolStarted { tool }]
                if tool.tool_call_id == "cmd-1" && tool.name == "Bash"
        ));

        let completed = translator.translate_notification(
            "item/completed",
            &json!({
                "item": {
                    "id": "cmd-1",
                    "type": "commandExecution",
                    "status": "completed",
                    "aggregatedOutput": "ok"
                }
            }),
        );
        assert!(matches!(
            completed.as_slice(),
            [AgentEvent::ToolCompleted { tool_call_id, result }]
                if tool_call_id == "cmd-1" && !result.is_error
        ));

        let deltas = translator.translate_notification(
            "item/agentMessage/delta",
            &json!({ "itemId": "msg-1", "delta": "answer" }),
        );
        assert!(matches!(
            deltas.as_slice(),
            [AgentEvent::TextDelta { text, .. }] if text == "answer"
        ));
        let completed_message = translator.translate_notification(
            "item/completed",
            &json!({ "item": { "id": "msg-1", "type": "agentMessage", "text": "answer" } }),
        );
        assert!(completed_message.is_empty());

        let permission = translator
            .translate_server_request(
                &json!(7),
                "item/commandExecution/requestApproval",
                &json!({ "command": "rm -rf x", "reason": "needs shell", "cwd": "/work" }),
            )
            .expect("permission");
        assert!(matches!(
            permission,
            AgentEvent::PermissionRequested { request }
                if request.id.as_str() == "7"
                    && request.kind == PermissionKind::Command
                    && request.command.as_deref() == Some("rm -rf x")
                    && request.session_id.as_str() == "s1"
        ));

        let question = translator
            .translate_server_request(
                &json!(8),
                "item/tool/requestUserInput",
                &json!({
                    "questions": [{
                        "id": "q1",
                        "question": "Pick",
                        "options": [{ "label": "A" }]
                    }]
                }),
            )
            .expect("question");
        assert!(matches!(
            question,
            AgentEvent::QuestionRequested { request }
                if request.id.as_str() == "8" && request.questions[0].id == "q1"
        ));

        let completed_turn = translator.translate_notification(
            "turn/completed",
            &json!({ "turn": { "status": "completed" } }),
        );
        assert_eq!(completed_turn, vec![AgentEvent::TurnCompleted]);
    }
}
