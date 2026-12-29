//! Claude Code adapter: argv construction and unified `stream-json`
//! translation.
//!
//! The prompt is *never* passed through argv. On Windows `claude` resolves to
//! a `claude.cmd` shim, and `cmd.exe` would interpret `<bridge_context>` in
//! the prompt as redirection. The prompt goes on stdin; the appended system
//! prompt goes through a temp file.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use serde_json::{Map, Value};

use larkline_kernel::domain::agent_event::{
    AgentEvent, ContentBlock, ToolInfo, ToolResult, UsageInfo,
};
use larkline_kernel::domain::interaction::{
    PermissionKind, PermissionOption, PermissionRequest, QuestionOption, QuestionRequest,
    UserQuestion,
};
use larkline_kernel::domain::{InteractionId, PermissionOptionKind};

use crate::event_context::EventContext;

pub const CLAUDE_DEFAULT_PERMISSION_MODE: &str = "bypassPermissions";
pub const CLAUDE_NATIVE_PROTOCOL: &str = "claude";

#[derive(Debug, Clone, Default)]
pub struct ClaudeArgsInput<'a> {
    pub permission_mode: Option<&'a str>,
    pub system_prompt_file: Option<&'a Path>,
    pub session_id: Option<&'a str>,
    pub model: Option<&'a str>,
    /// Reasoning effort level (`low`, `medium`, `high`, `xhigh`, `max` on
    /// current Claude Code). Omitted when `None` so the CLI keeps its default.
    pub effort: Option<&'a str>,
    /// Feed the prompt as a `stream-json` user frame and keep stdin open for
    /// control responses. Required by the permission-prompt control protocol.
    pub stream_json_input: bool,
    /// Ask the CLI to route permission prompts to this process over stdio
    /// (`--permission-prompt-tool stdio`).
    pub permission_prompt_tool: bool,
}

/// Encode a prompt as the `stream-json` user frame the CLI expects when
/// `--input-format stream-json` is active.
pub fn user_message_json(prompt: &str) -> String {
    serde_json::json!({
        "type": "user",
        "message": {
            "role": "user",
            "content": [{ "type": "text", "text": prompt }]
        },
        "parent_tool_use_id": null,
        "session_id": ""
    })
    .to_string()
}

pub fn build_claude_args(input: &ClaudeArgsInput<'_>) -> Vec<String> {
    let mut args: Vec<String> = vec![
        "-p".into(),
        "--output-format".into(),
        "stream-json".into(),
        "--verbose".into(),
        "--include-partial-messages".into(),
        "--permission-mode".into(),
        input
            .permission_mode
            .unwrap_or(CLAUDE_DEFAULT_PERMISSION_MODE)
            .into(),
    ];
    if input.stream_json_input {
        args.push("--input-format".into());
        args.push("stream-json".into());
    }
    if input.permission_prompt_tool {
        args.push("--permission-prompt-tool".into());
        args.push("stdio".into());
    }
    if let Some(path) = input.system_prompt_file {
        args.push("--append-system-prompt-file".into());
        args.push(path.to_string_lossy().into_owned());
    }
    if let Some(session_id) = input.session_id {
        args.push("--resume".into());
        args.push(session_id.into());
    }
    if let Some(model) = input.model {
        args.push("--model".into());
        args.push(model.into());
    }
    if let Some(effort) = input.effort {
        args.push("--effort".into());
        args.push(effort.into());
    }
    args
}

/// Provider-private data retained for answering a Claude control request.
#[derive(Debug, Clone, PartialEq)]
pub struct PendingClaudePermission {
    pub input: Value,
    pub suggestions: Vec<Value>,
}

/// Stateful translator for `--output-format stream-json` into unified
/// [`AgentEvent`]s.
///
/// With `--include-partial-messages`, thinking arrives twice: as
/// `content_block_delta/thinking_delta` chunks and again inside the completed
/// `assistant` message. The deltas are streamed; the duplicates are skipped
/// by message id.
#[derive(Debug, Default)]
pub struct ClaudeStreamTranslator {
    current_message_id: Option<String>,
    partial_thinking_messages: HashSet<String>,
    partial_text_messages: HashSet<String>,
    native_session_id: Option<String>,
    pending_permissions: HashMap<String, PendingClaudePermission>,
    pending_questions: HashMap<String, Value>,
}

impl ClaudeStreamTranslator {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn native_session_id(&self) -> Option<&str> {
        self.native_session_id.as_deref()
    }

    pub fn take_pending_permission(&mut self, request_id: &str) -> Option<PendingClaudePermission> {
        self.pending_permissions.remove(request_id)
    }

    pub fn take_pending_question(&mut self, request_id: &str) -> Option<Value> {
        self.pending_questions.remove(request_id)
    }

    pub fn translate(&mut self, raw: &Value, context: &EventContext) -> Vec<AgentEvent> {
        let mut out = Vec::new();
        let Some(obj) = raw.as_object() else {
            return out;
        };
        match string_field(obj, "type").as_deref() {
            Some("stream_event") => {
                if let Some(event) = obj.get("event") {
                    self.translate_stream_event(event, &mut out);
                }
            }
            Some("system") if string_field(obj, "subtype").as_deref() == Some("init") => {
                if let Some(session_id) = string_field(obj, "session_id") {
                    self.native_session_id = Some(session_id);
                }
                out.push(AgentEvent::Native);
            }
            Some("control_request") => self.translate_control_request(obj, context, &mut out),
            Some("control_cancel_request") => {
                if let Some(request_id) = string_field(obj, "request_id") {
                    self.pending_permissions.remove(&request_id);
                    self.pending_questions.remove(&request_id);
                    out.push(AgentEvent::Native);
                }
            }
            Some("assistant") => self.translate_assistant(obj, &mut out),
            Some("user") => self.translate_user(obj, &mut out),
            Some("result") => {
                if let Some(usage) = obj.get("usage").and_then(Value::as_object) {
                    out.push(AgentEvent::UsageUpdated {
                        usage: UsageInfo {
                            input_tokens: number_field(usage, "input_tokens"),
                            output_tokens: number_field(usage, "output_tokens"),
                            cached_input_tokens: number_field(usage, "cache_read_input_tokens"),
                            reasoning_output_tokens: None,
                            cost_usd: obj.get("total_cost_usd").and_then(Value::as_f64),
                        },
                    });
                }
                if obj.get("is_error").and_then(Value::as_bool) == Some(true) {
                    let message = string_field(obj, "result")
                        .or_else(|| string_field(obj, "error"))
                        .unwrap_or_else(|| "claude reported an error result".to_string());
                    out.push(AgentEvent::TurnFailed {
                        error: larkline_kernel::domain::AgentError::new(message),
                    });
                } else {
                    out.push(AgentEvent::TurnCompleted);
                }
            }
            _ => {}
        }
        out
    }

    fn translate_control_request(
        &mut self,
        obj: &Map<String, Value>,
        context: &EventContext,
        out: &mut Vec<AgentEvent>,
    ) {
        let Some(request_id) = string_field(obj, "request_id") else {
            return;
        };
        let Some(request) = obj.get("request").and_then(Value::as_object) else {
            return;
        };
        if string_field(request, "subtype").as_deref() != Some("can_use_tool") {
            return;
        }
        let Some(tool_name) = string_field(request, "tool_name") else {
            return;
        };
        let input = request.get("input").cloned().unwrap_or(Value::Null);
        let requires_user_interaction = request
            .get("requires_user_interaction")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if requires_user_interaction
            && tool_name == "AskUserQuestion"
            && let Some(questions) = parse_user_questions(&input)
        {
            self.pending_questions
                .insert(request_id.clone(), input.clone());
            let request = QuestionRequest {
                id: InteractionId::new(request_id),
                session_id: context.session_id.clone(),
                agent_session_id: context.agent_session_id.clone(),
                turn_id: context.turn_id.clone(),
                provider_id: context.provider_id.clone(),
                title: tool_name,
                questions,
                expires_at: None,
            };
            out.push(AgentEvent::QuestionRequested { request });
            return;
        }

        let locale = context.localizer();
        let suggestions = request
            .get("permission_suggestions")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        self.pending_permissions.insert(
            request_id.clone(),
            PendingClaudePermission {
                input: input.clone(),
                suggestions: suggestions.clone(),
            },
        );
        let resource = input
            .get("file_path")
            .or_else(|| input.get("path"))
            .and_then(Value::as_str)
            .map(str::to_string);
        let command = input
            .get("command")
            .and_then(Value::as_str)
            .map(str::to_string);
        let mut options = vec![
            PermissionOption {
                id: "allow_once".into(),
                label: locale.t("agent.permission.allow_once", &[]),
                kind: PermissionOptionKind::AllowOnce,
                provider_option_id: Some("allow_once".into()),
                description: None,
            },
            PermissionOption {
                id: "deny_once".into(),
                label: locale.t("agent.permission.reject", &[]),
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
                    label: locale.t("agent.permission.allow_always", &[]),
                    kind: PermissionOptionKind::AllowAlways,
                    provider_option_id: Some("allow_always".into()),
                    description: None,
                },
            );
        }
        let request = PermissionRequest {
            id: InteractionId::new(request_id),
            session_id: context.session_id.clone(),
            agent_session_id: context.agent_session_id.clone(),
            turn_id: context.turn_id.clone(),
            provider_id: context.provider_id.clone(),
            kind: if command.is_some() {
                PermissionKind::Command
            } else {
                PermissionKind::Tool
            },
            title: string_field(request, "display_name").unwrap_or_else(|| tool_name.clone()),
            description: string_field(request, "description"),
            resource,
            command,
            options,
            expires_at: None,
        };
        out.push(AgentEvent::PermissionRequested { request });
    }

    fn translate_stream_event(&mut self, event: &Value, out: &mut Vec<AgentEvent>) {
        let Some(event) = event.as_object() else {
            return;
        };
        match string_field(event, "type").as_deref() {
            Some("message_start") => {
                self.current_message_id = event
                    .get("message")
                    .and_then(Value::as_object)
                    .and_then(|m| string_field(m, "id"));
            }
            Some("content_block_delta") => {
                let Some(delta) = event.get("delta").and_then(Value::as_object) else {
                    return;
                };
                match string_field(delta, "type").as_deref() {
                    Some("thinking_delta") => {
                        let Some(text) = string_field(delta, "thinking") else {
                            return;
                        };
                        if text.is_empty() {
                            return;
                        }
                        if let Some(message_id) = &self.current_message_id {
                            self.partial_thinking_messages.insert(message_id.clone());
                        }
                        out.push(AgentEvent::ThinkingDelta {
                            message_id: self.current_message_id.clone(),
                            text,
                        });
                    }
                    Some("text_delta") => {
                        let Some(text) = string_field(delta, "text") else {
                            return;
                        };
                        if text.is_empty() {
                            return;
                        }
                        if let Some(message_id) = &self.current_message_id {
                            self.partial_text_messages.insert(message_id.clone());
                        }
                        out.push(AgentEvent::TextDelta {
                            message_id: self.current_message_id.clone(),
                            text,
                        });
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }

    fn translate_assistant(&mut self, obj: &Map<String, Value>, out: &mut Vec<AgentEvent>) {
        let Some(message) = obj.get("message").and_then(Value::as_object) else {
            return;
        };
        let Some(content) = message.get("content").and_then(Value::as_array) else {
            return;
        };
        let message_id = string_field(message, "id");
        for block in content {
            let Some(block) = block.as_object() else {
                continue;
            };
            match string_field(block, "type").as_deref() {
                Some("text") => {
                    if message_id
                        .as_ref()
                        .map(|id| self.partial_text_messages.contains(id))
                        .unwrap_or(false)
                    {
                        continue;
                    }
                    if let Some(text) = string_field(block, "text")
                        && !text.is_empty()
                    {
                        out.push(AgentEvent::TextDelta {
                            message_id: message_id.clone(),
                            text,
                        });
                    }
                }
                Some("thinking") => {
                    let Some(text) = string_field(block, "thinking") else {
                        continue;
                    };
                    if text.is_empty() {
                        continue;
                    }
                    if message_id
                        .as_ref()
                        .map(|id| self.partial_thinking_messages.contains(id))
                        .unwrap_or(false)
                    {
                        continue;
                    }
                    out.push(AgentEvent::ThinkingDelta {
                        message_id: message_id.clone(),
                        text,
                    });
                }
                Some("tool_use") => {
                    if let (Some(id), Some(name)) =
                        (string_field(block, "id"), string_field(block, "name"))
                    {
                        out.push(AgentEvent::ToolStarted {
                            tool: ToolInfo {
                                tool_call_id: id,
                                name,
                                title: None,
                                kind: None,
                                input: block.get("input").cloned().unwrap_or(Value::Null),
                                locations: Vec::new(),
                            },
                        });
                    }
                }
                _ => {}
            }
        }
    }

    fn translate_user(&mut self, obj: &Map<String, Value>, out: &mut Vec<AgentEvent>) {
        let Some(message) = obj.get("message").and_then(Value::as_object) else {
            return;
        };
        let Some(content) = message.get("content").and_then(Value::as_array) else {
            return;
        };
        for block in content {
            let Some(block) = block.as_object() else {
                continue;
            };
            if string_field(block, "type").as_deref() != Some("tool_result") {
                continue;
            }
            let Some(id) = string_field(block, "tool_use_id") else {
                continue;
            };
            let output = match block.get("content") {
                Some(Value::String(text)) => text.clone(),
                Some(other) => serde_json::to_string(other).unwrap_or_default(),
                None => String::new(),
            };
            out.push(AgentEvent::ToolCompleted {
                tool_call_id: id,
                result: ToolResult {
                    content: vec![ContentBlock::text(output)],
                    is_error: block.get("is_error").and_then(Value::as_bool) == Some(true),
                },
            });
        }
    }
}

/// Parse Claude's `AskUserQuestion` input into the unified question model.
fn parse_user_questions(input: &Value) -> Option<Vec<UserQuestion>> {
    let questions = input.get("questions")?.as_array()?;
    let mut parsed = Vec::with_capacity(questions.len());
    for question in questions {
        let object = question.as_object()?;
        let text = string_field(object, "question")?;
        let options = object
            .get("options")
            .and_then(Value::as_array)
            .map(|options| {
                options
                    .iter()
                    .filter_map(|option| {
                        let option = option.as_object()?;
                        let description =
                            string_field(option, "description").filter(|value| !value.is_empty());
                        Some(QuestionOption {
                            label: string_field(option, "label")?,
                            description,
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        parsed.push(UserQuestion {
            id: text.clone(),
            header: string_field(object, "header").filter(|value| !value.is_empty()),
            question: text,
            options,
            multi_select: object
                .get("multiSelect")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            is_other: object
                .get("isOther")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            is_secret: object
                .get("isSecret")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        });
    }
    (!parsed.is_empty()).then_some(parsed)
}

pub(crate) fn string_field(obj: &Map<String, Value>, key: &str) -> Option<String> {
    obj.get(key).and_then(Value::as_str).map(str::to_string)
}

pub(crate) fn number_field(obj: &Map<String, Value>, key: &str) -> Option<u64> {
    obj.get(key).and_then(Value::as_u64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use larkline_kernel::domain::agent_event::AgentEvent;
    use serde_json::json;

    fn context() -> EventContext {
        EventContext::new("s1", "a1", "t1", "claude")
    }

    #[test]
    fn args_preserve_permission_mode_model_effort_and_resume() {
        let args = build_claude_args(&ClaudeArgsInput {
            permission_mode: Some("acceptEdits"),
            system_prompt_file: Some(Path::new("/tmp/sys.md")),
            session_id: Some("sess-1"),
            model: Some("claude-sonnet-5"),
            effort: Some("high"),
            stream_json_input: true,
            permission_prompt_tool: true,
        });
        assert!(
            args.windows(2)
                .any(|w| w == ["--permission-mode", "acceptEdits"])
        );
        assert!(args.windows(2).any(|w| w == ["--resume", "sess-1"]));
        assert!(args.windows(2).any(|w| w == ["--model", "claude-sonnet-5"]));
        assert!(args.windows(2).any(|w| w == ["--effort", "high"]));
        assert!(
            args.windows(2)
                .any(|w| w == ["--input-format", "stream-json"])
        );
        assert!(
            args.windows(2)
                .any(|w| w == ["--permission-prompt-tool", "stdio"])
        );
        assert!(
            args.windows(2)
                .any(|w| w == ["--append-system-prompt-file", "/tmp/sys.md"])
        );
    }

    #[test]
    fn translates_stream_json_to_unified_events_and_learns_session() {
        let mut translator = ClaudeStreamTranslator::new();
        let init = translator.translate(
            &json!({
                "type": "system",
                "subtype": "init",
                "session_id": "native-1",
                "cwd": "/work",
                "model": "claude-sonnet-5"
            }),
            &context(),
        );
        assert_eq!(init, vec![AgentEvent::Native]);
        assert_eq!(translator.native_session_id(), Some("native-1"));

        let events = translator.translate(
            &json!({
                "type": "assistant",
                "message": {
                    "id": "m1",
                    "content": [
                        { "type": "thinking", "thinking": "plan" },
                        { "type": "text", "text": "hello" },
                        { "type": "tool_use", "id": "tool-1", "name": "Bash", "input": { "command": "ls" } }
                    ]
                }
            }),
            &context(),
        );
        assert!(events.iter().any(|e| matches!(e,
            AgentEvent::ThinkingDelta { text, message_id } if text == "plan" && message_id.as_deref() == Some("m1")
        )));
        assert!(events.iter().any(|e| matches!(e,
            AgentEvent::TextDelta { text, message_id } if text == "hello" && message_id.as_deref() == Some("m1")
        )));
        assert!(events.iter().any(|e| matches!(e,
            AgentEvent::ToolStarted { tool } if tool.tool_call_id == "tool-1" && tool.name == "Bash"
        )));

        let result = translator.translate(
            &json!({
                "type": "result",
                "session_id": "native-1",
                "usage": { "input_tokens": 3, "output_tokens": 4, "cache_read_input_tokens": 2 }
            }),
            &context(),
        );
        assert!(result.iter().any(|e| matches!(e,
            AgentEvent::UsageUpdated { usage }
                if usage.input_tokens == Some(3)
                    && usage.output_tokens == Some(4)
                    && usage.cached_input_tokens == Some(2)
        )));
        assert!(result.contains(&AgentEvent::TurnCompleted));
    }

    #[test]
    fn streams_partial_text_without_duplicating_completed_message() {
        let mut translator = ClaudeStreamTranslator::new();
        let events = translator.translate(
            &json!({
                "type": "stream_event",
                "event": {
                    "type": "message_start",
                    "message": { "id": "m-stream" }
                }
            }),
            &context(),
        );
        assert!(events.is_empty());

        let thinking = translator.translate(
            &json!({
                "type": "stream_event",
                "event": {
                    "type": "content_block_delta",
                    "index": 0,
                    "delta": { "type": "thinking_delta", "thinking": "plan" }
                }
            }),
            &context(),
        );
        assert!(matches!(
            thinking.as_slice(),
            [AgentEvent::ThinkingDelta { text, message_id }]
                if text == "plan" && message_id.as_deref() == Some("m-stream")
        ));

        let first = translator.translate(
            &json!({
                "type": "stream_event",
                "event": {
                    "type": "content_block_delta",
                    "index": 1,
                    "delta": { "type": "text_delta", "text": "hel" }
                }
            }),
            &context(),
        );
        let second = translator.translate(
            &json!({
                "type": "stream_event",
                "event": {
                    "type": "content_block_delta",
                    "index": 1,
                    "delta": { "type": "text_delta", "text": "lo" }
                }
            }),
            &context(),
        );
        assert!(matches!(
            first.as_slice(),
            [AgentEvent::TextDelta { text, message_id }]
                if text == "hel" && message_id.as_deref() == Some("m-stream")
        ));
        assert!(matches!(
            second.as_slice(),
            [AgentEvent::TextDelta { text, message_id }]
                if text == "lo" && message_id.as_deref() == Some("m-stream")
        ));

        let completed = translator.translate(
            &json!({
                "type": "assistant",
                "message": {
                    "id": "m-stream",
                    "content": [
                        { "type": "thinking", "thinking": "plan" },
                        { "type": "text", "text": "hello" }
                    ]
                }
            }),
            &context(),
        );
        assert!(completed.is_empty(), "{completed:?}");
    }

    #[test]
    fn control_request_translates_permissions_and_questions_with_context() {
        let mut translator = ClaudeStreamTranslator::new();
        let permission = translator.translate(
            &json!({
                "type": "control_request",
                "request_id": "req-1",
                "request": {
                    "subtype": "can_use_tool",
                    "tool_name": "Bash",
                    "display_name": "Run command",
                    "input": { "command": "ls" },
                    "permission_suggestions": [{ "type": "setMode", "mode": "acceptEdits" }]
                }
            }),
            &context(),
        );
        let request = permission
            .iter()
            .find_map(|event| match event {
                AgentEvent::PermissionRequested { request } => Some(request),
                _ => None,
            })
            .expect("permission request");
        assert_eq!(request.id.as_str(), "req-1");
        assert_eq!(request.kind, PermissionKind::Command);
        assert_eq!(request.command.as_deref(), Some("ls"));
        assert_eq!(request.session_id.as_str(), "s1");
        assert_eq!(request.agent_session_id.as_str(), "a1");
        assert_eq!(request.turn_id.as_str(), "t1");
        assert!(
            request
                .options
                .iter()
                .any(|option| option.kind == PermissionOptionKind::AllowAlways)
        );
        let pending = translator
            .take_pending_permission("req-1")
            .expect("pending permission payload");
        assert_eq!(pending.suggestions.len(), 1);

        let question = translator.translate(
            &json!({
                "type": "control_request",
                "request_id": "req-2",
                "request": {
                    "subtype": "can_use_tool",
                    "tool_name": "AskUserQuestion",
                    "requires_user_interaction": true,
                    "input": {
                        "questions": [{
                            "question": "Pick one",
                            "header": "Choice",
                            "options": [{ "label": "A", "description": "first" }],
                            "multiSelect": false
                        }]
                    }
                }
            }),
            &context(),
        );
        let request = question
            .iter()
            .find_map(|event| match event {
                AgentEvent::QuestionRequested { request } => Some(request),
                _ => None,
            })
            .expect("question request");
        assert_eq!(request.id.as_str(), "req-2");
        assert_eq!(request.questions[0].id, "Pick one");
        assert_eq!(request.questions[0].options[0].label, "A");
        assert!(translator.take_pending_question("req-2").is_some());
    }
}
