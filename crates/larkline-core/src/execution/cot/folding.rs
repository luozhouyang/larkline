//! COT run-stream folding and formatting (application model).

use std::collections::HashMap;
use std::time::Duration;

use serde_json::{Value, json};

pub use larkline_contract::model::cot::{CotCompleteReason, CotEvent, CotEventType, CotRef};
use larkline_i18n::Localizer;
use larkline_kernel::config::{CotMessagesMode, ProfileConfig, ReasoningDisplay};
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

/// Locale key for the notice sent when COT publishing degraded mid-run (TS
/// `sendCotDegradedNotice`).
pub const COT_DEGRADED_NOTICE_KEY: &str = "execution.cot.degraded_notice";

pub const UNDERSTAND_STEP_NAME_KEY: &str = "execution.cot.understand_step";
pub const FINAL_STEP_NAME_KEY: &str = "execution.cot.final_step";
pub const TOOL_FALLBACK_RESULT_KEY: &str = "execution.cot.tool_fallback_result";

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
    /// Display language for static COT labels.
    pub locale: Localizer,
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
    locale: Localizer,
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
            locale: params.locale,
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
                    "stepName": self.locale.t(UNDERSTAND_STEP_NAME_KEY, &[]),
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
                    "stepName": self.locale.t(FINAL_STEP_NAME_KEY, &[]),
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
                CotTermination::Failed => {
                    let message = error_message
                        .map(str::to_string)
                        .unwrap_or_else(|| self.locale.t("execution.cot.run_failed", &[]));
                    events.push(CotEvent::now(
                        CotEventType::RunError,
                        json!({
                            "message": message,
                            "code": "failed",
                        }),
                    ));
                }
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
            self.locale.t(TOOL_FALLBACK_RESULT_KEY, &[])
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
                    "stepName": self.locale.t(FINAL_STEP_NAME_KEY, &[]),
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
    .map(|value| larkline_kernel::domain::redaction::redact_sensitive_text(value.trim()))
    .filter(|value| !value.is_empty());
    let _ = status;
    match summary {
        Some(summary) => format!("{name} · {summary}"),
        None => name.to_string(),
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
