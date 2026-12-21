//! COT (chain-of-thought) process-message publishing.
//!
//! Port of `CotPublisher` + `consumeCotEvents` from `src/bot/cot.ts`. One
//! publisher exists per agent run:
//!
//! 1. it creates a single `message_cot` bubble addressed to the chat, with the
//!    triggering message as `origin_message_id` (that is what places the
//!    bubble inside a topic — `message_cot` has no `thread_id` receive type);
//! 2. it folds agent events into COT events (see [`CotStream`]) and ships them
//!    to the bubble in **batches**, at most one `update` per
//!    [`COT_UPDATE_THROTTLE`] window, so a fast reasoning stream cannot turn
//!    into one HTTP request per token;
//! 3. when the run settles it flushes the pending batch and completes the
//!    bubble (`done` for a normal finish, `error` for failure/interrupt/
//!    timeout).
//!
//! Failure is always *soft*. A rejected `create` disables the publisher and
//! the run falls back to the normal progress card; a rejected `update`
//! disables it and no further calls are made (a retry could duplicate or
//! corrupt the bubble); a rejected `complete` is logged. None of these paths
//! return an error to the run, and every HTTP call is bounded by
//! [`COT_REQUEST_TIMEOUT`] so a hung COT endpoint can never pin a run — the
//! same guard the TypeScript `AbortSignal.timeout(COT_REQUEST_TIMEOUT_MS)`
//! provides.
//!
//! ## Which runs publish
//!
//! [`CotPlan::for_profile`] resolves the TypeScript interaction between
//! `cotMessages` and `reasoningDisplay`:
//!
//! | `cotMessages` | `reasoningDisplay` | plan |
//! | --- | --- | --- |
//! | `off` | anything but `bubble` | none |
//! | `off` | `bubble` | reasoning-only bubble, lazily created |
//! | `brief`/`detailed` | `off` | process bubble without reasoning |
//! | `brief`/`detailed` | `auto`/`inline`/`bubble` | process bubble with reasoning |
//!
//! A reasoning-only bubble is created on the first reasoning event so a run
//! without thinking leaves no empty "理解用户问题" bubble behind (TS
//! `ensureStarted`). When a process bubble is live, reasoning is *not*
//! published twice: the caller skips the progress card for the run (the
//! TypeScript COT branch returns before the card branch), and the final answer
//! is rendered without the reasoning/tool panels.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use larkline_agent::{AgentEvent, TerminationReason};
use larkline_core::ProfileConfig;
use larkline_core::config::{CotMessagesMode, ReasoningDisplay};
use larkline_lark::cot::{CotCompleteReason, CotEvent, CotEventType, CotRef, CotTransport};
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};

use crate::render::{ToolCall, ToolInput, ToolStatus, tool_header_text};

/// Minimum spacing between two `update` calls (TS `COT_UPDATE_THROTTLE_MS`).
pub const COT_UPDATE_THROTTLE: Duration = Duration::from_millis(600);
/// Cap on one tool output in `detailed` mode (TS `COT_TOOL_OUTPUT_MAX`).
pub const COT_TOOL_OUTPUT_MAX_CHARS: usize = 1_200;
/// Cap on one text/reasoning delta (TS `COT_TEXT_MAX`).
pub const COT_TEXT_MAX_CHARS: usize = 4_000;
/// Bound for every COT HTTP call (TS `COT_REQUEST_TIMEOUT_MS`).
pub const COT_REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
/// Bound on waiting for the worker to flush + complete during [`CotPublisher::finish`].
const COT_FINISH_TIMEOUT: Duration = Duration::from_secs(35);

/// Notice sent when COT publishing degraded mid-run (TS
/// `sendCotDegradedNotice`).
pub const COT_DEGRADED_NOTICE: &str =
    "COT 过程消息更新失败，已停止展示过程；最终答案仍会继续发送。";

const UNDERSTAND_STEP_NAME: &str = "理解用户问题";
const FINAL_STEP_NAME: &str = "输出过程";
const TOOL_FALLBACK_RESULT: &str = "工具调用已完成";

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
            AgentEvent::System { .. }
            | AgentEvent::Usage { .. }
            | AgentEvent::InteractionPending { .. }
            | AgentEvent::InteractionResolved { .. } => Vec::new(),
            AgentEvent::Thinking { delta } => self.observe_thinking(delta),
            _ if self.mode == CotRunMode::ReasoningOnly => Vec::new(),
            AgentEvent::ToolUse { id, name, input } => self.observe_tool_use(id, name, input),
            AgentEvent::ToolResult {
                id,
                output,
                is_error,
            } => self.observe_tool_result(id, output, *is_error),
            AgentEvent::Text { delta } => self.observe_text(delta),
            AgentEvent::FinalText { .. } => Vec::new(),
            AgentEvent::PermissionRequest { .. }
            | AgentEvent::QuestionRequest { .. }
            | AgentEvent::PermissionCancelled { .. }
            | AgentEvent::Notice { .. } => Vec::new(),
            AgentEvent::Done { .. } | AgentEvent::Error { .. } => Vec::new(),
        }
    }

    /// Close the open segments and emit the run terminal.
    ///
    /// Returns the events that must be appended before completing the bubble.
    /// The complete reason is resolved separately through
    /// [`CotStream::complete_reason`].
    pub fn terminal(
        &mut self,
        termination: TerminationReason,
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
                TerminationReason::Normal => events.push(CotEvent::now(
                    CotEventType::RunFinished,
                    json!({
                        "threadId": self.scope,
                        "runId": self.run_id,
                        "status": "done",
                    }),
                )),
                TerminationReason::Interrupted => events.push(CotEvent::now(
                    CotEventType::RunFinished,
                    json!({
                        "threadId": self.scope,
                        "runId": self.run_id,
                        "status": "interrupted",
                    }),
                )),
                TerminationReason::Timeout => events.push(CotEvent::now(
                    CotEventType::RunFinished,
                    json!({
                        "threadId": self.scope,
                        "runId": self.run_id,
                        "status": "timeout",
                    }),
                )),
                TerminationReason::Failed => events.push(CotEvent::now(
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
    pub fn complete_reason(termination: TerminationReason) -> CotCompleteReason {
        match termination {
            TerminationReason::Normal => CotCompleteReason::Done,
            TerminationReason::Failed
            | TerminationReason::Interrupted
            | TerminationReason::Timeout => CotCompleteReason::Error,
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
        let title = cot_brief_tool_title(name, input, ToolStatus::Running);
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
                ToolStatus::Error
            } else {
                ToolStatus::Done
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
pub fn cot_brief_tool_title(name: &str, input: &Value, status: ToolStatus) -> String {
    let tool = ToolCall {
        id: "cot-tool".to_string(),
        name: name.to_string(),
        input: ToolInput::from_value(input),
        status,
        output: None,
    };
    tool_header_text(&tool).replace("**", "")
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

#[derive(Default)]
struct PublishState {
    started: AtomicBool,
    disabled: AtomicBool,
    degraded_reason: StdMutex<Option<String>>,
}

enum Command {
    Events(Vec<CotEvent>),
    Finish {
        reason: CotCompleteReason,
        ack: oneshot::Sender<()>,
    },
}

/// Handle to one run's COT bubble.
///
/// Dropping the handle without [`CotPublisher::finish`] (for example when a
/// run future is aborted) flushes what was already buffered and leaves the
/// bubble open, mirroring the TypeScript process being killed.
pub struct CotPublisher {
    stream: CotStream,
    tx: Option<mpsc::UnboundedSender<Command>>,
    state: Arc<PublishState>,
    reference: Option<CotRef>,
}

impl CotPublisher {
    /// Create the bubble and start the debounce worker.
    ///
    /// Never fails: a rejected `create` returns a disabled publisher so the
    /// caller can fall back to the normal reply path.
    pub async fn start(
        transport: Arc<dyn CotTransport>,
        params: CotRunParams,
        plan: CotPlan,
    ) -> Self {
        Self::start_with_throttle(transport, params, plan, COT_UPDATE_THROTTLE).await
    }

    async fn start_with_throttle(
        transport: Arc<dyn CotTransport>,
        params: CotRunParams,
        plan: CotPlan,
        throttle: Duration,
    ) -> Self {
        let state = Arc::new(PublishState::default());
        let stream = CotStream::new(&params, plan);
        let started_events = stream.started_events();

        let created = tokio::time::timeout(
            COT_REQUEST_TIMEOUT,
            transport.create(&params.chat_id, Some(&params.origin_message_id)),
        )
        .await;
        let reference = match created {
            Ok(Ok(reference)) => reference,
            Ok(Err(error)) => {
                disable(&state, error.to_string());
                tracing::warn!(
                    chat = %params.chat_id,
                    error = %error,
                    "cannot create COT message; falling back to the normal reply path"
                );
                return Self {
                    stream,
                    tx: None,
                    state,
                    reference: None,
                };
            }
            Err(_) => {
                let reason = format!(
                    "message_cot create timed out after {}s",
                    COT_REQUEST_TIMEOUT.as_secs()
                );
                disable(&state, reason.clone());
                tracing::warn!(chat = %params.chat_id, reason = %reason, "cannot create COT message");
                return Self {
                    stream,
                    tx: None,
                    state,
                    reference: None,
                };
            }
        };

        let (tx, rx) = mpsc::unbounded_channel();
        state.started.store(true, Ordering::SeqCst);
        tracing::info!(
            cot_id = %reference.cot_id,
            message_id = %reference.message_id,
            "COT message created"
        );
        tokio::spawn(run_worker(
            transport,
            reference.clone(),
            rx,
            state.clone(),
            throttle,
        ));
        let publisher = Self {
            stream,
            tx: Some(tx),
            state,
            reference: Some(reference),
        };
        // RUN_STARTED + the "understand" step are part of `create`, like TS.
        publisher.enqueue(started_events);
        publisher
    }

    /// The live bubble reference, once created.
    pub fn reference(&self) -> Option<&CotRef> {
        self.reference.as_ref()
    }

    /// Whether `create` succeeded.
    pub fn is_started(&self) -> bool {
        self.state.started.load(Ordering::SeqCst)
    }

    /// Whether a COT call failed and publishing stopped.
    pub fn is_disabled(&self) -> bool {
        self.state.disabled.load(Ordering::SeqCst)
    }

    /// Whether there is a live, usable bubble.
    pub fn is_enabled(&self) -> bool {
        self.is_started() && !self.is_disabled()
    }

    /// The first failure that disabled the publisher, if any.
    pub fn degraded_reason(&self) -> Option<String> {
        lock(&self.state.degraded_reason).clone()
    }

    /// Fold one agent event and queue the resulting COT events.
    ///
    /// Non-blocking: the worker batches and flushes them.
    pub fn observe(&mut self, event: &AgentEvent) {
        if !self.is_enabled() {
            return;
        }
        let events = self.stream.observe(event);
        self.enqueue(events);
    }

    /// Flush the buffer and complete the bubble.
    ///
    /// Consumes the handle; call it on every terminal path (normal finish,
    /// interrupt, timeout and failure). Bounded by [`COT_FINISH_TIMEOUT`] so a
    /// hung endpoint cannot delay the final reply indefinitely. Returns the
    /// degraded reason when an update failed and the bubble was left open, so
    /// the caller can tell the user (TS `sendCotDegradedNotice`).
    pub async fn finish(
        mut self,
        termination: TerminationReason,
        error: Option<&str>,
    ) -> Option<String> {
        self.finish_inner(termination, error).await;
        self.degraded_reason()
    }

    async fn finish_inner(&mut self, termination: TerminationReason, error: Option<&str>) {
        if !self.is_started() {
            // No bubble was ever created (reasoning-only run without thinking).
            return;
        }
        let tail = self.stream.terminal(termination, error);
        let reason = CotStream::complete_reason(termination);
        let Some(tx) = self.tx.take() else {
            return;
        };
        if tx.send(Command::Events(tail)).is_err() {
            return;
        }
        let (ack, ack_rx) = oneshot::channel();
        if tx.send(Command::Finish { reason, ack }).is_err() {
            return;
        }
        match tokio::time::timeout(COT_FINISH_TIMEOUT, ack_rx).await {
            Ok(Ok(())) => {
                if self.is_disabled() {
                    tracing::warn!(
                        reason = ?self.degraded_reason(),
                        "COT message left open: publishing was disabled"
                    );
                } else {
                    tracing::info!(reason = reason.as_str(), "COT message completed");
                }
            }
            Ok(Err(_)) => {}
            Err(_) => {
                tracing::warn!(
                    timeout_secs = COT_FINISH_TIMEOUT.as_secs(),
                    "timed out waiting for the COT worker to finish"
                );
            }
        }
    }

    fn enqueue(&self, events: Vec<CotEvent>) {
        if events.is_empty() {
            return;
        }
        let Some(tx) = self.tx.as_ref() else {
            return;
        };
        // An unbounded send only fails when the worker is gone; that is not a
        // run failure, so it is ignored like every other COT error.
        let _ = tx.send(Command::Events(events));
    }
}

/// Per-run COT wiring: plan resolution, eager/lazy start and terminal completion.
///
/// This is the piece the run flow owns. It exists so the exact TypeScript
/// branch in `channel.ts` (`cotEnabled || reasoningBubble`, eager `start` for a
/// process bubble, lazy `ensureStarted` for a reasoning bubble) can be unit
/// tested with a fake transport, without a [`crate::run::Bridge`] or a network:
///
/// * `prepare` returns `None` when the profile publishes no COT message, in
///   which case the run uses the normal progress card and no COT call is ever
///   made;
/// * `start` creates the process bubble (eager) and reports whether the run
///   may use the COT path; a rejected create means "fall back to the card";
/// * `observe` forwards agent events and creates a reasoning-only bubble on
///   the first reasoning delta;
/// * `finish` completes the bubble on every terminal path.
pub struct CotRun {
    transport: Arc<dyn CotTransport>,
    params: CotRunParams,
    /// The plan, until publishing starts. A process plan is consumed by
    /// [`CotRun::start`]; a reasoning-only plan waits for the first reasoning
    /// event in [`CotRun::observe`].
    pending_plan: Option<CotPlan>,
    /// Detail of the plan that owns this run (process or reasoning-only).
    mode: CotRunMode,
    publisher: Option<CotPublisher>,
}

impl CotRun {
    /// Prepare the COT path for one run, or `None` when it publishes nothing.
    pub fn prepare(
        plan: Option<CotPlan>,
        transport: Arc<dyn CotTransport>,
        params: CotRunParams,
    ) -> Option<Self> {
        let plan = plan?;
        Some(Self {
            transport,
            params,
            mode: plan.mode,
            pending_plan: Some(plan),
            publisher: None,
        })
    }

    /// Whether the run publishes a COT message (process or reasoning-only).
    pub fn is_active(&self) -> bool {
        self.publisher.is_some() || self.pending_plan.is_some()
    }

    /// Start publishing.
    ///
    /// A process plan creates the bubble now; a reasoning-only plan stays
    /// lazy. Returns `false` only when an eager create was rejected, which is
    /// the caller's signal to fall back to the progress card (TS
    /// `fallback-existing-reply`).
    pub async fn start(&mut self) -> bool {
        if self.mode == CotRunMode::ReasoningOnly {
            return true;
        }
        let Some(plan) = self.pending_plan.take() else {
            // Already started (or a previous attempt failed); keep the current
            // state instead of creating a second bubble.
            return self
                .publisher
                .as_ref()
                .is_some_and(CotPublisher::is_enabled);
        };
        let publisher =
            CotPublisher::start(self.transport.clone(), self.params.clone(), plan).await;
        if publisher.is_enabled() {
            self.publisher = Some(publisher);
            true
        } else {
            tracing::warn!(
                reason = ?publisher.degraded_reason(),
                "COT create failed; falling back to the progress card"
            );
            false
        }
    }

    /// Fold one agent event into the bubble, starting a reasoning-only bubble
    /// on the first reasoning delta.
    pub async fn observe(&mut self, event: &AgentEvent) {
        if self.publisher.is_none()
            && self.mode == CotRunMode::ReasoningOnly
            && self.pending_plan.is_some()
            && matches!(event, AgentEvent::Thinking { .. })
            && let Some(plan) = self.pending_plan.take()
        {
            let publisher =
                CotPublisher::start(self.transport.clone(), self.params.clone(), plan).await;
            if publisher.is_enabled() {
                self.publisher = Some(publisher);
            } else {
                tracing::warn!(
                    reason = ?publisher.degraded_reason(),
                    "cannot create the reasoning COT bubble"
                );
            }
        }
        if let Some(publisher) = self.publisher.as_mut() {
            publisher.observe(event);
        }
    }

    /// Complete the bubble on a terminal path (normal, interrupt, timeout or
    /// failure). A reasoning-only run that never received reasoning has no
    /// bubble and completes nothing. Never fails the run; returns the degraded
    /// reason when publishing stopped mid-run (the caller sends the TS
    /// degraded notice).
    pub async fn finish(
        self,
        termination: TerminationReason,
        error: Option<&str>,
    ) -> Option<String> {
        self.publisher?.finish(termination, error).await
    }
}

/// Worker: batch queued events and flush at most once per `throttle` window.
async fn run_worker(
    transport: Arc<dyn CotTransport>,
    reference: CotRef,
    mut rx: mpsc::UnboundedReceiver<Command>,
    state: Arc<PublishState>,
    throttle: Duration,
) {
    let mut buffer: Vec<CotEvent> = Vec::new();
    let mut deadline: Option<tokio::time::Instant> = None;
    loop {
        let tick = async {
            match deadline {
                Some(at) => tokio::time::sleep_until(at).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            command = rx.recv() => {
                match command {
                    Some(Command::Events(events)) => {
                        buffer.extend(events);
                        if deadline.is_none() {
                            deadline = Some(tokio::time::Instant::now() + throttle);
                        }
                    }
                    Some(Command::Finish { reason, ack }) => {
                        flush(&transport, &reference, &mut buffer, &state).await;
                        if !state.disabled.load(Ordering::SeqCst) {
                            complete(&transport, &reference, reason).await;
                        }
                        let _ = ack.send(());
                        return;
                    }
                    None => {
                        // Handle dropped without finish: flush what was
                        // buffered and leave the bubble open.
                        flush(&transport, &reference, &mut buffer, &state).await;
                        return;
                    }
                }
            }
            _ = tick => {
                deadline = None;
                flush(&transport, &reference, &mut buffer, &state).await;
            }
        }
    }
}

async fn flush(
    transport: &Arc<dyn CotTransport>,
    reference: &CotRef,
    buffer: &mut Vec<CotEvent>,
    state: &Arc<PublishState>,
) {
    if buffer.is_empty() {
        return;
    }
    if state.disabled.load(Ordering::SeqCst) {
        buffer.clear();
        return;
    }
    let events = std::mem::take(buffer);
    match tokio::time::timeout(COT_REQUEST_TIMEOUT, transport.update(reference, &events)).await {
        Ok(Ok(())) => {}
        Ok(Err(error)) => {
            // TS disables on the first failed update and never retries: a
            // rejected batch may already have been partially applied, and a
            // retry would duplicate events in the bubble.
            disable(state, error.to_string());
            tracing::warn!(error = %error, "COT update failed; stopping process messages");
        }
        Err(_) => {
            let reason = format!(
                "message_cot update timed out after {}s",
                COT_REQUEST_TIMEOUT.as_secs()
            );
            disable(state, reason.clone());
            tracing::warn!(reason = %reason, "COT update timed out");
        }
    }
}

async fn complete(
    transport: &Arc<dyn CotTransport>,
    reference: &CotRef,
    reason: CotCompleteReason,
) {
    match tokio::time::timeout(COT_REQUEST_TIMEOUT, transport.complete(reference, reason)).await {
        Ok(Ok(())) => {}
        Ok(Err(error)) => {
            tracing::warn!(error = %error, "COT complete failed");
        }
        Err(_) => {
            tracing::warn!(
                timeout_secs = COT_REQUEST_TIMEOUT.as_secs(),
                "COT complete timed out"
            );
        }
    }
}

fn disable(state: &PublishState, reason: String) {
    state.disabled.store(true, Ordering::SeqCst);
    *lock(&state.degraded_reason) = Some(reason);
}

fn lock<T>(mutex: &StdMutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poison| poison.into_inner())
}

#[cfg(test)]
mod tests;
