//! Chain-of-thought (COT) event model and run-stream folding (platform-agnostic).

use std::collections::HashMap;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::config::{CotMessagesMode, ProfileConfig, ReasoningDisplay};
use larkline_kernel::domain::agent_event::{AgentEvent, ContentBlock};

/// User-visible termination classification for a COT bubble.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CotTermination {
    Completed,
    Interrupted,
    TimedOut,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CotToolStatus {
    Running,
    Done,
    Error,
}

/// One live COT bubble: the ids `create` returned.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CotRef {
    /// Server id used by `update`/`complete`.
    pub cot_id: String,
    /// Message id of the rendered bubble.
    pub message_id: String,
}

impl CotRef {
    /// A bubble reference.
    pub fn new(cot_id: impl Into<String>, message_id: impl Into<String>) -> Self {
        Self {
            cot_id: cot_id.into(),
            message_id: message_id.into(),
        }
    }
}

/// Event types the COT bubble understands (TS string literals).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CotEventType {
    RunStarted,
    StepStarted,
    StepFinished,
    ReasoningStart,
    ReasoningMessageStart,
    ReasoningMessageContent,
    ReasoningMessageEnd,
    ReasoningEnd,
    ToolCallStart,
    ToolCallArgs,
    ToolCallEnd,
    ToolCallResult,
    TextMessageStart,
    TextMessageContent,
    TextMessageEnd,
    RunFinished,
    RunError,
}

impl CotEventType {
    /// The wire string (`event_type`).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::RunStarted => "RUN_STARTED",
            Self::StepStarted => "STEP_STARTED",
            Self::StepFinished => "STEP_FINISHED",
            Self::ReasoningStart => "REASONING_START",
            Self::ReasoningMessageStart => "REASONING_MESSAGE_START",
            Self::ReasoningMessageContent => "REASONING_MESSAGE_CONTENT",
            Self::ReasoningMessageEnd => "REASONING_MESSAGE_END",
            Self::ReasoningEnd => "REASONING_END",
            Self::ToolCallStart => "TOOL_CALL_START",
            Self::ToolCallArgs => "TOOL_CALL_ARGS",
            Self::ToolCallEnd => "TOOL_CALL_END",
            Self::ToolCallResult => "TOOL_CALL_RESULT",
            Self::TextMessageStart => "TEXT_MESSAGE_START",
            Self::TextMessageContent => "TEXT_MESSAGE_CONTENT",
            Self::TextMessageEnd => "TEXT_MESSAGE_END",
            Self::RunFinished => "RUN_FINISHED",
            Self::RunError => "RUN_ERROR",
        }
    }
}

/// One COT event as the endpoint expects it.
///
/// TypeScript sends `content` as `JSON.stringify(value)`; the JSON text is the
/// wire shape, so it is kept as a string here instead of a `Value`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CotEvent {
    pub event_type: String,
    pub content: String,
    /// Milliseconds since the Unix epoch (TS `Date.now()`).
    pub timestamp: i64,
}

impl CotEvent {
    /// Build an event with an explicit JSON content string.
    pub fn new(event_type: CotEventType, content: impl Into<String>, timestamp: i64) -> Self {
        Self {
            event_type: event_type.as_str().to_string(),
            content: content.into(),
            timestamp,
        }
    }

    /// Build an event whose content is `content` serialized as JSON.
    ///
    /// Serialization cannot fail for the JSON values the publisher builds; a
    /// failure falls back to `null` so a COT event never panics a run.
    pub fn json(event_type: CotEventType, content: impl Serialize, timestamp: i64) -> Self {
        Self::new(
            event_type,
            serde_json::to_string(&content).unwrap_or_else(|_| "null".to_string()),
            timestamp,
        )
    }

    /// Like [`CotEvent::json`] with `Date.now()` as the timestamp.
    pub fn now(event_type: CotEventType, content: impl Serialize) -> Self {
        Self::json(event_type, content, now_ms())
    }

    /// The parsed `content` object (for tests and the fake transport).
    pub fn content_value(&self) -> Value {
        serde_json::from_str(&self.content).unwrap_or(Value::Null)
    }
}

/// How a COT bubble is completed.
///
/// The endpoint takes a free-form `reason` query parameter; the TypeScript
/// bridge only produces these two values (`finish('done' | 'error')`), so
/// cancellation and interruption are reported as [`CotCompleteReason::Error`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CotCompleteReason {
    /// The run finished normally.
    Done,
    /// The run failed, was stopped, or timed out.
    Error,
}

impl CotCompleteReason {
    /// The `reason` query value.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Done => "done",
            Self::Error => "error",
        }
    }
}

/// `true` -> [`CotCompleteReason::Done`], `false` -> [`CotCompleteReason::Error`].
impl From<bool> for CotCompleteReason {
    /// `true` -> done, `false` -> error.
    fn from(done: bool) -> Self {
        if done { Self::Done } else { Self::Error }
    }
}

pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis().min(i64::MAX as u128) as i64)
        .unwrap_or(0)
}

/// Minimum spacing between two `update` calls (TS `COT_UPDATE_THROTTLE_MS`).
pub const COT_UPDATE_THROTTLE: Duration = Duration::from_millis(600);
/// Cap on one tool output in `detailed` mode (TS `COT_TOOL_OUTPUT_MAX`).
pub const COT_TOOL_OUTPUT_MAX_CHARS: usize = 1_200;
/// Cap on one text/reasoning delta (TS `COT_TEXT_MAX`).
pub const COT_TEXT_MAX_CHARS: usize = 4_000;
/// Bound for every COT HTTP call (TS `COT_REQUEST_TIMEOUT_MS`).
pub const COT_REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
/// Bound on waiting for the worker to flush + complete during [`CotPublisher::finish`].
pub const COT_FINISH_TIMEOUT: Duration = Duration::from_secs(35);

/// Notice sent when COT publishing degraded mid-run (TS
/// `sendCotDegradedNotice`).
pub const COT_DEGRADED_NOTICE: &str =
    "COT 过程消息更新失败，已停止展示过程；最终答案仍会继续发送。";

pub const UNDERSTAND_STEP_NAME: &str = "理解用户问题";
pub const FINAL_STEP_NAME: &str = "输出过程";
pub const TOOL_FALLBACK_RESULT: &str = "工具调用已完成";

/// How the run is mirrored into the bubble.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CotRunMode {
    /// Full process: steps, tools, text and reasoning.
    Process,
    /// Reasoning stream only (`reasoningDisplay: bubble` with COT off).
    ReasoningOnly,
}

/// Resolved COT behavior for one run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CotPlan {
    /// Tool/text detail level. Always `Brief` for a reasoning-only bubble.
    pub detail: CotMessagesMode,
    /// What the bubble carries.
    pub mode: CotRunMode,
    /// Whether `thinking` events are published at all.
    pub include_reasoning: bool,
}

impl CotPlan {
    /// Resolve the profile preferences into a plan, or `None` when the run
    /// publishes no COT message at all.
    ///
    /// This is the TypeScript block in `channel.ts`:
    ///
    /// ```text
    /// cotMessages   = getCotMessages(cfg)
    /// cotEnabled    = cotMessages !== 'off'
    /// reasoningBubble = !cotEnabled && reasoningDisplay === 'bubble'
    /// detail        = cotEnabled ? cotMessages : 'brief'
    /// includeReasoning = reasoningDisplay !== 'off'
    /// ```
    pub fn for_profile(profile: &ProfileConfig) -> Option<Self> {
        let detail = profile.cot_messages();
        let display = profile.reasoning_display();
        if detail.is_enabled() {
            Some(Self {
                detail,
                mode: CotRunMode::Process,
                // `reasoningDisplay: off` hides reasoning everywhere, including
                // the process bubble; tools still stream.
                include_reasoning: display != ReasoningDisplay::Off,
            })
        } else if display == ReasoningDisplay::Bubble {
            // COT off + bubble: a dedicated reasoning-only bubble. This never
            // coexists with a process bubble, so reasoning is not duplicated.
            Some(Self {
                detail: CotMessagesMode::Brief,
                mode: CotRunMode::ReasoningOnly,
                include_reasoning: true,
            })
        } else {
            None
        }
    }
}

/// Identity of one COT run.
#[derive(Debug, Clone)]
pub struct CotRunParams {
    /// Chat the bubble is addressed to (`receive_id_type=chat_id`).
    pub chat_id: String,
    /// Triggering message; the bubble inherits its thread in a topic group.
    pub origin_message_id: String,
    /// Run id used in step/message ids (`run-…`).
    pub run_id: String,
    /// Run scope (`chatId` or `chatId:threadId`).
    pub scope: String,
    /// Preview of the user's message(s), shown in `RUN_STARTED.input.query`.
    pub input_preview: String,
}

/// One tool call remembered until its result arrives (TS `toolBrief`).
struct ToolBrief {
    name: String,
    input: Value,
}

/// Folds [`AgentEvent`]s into COT events.
///
/// Pure and synchronous: the publisher only adds the transport and the
/// batching, which keeps the formatting (brief vs detailed, truncation,
/// reasoning/text/tool state machine) unit-testable without a network.
pub struct CotStream {
    run_id: String,
    scope: String,
    input_preview: String,
    detail: CotMessagesMode,
    mode: CotRunMode,
    include_reasoning: bool,
    reasoning_open: bool,
    text_step_open: bool,
    text_message_open: bool,
    text_message_index: usize,
    text_message_id: Option<String>,
    tool_brief: HashMap<String, ToolBrief>,
    reasoning_message_id: String,
    final_step_id: String,
}

impl CotStream {
    /// Build the stream state for one run.
    pub fn new(params: &CotRunParams, plan: CotPlan) -> Self {
        Self {
            run_id: params.run_id.clone(),
            scope: params.scope.clone(),
            input_preview: params.input_preview.clone(),
            detail: plan.detail,
            mode: plan.mode,
            include_reasoning: plan.include_reasoning,
            reasoning_open: false,
            text_step_open: false,
            text_message_open: false,
            text_message_index: 0,
            text_message_id: None,
            tool_brief: HashMap::new(),
            reasoning_message_id: format!("reasoning-{}", params.run_id),
            final_step_id: format!("step-process-{}", params.run_id),
        }
    }

    /// Events the bubble receives right after `create` (TS `start`).
    pub fn started_events(&self) -> Vec<CotEvent> {
        vec![
            CotEvent::now(
                CotEventType::RunStarted,
                json!({
                    "threadId": self.scope,
                    "runId": self.run_id,
                    "input": { "query": self.input_preview },
                }),
            ),
            CotEvent::now(
                CotEventType::StepStarted,
                json!({
                    "stepId": format!("step-understand-{}", self.run_id),
                    "stepName": UNDERSTAND_STEP_NAME,
                }),
            ),
        ]
    }

    /// Fold one agent event into zero or more COT events.
    ///
    /// `done` / `error` events produce nothing here: the run loop reports the
    /// terminal through [`CotStream::terminal`] because Rust also has to
    /// synthesize terminals for interrupts and timeouts that never arrive as
    /// agent events.
    pub fn observe(&mut self, event: &AgentEvent) -> Vec<CotEvent> {
        match event {
            AgentEvent::ThinkingDelta { text, .. } => self.observe_thinking(text),
            _ if self.mode == CotRunMode::ReasoningOnly => Vec::new(),
            AgentEvent::ToolStarted { tool } => {
                self.observe_tool_use(&tool.tool_call_id, &tool.name, &tool.input)
            }
            AgentEvent::ToolCompleted {
                tool_call_id,
                result,
            } => {
                let output = result
                    .content
                    .iter()
                    .filter_map(content_block_text)
                    .collect::<Vec<_>>()
                    .join("\n");
                self.observe_tool_result(tool_call_id, &output, result.is_error)
            }
            AgentEvent::TextDelta { text, .. } => self.observe_text(text),
            AgentEvent::MessageStarted { .. }
            | AgentEvent::MessageCompleted { .. }
            | AgentEvent::ToolOutput { .. }
            | AgentEvent::PermissionRequested { .. }
            | AgentEvent::QuestionRequested { .. }
            | AgentEvent::PlanUpdated { .. }
            | AgentEvent::DiffUpdated { .. }
            | AgentEvent::ConfigOptionsUpdated { .. }
            | AgentEvent::UsageUpdated { .. }
            | AgentEvent::SubagentUpdated { .. }
            | AgentEvent::Notice { .. }
            | AgentEvent::SessionStarted
            | AgentEvent::SessionResumed
            | AgentEvent::SessionEnded
            | AgentEvent::TurnStarted
            | AgentEvent::TurnCompleted
            | AgentEvent::TurnFailed { .. }
            | AgentEvent::TurnCancelled
            | AgentEvent::Native => Vec::new(),
        }
    }

    /// Close the open segments and emit the run terminal.
    ///
    /// Returns the events that must be appended before completing the bubble.
    /// The complete reason is resolved separately through
    /// [`CotStream::complete_reason`].
    pub fn terminal(
        &mut self,
        termination: CotTermination,
        error_message: Option<&str>,
    ) -> Vec<CotEvent> {
        let mut events = Vec::new();
        events.extend(self.close_reasoning());
        events.extend(self.close_text());
        if self.mode == CotRunMode::Process && self.text_step_open {
            self.text_step_open = false;
            events.push(CotEvent::now(
                CotEventType::StepFinished,
                json!({
                    "stepId": self.final_step_id,
                    "stepName": FINAL_STEP_NAME,
                }),
            ));
        }
        // TS skips the terminal event in `reasoning-only` mode; the run status
        // is not part of a reasoning bubble.
        if self.mode == CotRunMode::Process {
            match termination {
                CotTermination::Completed => events.push(CotEvent::now(
                    CotEventType::RunFinished,
                    json!({
                        "threadId": self.scope,
                        "runId": self.run_id,
                        "status": "done",
                    }),
                )),
                CotTermination::Interrupted => events.push(CotEvent::now(
                    CotEventType::RunFinished,
                    json!({
                        "threadId": self.scope,
                        "runId": self.run_id,
                        "status": "interrupted",
                    }),
                )),
                CotTermination::TimedOut => events.push(CotEvent::now(
                    CotEventType::RunFinished,
                    json!({
                        "threadId": self.scope,
                        "runId": self.run_id,
                        "status": "timeout",
                    }),
                )),
                CotTermination::Failed => events.push(CotEvent::now(
                    CotEventType::RunError,
                    json!({
                        "message": error_message.unwrap_or("运行失败"),
                        "code": "failed",
                    }),
                )),
            }
        }
        events
    }

    /// The completion reason for a terminal.
    ///
    /// Only `done` and `error` exist on the wire; the TypeScript publisher
    /// uses exactly this rule (`finish(status === 'done' ? 'done' : 'error')`).
    pub fn complete_reason(termination: CotTermination) -> CotCompleteReason {
        match termination {
            CotTermination::Completed => CotCompleteReason::Done,
            CotTermination::Failed | CotTermination::Interrupted | CotTermination::TimedOut => {
                CotCompleteReason::Error
            }
        }
    }

    fn observe_thinking(&mut self, delta: &str) -> Vec<CotEvent> {
        if !self.include_reasoning {
            return Vec::new();
        }
        let mut events = Vec::new();
        if self.mode == CotRunMode::Process {
            // TS closes the text message before re-entering reasoning; the
            // next text delta starts a new message id.
            events.extend(self.close_text());
        }
        if !self.reasoning_open {
            self.reasoning_open = true;
            events.push(CotEvent::now(
                CotEventType::ReasoningStart,
                json!({ "messageId": self.reasoning_message_id }),
            ));
            events.push(CotEvent::now(
                CotEventType::ReasoningMessageStart,
                json!({
                    "messageId": self.reasoning_message_id,
                    "role": "reasoning",
                }),
            ));
        }
        events.push(CotEvent::now(
            CotEventType::ReasoningMessageContent,
            json!({
                "messageId": self.reasoning_message_id,
                "delta": truncate_cot(delta, COT_TEXT_MAX_CHARS),
            }),
        ));
        events
    }

    fn observe_tool_use(&mut self, id: &str, name: &str, input: &Value) -> Vec<CotEvent> {
        let mut events = Vec::new();
        events.extend(self.close_reasoning());
        events.extend(self.close_text());
        let detailed = self.detail == CotMessagesMode::Detailed;
        // TS `showSummary` is `brief || detailed`, i.e. always true, so the
        // title is always the legacy tool header.
        let title = cot_brief_tool_title(name, input, CotToolStatus::Running);
        self.tool_brief.insert(
            id.to_string(),
            ToolBrief {
                name: name.to_string(),
                input: input.clone(),
            },
        );
        events.push(CotEvent::now(
            CotEventType::ToolCallStart,
            json!({
                "toolCallId": id,
                "icon": cot_tool_icon(name),
                "title": title,
                "toolCallName": name,
            }),
        ));
        if detailed {
            // TS `TOOL_CALL_ARGS.delta` is `JSON.stringify(evt.input)`.
            events.push(CotEvent::now(
                CotEventType::ToolCallArgs,
                json!({ "toolCallId": id, "delta": input.to_string() }),
            ));
        }
        events.push(CotEvent::now(
            CotEventType::ToolCallEnd,
            json!({ "toolCallId": id }),
        ));
        events
    }

    fn observe_tool_result(&mut self, id: &str, output: &str, is_error: bool) -> Vec<CotEvent> {
        let detailed = self.detail == CotMessagesMode::Detailed;
        let brief = self.tool_brief.remove(id);
        let content = if detailed {
            truncate_cot(output, COT_TOOL_OUTPUT_MAX_CHARS)
        } else if let Some(brief) = brief {
            let status = if is_error {
                CotToolStatus::Error
            } else {
                CotToolStatus::Done
            };
            cot_brief_tool_title(&brief.name, &brief.input, status)
        } else {
            TOOL_FALLBACK_RESULT.to_string()
        };
        vec![CotEvent::now(
            CotEventType::ToolCallResult,
            json!({
                "messageId": format!("tool-result-{id}"),
                "toolCallId": id,
                "role": "tool",
                "content": content,
            }),
        )]
    }

    fn observe_text(&mut self, delta: &str) -> Vec<CotEvent> {
        let mut events = self.close_reasoning();
        if !self.text_step_open {
            self.text_step_open = true;
            events.push(CotEvent::now(
                CotEventType::StepStarted,
                json!({
                    "stepId": self.final_step_id,
                    "stepName": FINAL_STEP_NAME,
                }),
            ));
        }
        if !self.text_message_open {
            self.text_message_open = true;
            self.text_message_index += 1;
            let message_id = format!("text-{}-{}", self.run_id, self.text_message_index);
            self.text_message_id = Some(message_id.clone());
            events.push(CotEvent::now(
                CotEventType::TextMessageStart,
                json!({ "messageId": message_id, "role": "assistant" }),
            ));
        }
        events.push(CotEvent::now(
            CotEventType::TextMessageContent,
            json!({
                "messageId": self.text_message_id,
                "delta": truncate_cot(delta, COT_TEXT_MAX_CHARS),
            }),
        ));
        events
    }

    fn close_reasoning(&mut self) -> Vec<CotEvent> {
        if !self.reasoning_open {
            return Vec::new();
        }
        self.reasoning_open = false;
        vec![
            CotEvent::now(
                CotEventType::ReasoningMessageEnd,
                json!({ "messageId": self.reasoning_message_id }),
            ),
            CotEvent::now(
                CotEventType::ReasoningEnd,
                json!({ "messageId": self.reasoning_message_id }),
            ),
        ]
    }

    fn close_text(&mut self) -> Vec<CotEvent> {
        let Some(message_id) = self.text_message_id.take() else {
            return Vec::new();
        };
        self.text_message_open = false;
        vec![CotEvent::now(
            CotEventType::TextMessageEnd,
            json!({ "messageId": message_id }),
        )]
    }
}

/// Brief tool title: the legacy tool header without markdown bold markers.
///
/// TS `cotBriefToolTitle` = `toolHeaderText(...).replace(/\*\*/g, '')`.
pub fn cot_brief_tool_title(name: &str, input: &Value, status: CotToolStatus) -> String {
    let summary = [
        "command",
        "file_path",
        "path",
        "pattern",
        "query",
        "url",
        "description",
    ]
    .iter()
    .find_map(|key| input.get(*key).and_then(Value::as_str))
    .map(|value| crate::domain::redaction::redact_sensitive_text(value.trim()))
    .filter(|value| !value.is_empty());
    let icon = match status {
        CotToolStatus::Running => "⏳",
        CotToolStatus::Done => "✅",
        CotToolStatus::Error => "❌",
    };
    match summary {
        Some(summary) => format!("{icon} {name} · {summary}"),
        None => format!("{icon} {name}"),
    }
}

/// The icon name for a tool call (TS `cotToolIcon`).
pub fn cot_tool_icon(name: &str) -> &'static str {
    let lower = name.to_lowercase();
    if lower.contains("search") || lower.contains("grep") || lower.contains("rg") {
        "search"
    } else if lower.contains("read") {
        "read"
    } else if lower.contains("write") || lower.contains("edit") {
        "write"
    } else if lower.contains("doc") {
        "doc"
    } else if lower.contains("calendar") {
        "calendar"
    } else if lower.contains("task") {
        "task"
    } else if lower.contains("command") || lower.contains("bash") {
        "bash"
    } else {
        "default"
    }
}

/// TS `truncateCot`: cap the text and append `...` when it was cut.
fn truncate_cot(value: &str, max: usize) -> String {
    if value.chars().count() > max {
        let mut out: String = value.chars().take(max).collect();
        out.push_str("...");
        out
    } else {
        value.to_string()
    }
}

fn content_block_text(block: &ContentBlock) -> Option<String> {
    match block {
        ContentBlock::Text { text } => Some(text.clone()),
        ContentBlock::Json { value } => Some(value.to_string()),
        ContentBlock::Resource { uri, .. } => Some(uri.clone()),
        ContentBlock::File { path, name, .. } => Some(path.clone().unwrap_or_else(|| name.clone())),
        ContentBlock::Image { alt, .. } => alt.clone(),
    }
}
