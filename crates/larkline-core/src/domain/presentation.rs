//! Platform-agnostic run presentation model folded from agent events.

use std::time::Duration;

use serde_json::Value;

const TOOL_INPUT_STORE_MAX_CHARS: usize = 4_000;
const TOOL_OUTPUT_STORE_MAX_CHARS: usize = 4_000;

use super::event::{AgentEvent, TerminationReason};

fn truncate_text(value: &str, max: usize) -> String {
    if value.chars().count() <= max {
        value.to_string()
    } else {
        let mut out: String = value.chars().take(max).collect();
        out.push('…');
        out
    }
}

/// Per-tool status (TS `ToolStatus`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ToolStatus {
    /// The tool call started and has no result yet.
    #[default]
    Running,
    /// The tool returned successfully.
    Done,
    /// The tool returned an error.
    Error,
}

/// Footer status phrase source (TS `FooterStatus`, minus the `null` arm which
/// Rust models as `Option`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FooterStatus {
    /// The agent is producing reasoning.
    #[default]
    Thinking,
    /// A tool call is in flight.
    ToolRunning,
    /// The agent is streaming answer text.
    Streaming,
}

/// Terminal state of a run (TS `Terminal`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Terminal {
    /// The run is still going.
    Running,
    /// Clean finish.
    Done,
    /// Stopped by the user.
    Interrupted,
    /// Failed.
    Error,
    /// The idle-timeout watchdog gave up.
    IdleTimeout,
}

/// The few input fields the card renderer understands.
///
/// TypeScript keeps the raw JSON object and reads string fields on demand.
/// Keeping only the known display fields (bounded) preserves every rendering
/// contract without retaining arbitrary tool payloads for the run's lifetime.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ToolInput {
    /// `Bash.command`
    pub command: Option<String>,
    /// `Read/Edit/Write/NotebookEdit.file_path`
    pub file_path: Option<String>,
    /// `Grep.path` (and the generic fallback)
    pub path: Option<String>,
    /// `Grep/Glob.pattern`
    pub pattern: Option<String>,
    /// `WebFetch.url`
    pub url: Option<String>,
    /// `WebSearch.query`
    pub query: Option<String>,
    /// `Agent/Task.description`
    pub description: Option<String>,
    /// `Agent/Task.subagent_type`
    pub subagent_type: Option<String>,
}

impl ToolInput {
    /// Extract the display fields from a raw tool input object.
    pub fn from_value(input: &Value) -> Self {
        Self {
            command: string_field(input, "command"),
            file_path: string_field(input, "file_path"),
            path: string_field(input, "path"),
            pattern: string_field(input, "pattern"),
            url: string_field(input, "url"),
            query: string_field(input, "query"),
            description: string_field(input, "description"),
            subagent_type: string_field(input, "subagent_type"),
        }
    }

    /// Read a display field by its JSON key (TS `rec[key]` with a string guard).
    pub fn get(&self, key: &str) -> Option<&str> {
        match key {
            "command" => self.command.as_deref(),
            "file_path" => self.file_path.as_deref(),
            "path" => self.path.as_deref(),
            "pattern" => self.pattern.as_deref(),
            "url" => self.url.as_deref(),
            "query" => self.query.as_deref(),
            "description" => self.description.as_deref(),
            "subagent_type" => self.subagent_type.as_deref(),
            _ => None,
        }
    }
}

fn string_field(input: &Value, key: &str) -> Option<String> {
    input
        .get(key)
        .and_then(Value::as_str)
        .map(|value| truncate_text(value, TOOL_INPUT_STORE_MAX_CHARS))
}

/// One folded tool call (TS `ToolEntry`, plus the bounded input model).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolCall {
    /// Protocol id used to match the result event.
    pub id: String,
    /// Tool name (`Bash`, `Read`, ...).
    pub name: String,
    /// Bounded display input.
    pub input: ToolInput,
    /// Current status.
    pub status: ToolStatus,
    /// Bounded result output, when a result arrived.
    pub output: Option<String>,
}

impl Default for ToolCall {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            input: ToolInput::default(),
            status: ToolStatus::Running,
            output: None,
        }
    }
}

/// One ordered content block (TS `Block`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Block {
    /// Streamed answer/commentary text. `streaming` is true while the block is
    /// still growing, so the next text delta appends instead of starting a new
    /// block.
    Text {
        /// Accumulated text.
        content: String,
        /// Whether the next text delta should append here.
        streaming: bool,
    },
    /// Index into [`RunView::tool_calls`].
    Tool(usize),
}

/// Folded state of one agent run.
///
/// The legacy flat fields (`answer`, `tools`, `tool_errors`) stay in sync with
/// the ordered view so the text renderer and other consumers keep working.
#[derive(Debug, Clone)]
pub struct RunView {
    /// Streamed answer text (the final answer replaces it, like the old view).
    pub answer: String,
    /// The agent's final answer when the protocol distinguishes it.
    pub final_answer: Option<String>,
    /// Aggregated reasoning text.
    pub reasoning: String,
    /// Whether reasoning is still streaming (drives the panel title/open state).
    pub reasoning_active: bool,
    /// Legacy one-line tool summaries (`Bash: pwd`), used by the text renderer.
    pub tools: Vec<String>,
    /// Per-tool records in call order.
    pub tool_calls: Vec<ToolCall>,
    /// Ordered text/tool blocks.
    pub blocks: Vec<Block>,
    /// Number of failed tool results.
    pub tool_errors: usize,
    /// Running status phrase source; `None` once the run is terminal.
    pub footer_status: Option<FooterStatus>,
    /// UI-only note rendered at the top of a progress card that continues a
    /// previous card after the 8.5-minute rollover. Final cards clear it; the
    /// text renderer ignores it.
    pub continuation_note: Option<String>,
    /// Tool name while the run is blocked on an approval card. Drives the
    /// "⏳ 等待授权" line in the progress card; cleared when the decision lands.
    pub pending_approval: Option<String>,
    /// Non-terminal warning shown above the run content (Codex retry, failed
    /// resume, ...); final cards keep it so the user knows what happened.
    pub notice: Option<String>,
    /// Minutes reported by the idle-timeout notice (TS `state.idleTimeoutMinutes`).
    pub idle_timeout_minutes: Option<u64>,
    pub session_id: Option<String>,
    pub thread_id: Option<String>,
    pub error: Option<String>,
    pub termination: Option<TerminationReason>,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub finished: bool,
}

impl Default for RunView {
    fn default() -> Self {
        Self {
            answer: String::new(),
            final_answer: None,
            reasoning: String::new(),
            reasoning_active: false,
            tools: Vec::new(),
            tool_calls: Vec::new(),
            blocks: Vec::new(),
            tool_errors: 0,
            footer_status: Some(FooterStatus::Thinking),
            continuation_note: None,
            pending_approval: None,
            notice: None,
            idle_timeout_minutes: None,
            session_id: None,
            thread_id: None,
            error: None,
            termination: None,
            input_tokens: 0,
            output_tokens: 0,
            finished: false,
        }
    }
}

impl RunView {
    /// A fresh running view (alias of [`RunView::default`]).
    pub fn new() -> Self {
        Self::default()
    }

    /// Fold one agent event into the state.
    pub fn apply(&mut self, event: &AgentEvent) {
        match event {
            AgentEvent::InteractionPending { .. } | AgentEvent::InteractionResolved { .. } => {}
            AgentEvent::System {
                session_id,
                thread_id,
                ..
            } => {
                if let Some(id) = session_id {
                    self.session_id = Some(id.clone());
                }
                if let Some(id) = thread_id {
                    self.thread_id = Some(id.clone());
                }
            }
            AgentEvent::Text { delta } => {
                self.answer.push_str(delta);
                match self.blocks.last_mut() {
                    Some(Block::Text {
                        content,
                        streaming: true,
                    }) => content.push_str(delta),
                    _ => self.blocks.push(Block::Text {
                        content: delta.clone(),
                        streaming: true,
                    }),
                }
                self.reasoning_active = false;
                self.footer_status = Some(FooterStatus::Streaming);
            }
            AgentEvent::Thinking { delta } => {
                self.reasoning.push_str(delta);
                self.reasoning_active = true;
                self.footer_status = Some(FooterStatus::Thinking);
            }
            AgentEvent::ToolUse { id, name, input } => {
                let index = self.tool_calls.len();
                self.tool_calls.push(ToolCall {
                    id: id.clone(),
                    name: name.clone(),
                    input: ToolInput::from_value(input),
                    status: ToolStatus::Running,
                    output: None,
                });
                self.close_streaming_text();
                self.blocks.push(Block::Tool(index));
                self.tools.push(tool_line(name, input));
                self.reasoning_active = false;
                self.footer_status = Some(FooterStatus::ToolRunning);
            }
            AgentEvent::ToolResult {
                id,
                output,
                is_error,
            } => {
                let status = if *is_error {
                    ToolStatus::Error
                } else {
                    ToolStatus::Done
                };
                if let Some(tool) = self.tool_calls.iter_mut().rev().find(|tool| tool.id == *id) {
                    tool.status = status;
                    tool.output = Some(truncate_text(output, TOOL_OUTPUT_STORE_MAX_CHARS));
                }
                if *is_error {
                    self.tool_errors += 1;
                }
            }
            AgentEvent::FinalText { content } => {
                self.final_answer = Some(content.clone());
                self.answer = content.clone();
                self.close_streaming_text();
                // The TS renderer keeps `finalText` out of `blocks` and only
                // renders streamed text. Folding it into the trailing text
                // block keeps a final-only agent visible instead of rendering
                // an empty "（未返回内容）" card. A final text that already
                // appears in an earlier block (the common protocol shape) is
                // not appended again.
                let already_displayed = self.blocks.iter().any(|block| {
                    matches!(block, Block::Text { content: existing, .. } if existing == content)
                });
                match self.blocks.last_mut() {
                    Some(Block::Text { content: block, .. }) => block.clone_from(content),
                    _ if already_displayed => {}
                    _ => self.blocks.push(Block::Text {
                        content: content.clone(),
                        streaming: false,
                    }),
                }
                self.reasoning_active = false;
            }
            AgentEvent::Usage {
                input_tokens,
                output_tokens,
                ..
            } => {
                self.input_tokens = input_tokens.unwrap_or(0);
                self.output_tokens = output_tokens.unwrap_or(0);
            }
            AgentEvent::Done {
                session_id,
                thread_id,
                termination_reason,
            } => {
                if let Some(id) = session_id {
                    self.session_id = Some(id.clone());
                }
                if let Some(id) = thread_id {
                    self.thread_id = Some(id.clone());
                }
                self.close_streaming_text();
                self.reasoning_active = false;
                self.footer_status = None;
                self.termination = Some(*termination_reason);
                self.finished = true;
            }
            AgentEvent::Error {
                message,
                termination_reason,
            } => {
                self.error = Some(message.clone());
                self.termination = Some(*termination_reason);
                self.footer_status = None;
                self.finished = true;
            }
            // Approval prompts are rendered as a separate card and tracked by
            // the run loop; they do not change the agent output view.
            AgentEvent::Notice { message } => {
                self.notice = Some(message.clone());
            }
            AgentEvent::PermissionRequest { .. }
            | AgentEvent::QuestionRequest { .. }
            | AgentEvent::PermissionCancelled { .. } => {}
        }
    }

    /// Mark a still-running view as interrupted.
    ///
    /// This is the cooperative-stop equivalent of the agent reporting
    /// `terminationReason: interrupted`: the partial answer is preserved and
    /// no error is recorded (an error would replace the answer in
    /// [`RunView::best_answer`] and render a "失败" card). A view that already
    /// reached a terminal state keeps that real terminal, mirroring the TS
    /// `markInterrupted` guard used by the bridge.
    pub fn mark_interrupted(&mut self) {
        if self.finished {
            return;
        }
        self.close_streaming_text();
        self.reasoning_active = false;
        self.footer_status = None;
        self.pending_approval = None;
        self.termination = Some(TerminationReason::Interrupted);
        self.finished = true;
    }

    /// Mark a still-running view as idle-timed-out after `minutes`.
    ///
    /// The partial answer is preserved (TS `markIdleTimeout`); the minutes are
    /// what the terminal notice reports.
    pub fn mark_idle_timeout(&mut self, minutes: u64) {
        if self.finished {
            return;
        }
        self.close_streaming_text();
        self.reasoning_active = false;
        self.footer_status = None;
        self.pending_approval = None;
        self.termination = Some(TerminationReason::Timeout);
        self.idle_timeout_minutes = Some(minutes);
        self.finished = true;
    }

    /// Close every streaming text block (a tool call or terminal ends it).
    fn close_streaming_text(&mut self) {
        for block in &mut self.blocks {
            if let Block::Text { streaming, .. } = block {
                *streaming = false;
            }
        }
    }

    /// The terminal state the card renders.
    pub fn terminal(&self) -> Terminal {
        match self.termination {
            Some(TerminationReason::Interrupted) => Terminal::Interrupted,
            Some(TerminationReason::Timeout) => Terminal::IdleTimeout,
            _ if self.error.is_some() => Terminal::Error,
            _ if self.finished => Terminal::Done,
            _ => Terminal::Running,
        }
    }

    /// Whether the run ended because the user stopped it.
    pub fn is_interrupted(&self) -> bool {
        self.termination == Some(TerminationReason::Interrupted)
    }

    /// The text to show as the answer.
    pub fn best_answer(&self) -> &str {
        if let Some(error) = &self.error {
            return error;
        }
        if let Some(final_answer) = &self.final_answer {
            return final_answer;
        }
        &self.answer
    }

    pub fn session_key(&self) -> Option<&str> {
        self.session_id.as_deref().or(self.thread_id.as_deref())
    }

    /// One-line status for the card footer.
    pub fn footer(&self, elapsed: Duration) -> String {
        let mut parts = Vec::new();
        parts.push(format!("{:.1}s", elapsed.as_secs_f64()));
        if self.input_tokens > 0 || self.output_tokens > 0 {
            parts.push(format!(
                "{} in / {} out",
                self.input_tokens, self.output_tokens
            ));
        }
        if !self.tools.is_empty() {
            parts.push(format!("{} tool call(s)", self.tools.len()));
        }
        if self.tool_errors > 0 {
            parts.push(format!("{} failed", self.tool_errors));
        }
        parts.join(" · ")
    }
}

fn tool_line(name: &str, input: &Value) -> String {
    let detail = input
        .get("command")
        .and_then(|v| v.as_str())
        .or_else(|| input.get("path").and_then(|v| v.as_str()))
        .or_else(|| input.get("file_path").and_then(|v| v.as_str()))
        .unwrap_or_default();
    if detail.is_empty() {
        name.to_string()
    } else {
        format!("{name}: {}", truncate_text(detail, 80))
    }
}

pub const TOOL_HEADER_SUMMARY_MAX_CHARS: usize = 80;
/// Per-tool header line (TS `toolHeaderText`).
///
/// Public because the COT publisher reuses it for `brief` tool titles
/// (TS `cotBriefToolTitle`) before stripping the `**` markers.
pub fn tool_header_text(tool: &ToolCall) -> String {
    let icon = match tool.status {
        ToolStatus::Done => "✅",
        ToolStatus::Error => "❌",
        ToolStatus::Running => "⏳",
    };
    let summary = summarize_tool_input(tool);
    if summary.is_empty() {
        format!("{icon} **{}**", tool.name)
    } else {
        format!("{icon} **{}** — {summary}", tool.name)
    }
}

fn summarize_tool_input(tool: &ToolCall) -> String {
    let pick = |key: &str, max: usize| -> String {
        let Some(value) = tool.input.get(key) else {
            return String::new();
        };
        let one_line = value.split_whitespace().collect::<Vec<_>>().join(" ");
        truncate_text(&one_line, max)
    };
    match tool.name.as_str() {
        "Bash" => pick("command", TOOL_HEADER_SUMMARY_MAX_CHARS),
        "Read" | "Edit" | "Write" | "NotebookEdit" => {
            pick("file_path", TOOL_HEADER_SUMMARY_MAX_CHARS)
        }
        "Grep" => {
            let pattern = pick("pattern", 40);
            let path = pick("path", 30);
            if path.is_empty() {
                pattern
            } else {
                format!("{pattern} in {path}")
            }
        }
        "Glob" => pick("pattern", TOOL_HEADER_SUMMARY_MAX_CHARS),
        "WebFetch" => pick("url", TOOL_HEADER_SUMMARY_MAX_CHARS),
        "WebSearch" => pick("query", 60),
        "Agent" | "Task" => {
            let description = pick("description", TOOL_HEADER_SUMMARY_MAX_CHARS);
            if description.is_empty() {
                pick("subagent_type", TOOL_HEADER_SUMMARY_MAX_CHARS)
            } else {
                description
            }
        }
        _ => ["command", "file_path", "path", "query"]
            .iter()
            .map(|key| pick(key, TOOL_HEADER_SUMMARY_MAX_CHARS))
            .find(|value| !value.is_empty())
            .unwrap_or_default(),
    }
}
