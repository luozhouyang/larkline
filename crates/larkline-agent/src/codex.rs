//! `codex exec --json` argument construction and unified event translation.
//!
//! Argument order is load-bearing: `exec` flags must precede `resume`/`-`, and
//! the prompt itself is always fed on stdin (`-`), never as argv, so no shell
//! metacharacters reach a shim.

use std::collections::HashSet;

use serde_json::{Map, Value};

use crate::event_context::truncate_chars;
use larkline_kernel::domain::AgentError;
use larkline_kernel::domain::agent_event::{
    AgentEvent, ContentBlock, ToolInfo, ToolResult, UsageInfo,
};
use larkline_kernel::domain::permission::SandboxMode;

#[derive(Debug, Clone, Default)]
pub struct CodexArgsInput {
    pub cwd: String,
    pub sandbox: SandboxMode,
    pub thread_id: Option<String>,
    pub images: Vec<String>,
    pub ignore_user_config: bool,
    /// `None` means "ignore rules" (the default); `Some(false)` keeps them.
    pub ignore_rules: Option<bool>,
    pub model: Option<String>,
    /// Reasoning effort forwarded as `-c model_reasoning_effort="..."`.
    /// Omitted when `None` so the CLI keeps its configured default.
    pub effort: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodexArgError {
    InvalidSandbox,
}

impl std::fmt::Display for CodexArgError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CodexArgError::InvalidSandbox => f.write_str("unsafe sandbox mode"),
        }
    }
}

impl std::error::Error for CodexArgError {}

pub fn build_codex_args(input: &CodexArgsInput) -> Result<Vec<String>, CodexArgError> {
    if SandboxMode::parse(input.sandbox.as_str()) != Some(input.sandbox) {
        return Err(CodexArgError::InvalidSandbox);
    }

    let mut global: Vec<String> = Vec::new();
    global.push("--sandbox".into());
    global.push(input.sandbox.as_str().into());
    if let Some(model) = &input.model {
        global.push("--model".into());
        global.push(model.clone());
    }
    if let Some(effort) = &input.effort {
        global.push("-c".into());
        global.push(format!("model_reasoning_effort=\"{effort}\""));
    }
    global.push("-c".into());
    global.push("approval_policy=\"never\"".into());
    global.push("-c".into());
    global.push("shell_environment_policy.inherit=\"all\"".into());
    if input.ignore_user_config {
        global.push("--ignore-user-config".into());
    }
    if input.ignore_rules != Some(false) {
        global.push("--ignore-rules".into());
    }
    global.push("--skip-git-repo-check".into());
    global.push("-C".into());
    global.push(input.cwd.clone());

    let mut image_flags: Vec<String> = Vec::new();
    for path in &input.images {
        image_flags.push("--image".into());
        image_flags.push(path.clone());
    }

    let mut args: Vec<String> = Vec::new();
    match &input.thread_id {
        Some(thread_id) => {
            args.push("exec".into());
            args.extend(global);
            args.push("resume".into());
            args.push("--json".into());
            args.extend(image_flags);
            args.push(thread_id.clone());
            args.push("-".into());
        }
        None => {
            args.push("exec".into());
            args.push("--json".into());
            args.extend(global);
            let had_images = !image_flags.is_empty();
            args.extend(image_flags);
            if had_images {
                args.push("--".into());
            }
            args.push("-".into());
        }
    }
    Ok(args)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodexFinishReason {
    Failed,
    Interrupted,
    Timeout,
}

/// Stateful translator for Codex's line-delimited JSON into unified events.
#[derive(Debug, Default)]
pub struct CodexJsonlTranslator {
    thread_id: Option<String>,
    terminal: bool,
    last_non_terminal_error: Option<String>,
    pending_agent_message: Option<String>,
    started_items: HashSet<String>,
    seen_reasoning: HashSet<String>,
    unknown_events: u32,
    anomalies: u32,
}

impl CodexJsonlTranslator {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn translate(&mut self, raw: &Value) -> Vec<AgentEvent> {
        if self.terminal {
            return Vec::new();
        }
        let Some(obj) = raw.as_object() else {
            self.anomalies += 1;
            return Vec::new();
        };
        let Some(event_type) = string_field(obj, "type") else {
            self.anomalies += 1;
            return Vec::new();
        };

        match event_type.as_str() {
            "thread.started" => self.translate_thread_started(obj),
            "turn.started" => Vec::new(),
            "item.started" => {
                let events = self.translate_item_started(obj);
                self.prepend_pending_text(events)
            }
            "item.completed" => self.translate_item_completed(obj),
            "agent_message" => self.translate_agent_message(obj),
            "turn.completed" => self.translate_turn_completed(obj),
            "turn.failed" => {
                let events = self.translate_terminal_error(obj, "codex turn failed");
                self.prepend_pending_text(events)
            }
            "error" => {
                self.translate_non_terminal_error(obj, "codex error");
                Vec::new()
            }
            other => {
                self.unknown_events += 1;
                tracing::warn!(event_type = other, "unknown codex event");
                Vec::new()
            }
        }
    }

    /// Close the stream when the child exits without a terminal event.
    pub fn finish(&mut self, reason: CodexFinishReason) -> Vec<AgentEvent> {
        if self.terminal {
            return Vec::new();
        }
        self.terminal = true;
        match reason {
            CodexFinishReason::Failed => {
                let detail = self
                    .last_non_terminal_error
                    .as_ref()
                    .map(|e| format!(": {e}"))
                    .unwrap_or_default();
                let message = truncate_chars(
                    &format!("codex stream ended before a terminal event{detail}"),
                    4096,
                );
                self.prepend_pending_text(vec![AgentEvent::TurnFailed {
                    error: AgentError::new(message),
                }])
            }
            CodexFinishReason::Interrupted | CodexFinishReason::Timeout => {
                self.prepend_pending_text(vec![AgentEvent::TurnCancelled])
            }
        }
    }

    pub fn fail(&mut self, message: &str) -> Vec<AgentEvent> {
        if self.terminal {
            return Vec::new();
        }
        self.terminal = true;
        self.prepend_pending_text(vec![AgentEvent::TurnFailed {
            error: AgentError::new(truncate_chars(message, 4096)),
        }])
    }

    pub fn thread_id(&self) -> Option<&str> {
        self.thread_id.as_deref()
    }

    pub fn unknown_events(&self) -> u32 {
        self.unknown_events
    }

    pub fn anomalies(&self) -> u32 {
        self.anomalies
    }

    pub fn terminal_emitted(&self) -> bool {
        self.terminal
    }

    fn translate_thread_started(&mut self, obj: &Map<String, Value>) -> Vec<AgentEvent> {
        let Some(thread_id) =
            string_field(obj, "thread_id").or_else(|| string_field(obj, "threadId"))
        else {
            self.anomalies += 1;
            return Vec::new();
        };
        self.thread_id = Some(thread_id);
        vec![AgentEvent::Native]
    }

    fn translate_item_started(&mut self, obj: &Map<String, Value>) -> Vec<AgentEvent> {
        let Some(item) = obj.get("item").and_then(Value::as_object) else {
            return Vec::new();
        };
        if string_field(item, "type").as_deref() != Some("command_execution") {
            return Vec::new();
        }
        let Some(id) = string_field(item, "id") else {
            self.anomalies += 1;
            return Vec::new();
        };
        self.started_items.insert(id.clone());
        vec![AgentEvent::ToolStarted {
            tool: ToolInfo {
                tool_call_id: id,
                name: "command_execution".into(),
                title: None,
                kind: Some("execute".into()),
                input: serde_json::json!({
                    "command": string_field(item, "command").unwrap_or_default()
                }),
                locations: Vec::new(),
            },
        }]
    }

    fn translate_item_completed(&mut self, obj: &Map<String, Value>) -> Vec<AgentEvent> {
        let Some(item) = obj.get("item").and_then(Value::as_object) else {
            return Vec::new();
        };
        match string_field(item, "type").as_deref() {
            Some("agent_message") => {
                let message = string_field(item, "text").or_else(|| string_field(item, "message"));
                match message {
                    Some(message) => self.queue_agent_message(message),
                    None => Vec::new(),
                }
            }
            Some("reasoning") | Some("reasoning_summary") => {
                let text = string_field(item, "text").or_else(|| string_field(item, "summary"));
                let Some(text) = text.filter(|t| !t.trim().is_empty()) else {
                    return Vec::new();
                };
                let id = string_field(item, "id");
                let text_key = format!("text:{text}");
                let id_text_key = format!("idtext:{text}");
                if let Some(id) = id {
                    if self.seen_reasoning.contains(&format!("id:{id}"))
                        || self.seen_reasoning.contains(&text_key)
                    {
                        return Vec::new();
                    }
                    self.seen_reasoning.insert(format!("id:{id}"));
                    self.seen_reasoning.insert(id_text_key);
                } else {
                    if self.seen_reasoning.contains(&text_key)
                        || self.seen_reasoning.contains(&id_text_key)
                    {
                        return Vec::new();
                    }
                    self.seen_reasoning.insert(text_key);
                }
                self.prepend_pending_text(vec![AgentEvent::ThinkingDelta {
                    message_id: None,
                    text,
                }])
            }
            Some("command_execution") => {
                let Some(id) = string_field(item, "id") else {
                    self.anomalies += 1;
                    return Vec::new();
                };
                if !self.started_items.remove(&id) {
                    self.anomalies += 1;
                }
                let exit_code = item.get("exit_code").and_then(Value::as_i64);
                let output = string_field(item, "output")
                    .or_else(|| string_field(item, "aggregated_output"))
                    .or_else(|| string_field(item, "stdout"))
                    .unwrap_or_default();
                self.prepend_pending_text(vec![AgentEvent::ToolCompleted {
                    tool_call_id: id,
                    result: ToolResult {
                        content: vec![ContentBlock::text(output)],
                        is_error: exit_code.map(|code| code != 0).unwrap_or(false),
                    },
                }])
            }
            _ => Vec::new(),
        }
    }

    fn translate_agent_message(&mut self, obj: &Map<String, Value>) -> Vec<AgentEvent> {
        let message = string_field(obj, "message").or_else(|| string_field(obj, "text"));
        match message {
            Some(message) => self.queue_agent_message(message),
            None => Vec::new(),
        }
    }

    fn translate_turn_completed(&mut self, obj: &Map<String, Value>) -> Vec<AgentEvent> {
        self.terminal = true;
        let mut events = Vec::new();
        if let Some(pending) = self.pending_agent_message.take() {
            events.push(AgentEvent::TextDelta {
                message_id: None,
                text: pending,
            });
        }
        if let Some(usage) = obj.get("usage").and_then(Value::as_object) {
            events.push(AgentEvent::UsageUpdated {
                usage: UsageInfo {
                    input_tokens: number_field(usage, "input_tokens")
                        .or_else(|| number_field(usage, "inputTokens")),
                    output_tokens: number_field(usage, "output_tokens")
                        .or_else(|| number_field(usage, "outputTokens")),
                    cached_input_tokens: number_field(usage, "cached_input_tokens")
                        .or_else(|| number_field(usage, "cachedInputTokens")),
                    reasoning_output_tokens: number_field(usage, "reasoning_output_tokens")
                        .or_else(|| number_field(usage, "reasoningOutputTokens")),
                    cost_usd: None,
                },
            });
        }
        events.push(AgentEvent::TurnCompleted);
        events
    }

    fn queue_agent_message(&mut self, message: String) -> Vec<AgentEvent> {
        if message.is_empty() {
            return Vec::new();
        }
        if self.pending_agent_message.as_deref() == Some(message.as_str()) {
            return Vec::new();
        }
        let mut events = Vec::new();
        if let Some(previous) = self.pending_agent_message.take() {
            events.push(AgentEvent::TextDelta {
                message_id: None,
                text: previous,
            });
        }
        self.pending_agent_message = Some(message);
        events
    }

    fn prepend_pending_text(&mut self, mut events: Vec<AgentEvent>) -> Vec<AgentEvent> {
        if events.is_empty() {
            return events;
        }
        let Some(pending) = self.pending_agent_message.take() else {
            return events;
        };
        let mut out = vec![AgentEvent::TextDelta {
            message_id: None,
            text: pending,
        }];
        out.append(&mut events);
        out
    }

    fn translate_terminal_error(
        &mut self,
        obj: &Map<String, Value>,
        fallback: &str,
    ) -> Vec<AgentEvent> {
        self.terminal = true;
        vec![AgentEvent::TurnFailed {
            error: AgentError::new(truncate_chars(&error_message(obj, fallback), 4096)),
        }]
    }

    fn translate_non_terminal_error(&mut self, obj: &Map<String, Value>, fallback: &str) {
        let message = error_message(obj, fallback);
        tracing::warn!(message = %truncate_chars(&message, 500), "codex error event");
        self.last_non_terminal_error = Some(message);
    }
}

fn string_field(obj: &Map<String, Value>, key: &str) -> Option<String> {
    obj.get(key).and_then(Value::as_str).map(str::to_string)
}

fn number_field(obj: &Map<String, Value>, key: &str) -> Option<u64> {
    obj.get(key).and_then(Value::as_u64)
}

fn error_message(obj: &Map<String, Value>, fallback: &str) -> String {
    let nested = obj.get("error").and_then(Value::as_object);
    string_field(obj, "message")
        .or_else(|| nested.and_then(|e| string_field(e, "message")))
        .or_else(|| obj.get("error").and_then(Value::as_str).map(str::to_string))
        .unwrap_or_else(|| fallback.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use larkline_kernel::domain::permission::AccessMode;
    use serde_json::json;

    fn permissions(access: AccessMode) -> larkline_kernel::domain::RunPermissions {
        larkline_kernel::domain::RunPermissions {
            default_access: access,
            max_access: access,
            claude_permission_mode: None,
        }
    }

    #[test]
    fn builds_exec_args_in_required_order() {
        let args = build_codex_args(&CodexArgsInput {
            cwd: "/work".into(),
            sandbox: permissions(AccessMode::Workspace).sandbox(),
            thread_id: None,
            images: vec!["/tmp/a.png".into()],
            ignore_user_config: false,
            ignore_rules: None,
            model: Some("gpt-5-codex".into()),
            effort: Some("high".into()),
        })
        .expect("args");
        assert_eq!(args.first().map(String::as_str), Some("exec"));
        assert_eq!(args.get(1).map(String::as_str), Some("--json"));
        assert!(
            args.windows(2)
                .any(|w| w == ["--sandbox", "workspace-write"])
        );
        assert!(args.windows(2).any(|w| w == ["--model", "gpt-5-codex"]));
        assert!(
            args.windows(2)
                .any(|w| w[0] == "-c" && w[1] == "model_reasoning_effort=\"high\"")
        );
        assert!(args.windows(2).any(|w| w == ["--image", "/tmp/a.png"]));
        assert_eq!(args.last().map(String::as_str), Some("-"));
    }

    #[test]
    fn translates_jsonl_to_unified_events_with_thread_id_and_dedup() {
        let mut translator = CodexJsonlTranslator::new();
        assert_eq!(
            translator.translate(&json!({
                "type": "thread.started",
                "thread_id": "thread-1"
            })),
            vec![AgentEvent::Native]
        );
        assert_eq!(translator.thread_id(), Some("thread-1"));

        let events = translator.translate(&json!({
            "type": "item.completed",
            "item": { "type": "reasoning", "id": "r1", "text": "thinking" }
        }));
        assert!(events.iter().any(|event| matches!(event,
            AgentEvent::ThinkingDelta { text, .. } if text == "thinking"
        )));

        assert!(
            translator
                .translate(&json!({
                    "type": "item.completed",
                    "item": { "type": "agent_message", "id": "m1", "text": "answer" }
                }))
                .is_empty()
        );
        let completed = translator.translate(&json!({
            "type": "turn.completed",
            "usage": { "input_tokens": 5, "output_tokens": 7 }
        }));
        assert!(completed.iter().any(|event| matches!(event,
            AgentEvent::TextDelta { text, .. } if text == "answer"
        )));
        assert!(completed.iter().any(|event| matches!(event,
            AgentEvent::UsageUpdated { usage }
                if usage.input_tokens == Some(5) && usage.output_tokens == Some(7)
        )));
        assert_eq!(completed.last(), Some(&AgentEvent::TurnCompleted));
    }

    #[test]
    fn terminal_failure_and_eof_finish_emit_unified_failures() {
        let mut translator = CodexJsonlTranslator::new();
        let failed = translator.translate(&json!({
            "type": "turn.failed",
            "error": { "message": "boom" }
        }));
        assert!(matches!(
            failed.as_slice(),
            [AgentEvent::TurnFailed { error }] if error.message == "boom"
        ));

        let mut eof = CodexJsonlTranslator::new();
        let events = eof.finish(CodexFinishReason::Failed);
        assert!(matches!(
            events.as_slice(),
            [AgentEvent::TurnFailed { error }] if error.message.contains("before a terminal event")
        ));
    }
}
