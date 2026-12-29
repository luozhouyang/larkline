//! ACP `session/update` translation into larkline's agent event stream.
//!
//! `AcpTranslator` keeps the per-session state the bridge renderer does not
//! need to know about (tool-call progress, context/cost baselines, cached
//! config options/commands/title, child-session prefixes) and emits the same
//! [`AgentEvent`] variants the Claude and Codex translators emit.
//!
//! It is deliberately pure: no tokio, no process, no bridge dependency.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::event_context::truncate_chars;
use larkline_i18n::{DisplayLocale, Localizer};
use larkline_kernel::domain::AgentError;
use larkline_kernel::domain::agent_event::{AgentEvent, ToolInfo, ToolResult, UsageInfo};

const METHOD_SESSION_UPDATE: &str = "session/update";

/// `session/update` discriminators emitted by ACP agents.
pub mod session_update_kind {
    pub const AGENT_MESSAGE_CHUNK: &str = "agent_message_chunk";
    pub const AGENT_THOUGHT_CHUNK: &str = "agent_thought_chunk";
    pub const TOOL_CALL: &str = "tool_call";
    pub const TOOL_CALL_UPDATE: &str = "tool_call_update";
    pub const USAGE_UPDATE: &str = "usage_update";
    pub const CONFIG_OPTION_UPDATE: &str = "config_option_update";
    pub const AVAILABLE_COMMANDS_UPDATE: &str = "available_commands_update";
    pub const SESSION_INFO_UPDATE: &str = "session_info_update";
    pub const CURRENT_MODE_UPDATE: &str = "current_mode_update";
    pub const PLAN: &str = "plan";
}

/// Minimal helper matching OpenCode's `configOptions` array entries. The
/// canonical wire type is the SDK `SessionConfigOption`; the bridge's
/// translator caches this permissive shape so unknown/future fields still
/// render and old cached updates remain comparable.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConfigOptionChoice {
    #[serde(default)]
    pub value: String,
    #[serde(default)]
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConfigOption {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
    #[serde(rename = "type", default, skip_serializing_if = "Option::is_none")]
    pub option_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_value: Option<Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<ConfigOptionChoice>,
}

impl ConfigOption {
    pub fn current_string(&self) -> Option<&str> {
        self.current_value.as_ref().and_then(Value::as_str)
    }
}

/// Prompt-response usage helper accepting OpenCode's camel/snake-case aliases.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PromptUsage {
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        alias = "input_tokens",
        alias = "promptTokens",
        alias = "prompt_tokens"
    )]
    pub input_tokens: Option<u64>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        alias = "output_tokens",
        alias = "completionTokens",
        alias = "completion_tokens"
    )]
    pub output_tokens: Option<u64>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        alias = "cached_read_tokens",
        alias = "cachedReadTokens",
        alias = "cacheReadTokens"
    )]
    pub cached_input_tokens: Option<u64>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        alias = "reasoning_tokens",
        alias = "reasoningTokens",
        alias = "thought_tokens",
        alias = "thoughtTokens"
    )]
    pub reasoning_output_tokens: Option<u64>,
}

/// Per-field tool input cap (matches the bridge renderer's `BODY_FIELD_MAX`).
pub const TOOL_INPUT_FIELD_MAX_CHARS: usize = 600;
/// Tool output cap (matches the bridge renderer's `OUTPUT_MAX`).
pub const TOOL_OUTPUT_MAX_CHARS: usize = 1_200;
/// Cumulative tool-body cap (matches the bridge renderer's `BODY_TOTAL_MAX`).
pub const TOOL_BODY_TOTAL_MAX_CHARS: usize = 2_500;
/// Terminal error message cap (matches the Claude/Codex translators).
pub const ERROR_MESSAGE_MAX_CHARS: usize = 4_096;

/// OpenCode `_meta` key marking a notification from a child/subagent session.
pub const CHILD_SESSION_META_KEY: &str = "opencode/child-session";
/// OpenCode `_meta` key carrying retry metadata.
pub const RETRY_META_KEY: &str = "opencode/retry";
/// OpenCode `_meta` key carrying compaction metadata.
pub const COMPACTION_META_KEY: &str = "opencode/compaction";

/// The terminal outcome of a `session/prompt` response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AcpPromptTermination {
    /// `stopReason == "end_turn"`.
    EndTurn,
    /// `stopReason == "cancelled"`.
    Cancelled,
    /// Any other stop reason (or missing): a terminal failure with a
    /// human-readable reason.
    Failed(String),
}

impl AcpPromptTermination {
    pub fn from_stop_reason(reason: &str, locale: Localizer) -> Self {
        match reason {
            "end_turn" => Self::EndTurn,
            "cancelled" | "canceled" => Self::Cancelled,
            "max_tokens" => Self::Failed(locale.t("agent.acp.stop.max_tokens", &[])),
            "max_turn_requests" => Self::Failed(locale.t("agent.acp.stop.max_turn_requests", &[])),
            "refusal" => Self::Failed(locale.t("agent.acp.stop.refusal", &[])),
            "" => Self::Failed(locale.t("agent.acp.stop.missing_reason", &[])),
            other => Self::Failed(larkline_i18n::tr!(
                locale,
                "agent.acp.stop.unexpected",
                other = other
            )),
        }
    }

    pub fn is_error(&self) -> bool {
        matches!(self, Self::Failed(_))
    }

    pub fn message(&self) -> Option<&str> {
        match self {
            Self::Failed(message) => Some(message),
            _ => None,
        }
    }

    /// Convert into the corresponding terminal unified [`AgentEvent`].
    pub fn terminal_event(&self) -> AgentEvent {
        match self {
            Self::EndTurn => AgentEvent::TurnCompleted,
            Self::Cancelled => AgentEvent::TurnCancelled,
            Self::Failed(message) => AgentEvent::TurnFailed {
                error: AgentError::new(clip_error_message(message)),
            },
        }
    }
}

#[derive(Debug, Clone, Default)]
struct ToolCallState {
    title: Option<String>,
    kind: Option<String>,
    status: Option<String>,
    locations: Option<Value>,
    content: Option<Value>,
    raw_input: Option<Value>,
    raw_output: Option<Value>,
    child_title: Option<String>,
    started: bool,
    result_emitted: bool,
}

#[derive(Debug, Clone)]
struct ChildSessionInfo {
    label: Option<String>,
}

/// Stateful translator for one ACP session/run.
#[derive(Debug, Clone, Default)]
pub struct AcpTranslator {
    session_id: Option<String>,
    terminal: bool,
    tools: HashMap<String, ToolCallState>,
    context_used: Option<u64>,
    context_size: Option<u64>,
    last_input_total: Option<u64>,
    last_output_total: Option<u64>,
    last_cached_total: Option<u64>,
    last_reasoning_total: Option<u64>,
    accumulated_cost_usd: Option<f64>,
    title: Option<String>,
    config_options: Vec<ConfigOption>,
    available_commands: Vec<Value>,
    current_mode_id: Option<String>,
    retry_info: Option<Value>,
    compaction_info: Option<Value>,
    last_plan: Option<Value>,
    unknown_updates: u32,
    ignored_other_sessions: u32,
    malformed_updates: u32,
    child_updates_seen: u32,
    localizer: Localizer,
}

impl AcpTranslator {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_locale(mut self, display_locale: DisplayLocale) -> Self {
        self.localizer = Localizer::new(display_locale);
        self
    }

    pub fn localizer(&self) -> Localizer {
        self.localizer
    }

    /// Bind the translator to one parent ACP session. Notifications from
    /// other non-child sessions are ignored and counted.
    pub fn for_session(session_id: impl Into<String>) -> Self {
        Self {
            session_id: Some(session_id.into()),
            ..Self::default()
        }
    }

    pub fn set_session_id(&mut self, session_id: impl Into<String>) {
        self.session_id = Some(session_id.into());
    }

    pub fn session_id(&self) -> Option<&str> {
        self.session_id.as_deref()
    }

    /// Prepare the translator for a new prompt on the same ACP session.
    ///
    /// Session-scoped state (session id, config options, cumulative usage
    /// baselines and informational metadata) is retained; per-turn terminal
    /// state and tool-call lifecycle entries are reset.
    pub fn begin_turn(&mut self) {
        self.terminal = false;
        self.tools.clear();
    }

    /// Translate one `session/update` notification. Accepts any of:
    ///
    /// * the full JSON-RPC notification `{ method, params: { sessionId, update } }`
    /// * its `params` object `{ sessionId, update }`
    /// * a bare update object `{ sessionUpdate, ... }`
    pub fn translate(&mut self, raw: &Value) -> Vec<AgentEvent> {
        if self.terminal {
            return Vec::new();
        }
        let Some(obj) = raw.as_object() else {
            self.malformed_updates += 1;
            return Vec::new();
        };

        let (session_id, outer_meta, update_value): (Option<String>, Option<Value>, Value) =
            if let Some(method) = obj.get("method") {
                if method.as_str() != Some(METHOD_SESSION_UPDATE) {
                    return Vec::new();
                }
                let Some(params) = obj.get("params").and_then(Value::as_object) else {
                    self.malformed_updates += 1;
                    return Vec::new();
                };
                let Some(update) = params.get("update").filter(|value| value.is_object()) else {
                    self.malformed_updates += 1;
                    return Vec::new();
                };
                (
                    string_field(params, "sessionId")
                        .or_else(|| string_field(params, "session_id")),
                    params.get("_meta").filter(|v| !v.is_null()).cloned(),
                    update.clone(),
                )
            } else if obj.get("update").is_some_and(Value::is_object) {
                // params-shaped object without the JSON-RPC envelope.
                (
                    string_field(obj, "sessionId").or_else(|| string_field(obj, "session_id")),
                    obj.get("_meta").filter(|v| !v.is_null()).cloned(),
                    obj.get("update").cloned().unwrap_or(Value::Null),
                )
            } else if obj.contains_key("sessionUpdate") {
                (
                    string_field(obj, "sessionId").or_else(|| string_field(obj, "session_id")),
                    obj.get("_meta").filter(|v| !v.is_null()).cloned(),
                    raw.clone(),
                )
            } else {
                self.malformed_updates += 1;
                return Vec::new();
            };

        let Some(update_obj) = update_value.as_object() else {
            self.malformed_updates += 1;
            return Vec::new();
        };
        let update_meta = update_obj.get("_meta").filter(|v| !v.is_null());

        // Child-session notifications are flattened into the parent run even
        // when their own sessionId differs.
        let child = child_session_from_meta(update_meta)
            .or_else(|| child_session_from_meta(outer_meta.as_ref()));
        let is_child = child.is_some();

        if let (Some(expected), Some(actual)) = (self.session_id.as_deref(), session_id.as_deref())
            && expected != actual
            && !is_child
        {
            self.ignored_other_sessions += 1;
            return Vec::new();
        }
        if self.session_id.is_none()
            && let Some(actual) = session_id.clone()
        {
            self.session_id = Some(actual.clone());
        }

        if is_child {
            self.child_updates_seen += 1;
        }
        if let Some(meta) = outer_meta.as_ref() {
            self.capture_meta(meta);
        }
        if let Some(meta) = update_meta {
            self.capture_meta(meta);
        }

        let session_key = session_id
            .clone()
            .or_else(|| self.session_id.clone())
            .unwrap_or_default();

        let mut out = Vec::new();
        let Some(kind) = string_field(update_obj, "sessionUpdate") else {
            self.malformed_updates += 1;
            return out;
        };
        match kind.as_str() {
            session_update_kind::AGENT_MESSAGE_CHUNK => {
                if let Some(delta) = extract_content_text(update_obj.get("content")) {
                    out.push(AgentEvent::TextDelta {
                        message_id: None,
                        text: delta,
                    });
                }
            }
            session_update_kind::AGENT_THOUGHT_CHUNK => {
                if let Some(delta) = extract_content_text(update_obj.get("content")) {
                    out.push(AgentEvent::ThinkingDelta {
                        message_id: None,
                        text: delta,
                    });
                }
            }
            session_update_kind::TOOL_CALL => {
                self.on_tool_call(update_obj, &session_key, child.as_ref(), &mut out);
            }
            session_update_kind::TOOL_CALL_UPDATE => {
                self.on_tool_call_update(update_obj, &session_key, child.as_ref(), &mut out);
            }
            session_update_kind::USAGE_UPDATE => {
                out.extend(self.on_usage_update(update_obj));
            }
            session_update_kind::CONFIG_OPTION_UPDATE => {
                if let Some(value) = update_obj
                    .get("configOptions")
                    .or_else(|| update_obj.get("config_options"))
                {
                    self.set_config_options_from_value(value);
                }
            }
            session_update_kind::AVAILABLE_COMMANDS_UPDATE => {
                if let Some(commands) = update_obj
                    .get("availableCommands")
                    .or_else(|| update_obj.get("available_commands"))
                    .and_then(Value::as_array)
                {
                    self.available_commands = commands.clone();
                }
            }
            session_update_kind::SESSION_INFO_UPDATE => {
                if let Some(title) = update_obj.get("title") {
                    match title {
                        Value::Null => self.title = None,
                        Value::String(title) => self.title = Some(title.clone()),
                        _ => {}
                    }
                }
            }
            session_update_kind::CURRENT_MODE_UPDATE => {
                if let Some(mode) = string_field(update_obj, "currentModeId")
                    .or_else(|| string_field(update_obj, "current_mode_id"))
                {
                    self.current_mode_id = Some(mode);
                }
            }
            session_update_kind::PLAN => {
                // MVP: keep the raw payload for a future COT plan view but do
                // not render plan text into the answer.
                self.last_plan = Some(update_value.clone());
            }
            other => {
                self.unknown_updates += 1;
                tracing::debug!(update = other, "unknown ACP session update ignored");
            }
        }
        out
    }

    /// Translate a `session/prompt` success result: emit usage (if present),
    /// then the terminal Done/Error event. Cost from the prompt result is
    /// intentionally ignored because `usage_update` deltas own cost.
    pub fn finish_prompt(&mut self, result: &Value) -> Vec<AgentEvent> {
        if self.terminal {
            return Vec::new();
        }
        let mut events = Vec::new();
        let stop_reason = match result.as_object() {
            Some(obj) => {
                if let Some(usage_event) = prompt_usage_event(obj.get("usage")) {
                    events.push(usage_event);
                }
                string_field(obj, "stopReason")
                    .or_else(|| string_field(obj, "stop_reason"))
                    .unwrap_or_default()
            }
            None => String::new(),
        };
        self.terminal = true;
        let termination = AcpPromptTermination::from_stop_reason(&stop_reason, self.localizer);
        events.push(termination.terminal_event());
        events
    }

    /// Translate a JSON-RPC error returned by `session/prompt`.
    pub fn fail_with_error(&mut self, error: &Value) -> Vec<AgentEvent> {
        if self.terminal {
            return Vec::new();
        }
        self.terminal = true;
        vec![AgentEvent::TurnFailed {
            error: AgentError::new(format_acp_error(error, self.localizer)),
        }]
    }

    /// Alias used by adapters that name the prompt terminal path explicitly.
    pub fn fail_prompt_with_error(&mut self, error: &Value) -> Vec<AgentEvent> {
        self.fail_with_error(error)
    }

    /// Emit a terminal failure with an arbitrary message.
    pub fn fail(&mut self, message: &str) -> Vec<AgentEvent> {
        if self.terminal {
            return Vec::new();
        }
        self.terminal = true;
        vec![AgentEvent::TurnFailed {
            error: AgentError::new(clip_error_message(message)),
        }]
    }

    pub fn terminal_emitted(&self) -> bool {
        self.terminal
    }

    pub fn unknown_updates(&self) -> u32 {
        self.unknown_updates
    }

    pub fn ignored_other_sessions(&self) -> u32 {
        self.ignored_other_sessions
    }

    pub fn malformed_updates(&self) -> u32 {
        self.malformed_updates
    }

    pub fn child_updates_seen(&self) -> u32 {
        self.child_updates_seen
    }

    pub fn context_used(&self) -> Option<u64> {
        self.context_used
    }

    pub fn context_size(&self) -> Option<u64> {
        self.context_size
    }

    pub fn accumulated_cost_usd(&self) -> Option<f64> {
        self.accumulated_cost_usd
    }

    pub fn total_cost_usd(&self) -> Option<f64> {
        self.accumulated_cost_usd
    }

    pub fn title(&self) -> Option<&str> {
        self.title.as_deref()
    }

    pub fn config_options(&self) -> &[ConfigOption] {
        &self.config_options
    }

    pub fn set_config_options(&mut self, options: Vec<ConfigOption>) {
        self.config_options = options;
    }

    /// Parse an array of config options (from `session/new` or an update).
    pub fn set_config_options_from_value(&mut self, value: &Value) {
        if let Some(items) = value.as_array() {
            self.config_options = items
                .iter()
                .filter_map(|item| serde_json::from_value::<ConfigOption>(item.clone()).ok())
                .collect();
        }
    }

    /// Apply `configOptions` from a `session/new|load|resume|fork` result.
    pub fn apply_session_result_config_options(&mut self, result: &Value) {
        if let Some(value) = result
            .get("configOptions")
            .or_else(|| result.get("config_options"))
        {
            self.set_config_options_from_value(value);
        }
    }

    pub fn available_commands(&self) -> &[Value] {
        &self.available_commands
    }

    pub fn current_mode_id(&self) -> Option<&str> {
        self.current_mode_id.as_deref()
    }

    pub fn set_current_mode(&mut self, mode: impl Into<String>) {
        self.current_mode_id = Some(mode.into());
    }

    pub fn retry_info(&self) -> Option<&Value> {
        self.retry_info.as_ref()
    }

    pub fn compaction_info(&self) -> Option<&Value> {
        self.compaction_info.as_ref()
    }

    pub fn last_plan(&self) -> Option<&Value> {
        self.last_plan.as_ref()
    }

    fn capture_meta(&mut self, meta: &Value) {
        let Some(obj) = meta.as_object() else {
            return;
        };
        if let Some(value) = obj.get(RETRY_META_KEY).filter(|v| !v.is_null()) {
            self.retry_info = Some(value.clone());
        }
        if let Some(value) = obj.get(COMPACTION_META_KEY).filter(|v| !v.is_null()) {
            self.compaction_info = Some(value.clone());
        }
    }

    fn on_tool_call(
        &mut self,
        obj: &Map<String, Value>,
        session_key: &str,
        child: Option<&ChildSessionInfo>,
        out: &mut Vec<AgentEvent>,
    ) {
        let Some(id) = string_field(obj, "toolCallId") else {
            self.malformed_updates += 1;
            return;
        };
        let key = tool_key(session_key, &id);
        let state = self.tools.entry(key).or_default();
        merge_tool_fields(state, obj, child);
        if !state.started {
            state.started = true;
            out.push(tool_use_event(&id, state));
        }
    }

    fn on_tool_call_update(
        &mut self,
        obj: &Map<String, Value>,
        session_key: &str,
        child: Option<&ChildSessionInfo>,
        out: &mut Vec<AgentEvent>,
    ) {
        let Some(id) = string_field(obj, "toolCallId") else {
            self.malformed_updates += 1;
            return;
        };
        let key = tool_key(session_key, &id);
        let state = self.tools.entry(key).or_default();
        merge_tool_fields(state, obj, child);

        if !state.started {
            state.started = true;
            out.push(tool_use_event(&id, state));
        }

        let status = state.status.as_deref().unwrap_or("").to_ascii_lowercase();
        let is_completed = status == "completed";
        let is_failed = status == "failed" || status == "error";
        if (is_completed || is_failed) && !state.result_emitted {
            state.result_emitted = true;
            out.push(AgentEvent::ToolCompleted {
                tool_call_id: id,
                result: ToolResult::text(build_tool_output(state), is_failed),
            });
        }
    }

    fn on_usage_update(&mut self, obj: &Map<String, Value>) -> Vec<AgentEvent> {
        let used = u64_field_any(obj, &["used", "contextUsed", "context_used"]);
        let size = u64_field_any(obj, &["size", "contextSize", "context_size"]);
        if let Some(used) = used {
            self.context_used = Some(used);
        }
        if let Some(size) = size {
            self.context_size = Some(size);
        }

        let cost_total =
            parse_cost(obj.get("cost")).or_else(|| f64_field_any(obj, &["costUsd", "cost_usd"]));

        let input_total = u64_field_any(obj, &["inputTokens", "input_tokens"]).or(used);
        let output_total = u64_field_any(obj, &["outputTokens", "output_tokens"]);
        let cached_total = u64_field_any(
            obj,
            &[
                "cachedInputTokens",
                "cached_input_tokens",
                "cachedReadTokens",
                "cacheReadTokens",
            ],
        );
        let reasoning_total = u64_field_any(
            obj,
            &[
                "reasoningOutputTokens",
                "reasoning_output_tokens",
                "reasoningTokens",
            ],
        );

        let input_delta = positive_delta_u64(input_total, &mut self.last_input_total);
        let output_delta = positive_delta_u64(output_total, &mut self.last_output_total);
        let cached_delta = positive_delta_u64(cached_total, &mut self.last_cached_total);
        let reasoning_delta = positive_delta_u64(reasoning_total, &mut self.last_reasoning_total);

        let cost_delta = cost_total.and_then(|total| {
            let previous = self.accumulated_cost_usd.unwrap_or(0.0);
            if total >= previous {
                self.accumulated_cost_usd = Some(total);
                let delta = total - previous;
                (delta > 0.0).then_some(delta)
            } else {
                // Cumulative total regressed (provider reset): keep the high
                // watermark and do not emit a negative cost.
                None
            }
        });

        if input_delta.is_none()
            && output_delta.is_none()
            && cached_delta.is_none()
            && reasoning_delta.is_none()
            && cost_delta.is_none()
        {
            return Vec::new();
        }
        vec![AgentEvent::UsageUpdated {
            usage: UsageInfo {
                input_tokens: input_delta,
                output_tokens: output_delta,
                cached_input_tokens: cached_delta,
                reasoning_output_tokens: reasoning_delta,
                cost_usd: cost_delta,
            },
        }]
    }
}

fn tool_key(session_key: &str, tool_call_id: &str) -> String {
    format!("{session_key}{tool_call_id}")
}

fn merge_tool_fields(
    state: &mut ToolCallState,
    obj: &Map<String, Value>,
    child: Option<&ChildSessionInfo>,
) {
    if let Some(title) = string_field(obj, "title") {
        state.title = Some(title);
    }
    if let Some(kind) = string_field(obj, "kind") {
        state.kind = Some(kind);
    }
    if let Some(status) = string_field(obj, "status") {
        state.status = Some(status);
    }
    if let Some(locations) = obj.get("locations").filter(|v| v.is_array()) {
        state.locations = Some(locations.clone());
    }
    if let Some(content) = obj.get("content").filter(|v| v.is_array()) {
        state.content = Some(content.clone());
    }
    if let Some(raw) = obj.get("rawInput").filter(|v| !v.is_null()) {
        state.raw_input = Some(raw.clone());
    }
    if let Some(raw) = obj.get("rawOutput").filter(|v| !v.is_null()) {
        state.raw_output = Some(raw.clone());
    }
    if let Some(label) = child.and_then(|child| child.label.as_ref()) {
        state.child_title = Some(label.clone());
    }
}

fn tool_use_event(id: &str, state: &ToolCallState) -> AgentEvent {
    let base_name = tool_display_name(state);
    let name = apply_child_prefix(state.child_title.as_deref(), &base_name);
    let name = sanitize_field(&name);

    let mut input = Map::new();
    if let Some(title) = state.title.as_deref() {
        input.insert(
            "title".to_string(),
            Value::String(sanitize_field(&apply_child_prefix(
                state.child_title.as_deref(),
                title,
            ))),
        );
    }
    if let Some(kind) = state.kind.as_deref() {
        input.insert("kind".to_string(), Value::String(sanitize_field(kind)));
    }
    if let Some(locations) = &state.locations {
        input.insert("locations".to_string(), locations.clone());
    }
    if let Some(raw_input) = &state.raw_input {
        input.insert("rawInput".to_string(), raw_input.clone());
    }

    let kind = state
        .kind
        .as_deref()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let raw = state.raw_input.as_ref();
    match kind.as_str() {
        "execute" => {
            if let Some(command) =
                raw_string_any(raw, &["command", "cmd"]).or_else(|| state.title.clone())
            {
                input.insert(
                    "command".to_string(),
                    Value::String(sanitize_field(&command)),
                );
            }
        }
        "read" | "edit" | "delete" | "move" => {
            if let Some(path) = first_location_path(state.locations.as_ref())
                .or_else(|| raw_string_any(raw, &["file_path", "filePath", "path"]))
            {
                input.insert(
                    "file_path".to_string(),
                    Value::String(sanitize_field(&path)),
                );
            }
        }
        "search" => {
            if let Some(pattern) = raw_string_any(raw, &["pattern"]) {
                input.insert(
                    "pattern".to_string(),
                    Value::String(sanitize_field(&pattern)),
                );
            }
            if let Some(query) = raw_string_any(raw, &["query"]) {
                input.insert("query".to_string(), Value::String(sanitize_field(&query)));
            }
        }
        "fetch" => {
            if let Some(url) = raw_string_any(raw, &["url"]) {
                input.insert("url".to_string(), Value::String(sanitize_field(&url)));
            }
            if let Some(query) = raw_string_any(raw, &["query"]) {
                input.insert("query".to_string(), Value::String(sanitize_field(&query)));
            }
        }
        _ => {}
    }

    let title = input
        .get("title")
        .and_then(Value::as_str)
        .map(str::to_string);
    let kind_value = input
        .get("kind")
        .and_then(Value::as_str)
        .map(str::to_string);
    let locations = state
        .locations
        .as_ref()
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
            tool_call_id: id.to_string(),
            name,
            title,
            kind: kind_value,
            input: Value::Object(input),
            locations,
        },
    }
}

fn tool_display_name(state: &ToolCallState) -> String {
    let kind = state
        .kind
        .as_deref()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    match kind.as_str() {
        "execute" => "Shell".to_string(),
        "read" => "Read".to_string(),
        "edit" => "Edit".to_string(),
        "delete" => "Delete".to_string(),
        "move" => "Move".to_string(),
        "search" => "Search".to_string(),
        "fetch" => "Fetch".to_string(),
        "think" => "Think".to_string(),
        "switch_mode" => "Switch Mode".to_string(),
        _ => state
            .title
            .as_deref()
            .map(str::trim)
            .filter(|title| !title.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| "Tool".to_string()),
    }
}

fn apply_child_prefix(child_title: Option<&str>, text: &str) -> String {
    match child_title.map(str::trim).filter(|title| !title.is_empty()) {
        Some(child) => format!("[{child}] {text}"),
        None => text.to_string(),
    }
}

fn sanitize_field(text: &str) -> String {
    truncate_chars(&mask_emails(text), TOOL_INPUT_FIELD_MAX_CHARS)
}

fn raw_string_any(raw: Option<&Value>, keys: &[&str]) -> Option<String> {
    let obj = raw?.as_object()?;
    for key in keys {
        if let Some(value) = obj.get(*key).and_then(Value::as_str)
            && !value.trim().is_empty()
        {
            return Some(value.to_string());
        }
    }
    None
}

fn first_location_path(locations: Option<&Value>) -> Option<String> {
    let first = locations?.as_array()?.first()?.as_object()?;
    first
        .get("path")
        .and_then(Value::as_str)
        .filter(|path| !path.trim().is_empty())
        .map(str::to_string)
}

fn build_tool_output(state: &ToolCallState) -> String {
    let mut pieces = Vec::new();
    if let Some(Value::Array(items)) = &state.content {
        for item in items {
            if let Some(text) = content_item_text(item)
                && !text.is_empty()
            {
                pieces.push(text);
            }
        }
    }
    if pieces.is_empty()
        && let Some(raw) = &state.raw_output
        && !raw.is_null()
    {
        let raw_text = match raw {
            Value::String(text) => text.clone(),
            other => serde_json::to_string(other).unwrap_or_default(),
        };
        if !raw_text.is_empty() {
            pieces.push(raw_text);
        }
    }
    let joined = pieces.join("\n\n");
    let masked = mask_emails(&joined);
    let bounded = truncate_chars(&masked, TOOL_BODY_TOTAL_MAX_CHARS);
    truncate_chars(&bounded, TOOL_OUTPUT_MAX_CHARS)
}

fn content_item_text(item: &Value) -> Option<String> {
    match item {
        Value::String(text) => (!text.is_empty()).then(|| text.clone()),
        Value::Array(items) => {
            let parts: Vec<String> = items.iter().filter_map(content_item_text).collect();
            if parts.is_empty() {
                None
            } else {
                Some(parts.join("\n\n"))
            }
        }
        Value::Object(obj) => match string_field(obj, "type").as_deref() {
            Some("content") => {
                if let Some(inner) = obj.get("content") {
                    content_item_text(inner)
                } else {
                    obj.get("text").and_then(content_item_text)
                }
            }
            Some("text") => string_field(obj, "text").filter(|text| !text.is_empty()),
            Some("diff") => Some(format_diff_block(obj)),
            Some("terminal") => string_field(obj, "output")
                .or_else(|| string_field(obj, "text"))
                .or_else(|| string_field(obj, "terminalOutput"))
                .or_else(|| {
                    obj.get("content").and_then(|value| match value {
                        Value::String(text) => Some(text.clone()),
                        _ => None,
                    })
                })
                .filter(|text| !text.is_empty()),
            _ => string_field(obj, "text").filter(|text| !text.is_empty()),
        },
        _ => None,
    }
}

fn format_diff_block(obj: &Map<String, Value>) -> String {
    let path = string_field(obj, "path")
        .or_else(|| string_field(obj, "filePath"))
        .or_else(|| string_field(obj, "file_path"))
        .unwrap_or_default();
    let old = string_field(obj, "oldText").or_else(|| string_field(obj, "old_text"));
    let new = string_field(obj, "newText").or_else(|| string_field(obj, "new_text"));
    format_diff(&path, old.as_deref(), new.as_deref())
}

fn format_diff(path: &str, old: Option<&str>, new: Option<&str>) -> String {
    let old_lines = old.map(split_diff_lines).unwrap_or_default();
    let new_lines = new.map(split_diff_lines).unwrap_or_default();

    let mut prefix = 0usize;
    while prefix < old_lines.len()
        && prefix < new_lines.len()
        && old_lines[prefix] == new_lines[prefix]
    {
        prefix += 1;
    }
    let mut suffix = 0usize;
    while suffix < old_lines.len().saturating_sub(prefix)
        && suffix < new_lines.len().saturating_sub(prefix)
        && old_lines[old_lines.len() - 1 - suffix] == new_lines[new_lines.len() - 1 - suffix]
    {
        suffix += 1;
    }
    let removed = old_lines.len() - prefix - suffix;
    let added = new_lines.len() - prefix - suffix;

    let header = if path.is_empty() {
        format!("(+{added} -{removed})")
    } else {
        format!("{path} (+{added} -{removed})")
    };
    let mut out = header;
    let mut budget = TOOL_BODY_TOTAL_MAX_CHARS.saturating_sub(out.chars().count());
    for line in &old_lines[prefix..old_lines.len() - suffix] {
        append_diff_line(&mut out, "-", line, &mut budget);
    }
    for line in &new_lines[prefix..new_lines.len() - suffix] {
        append_diff_line(&mut out, "+", line, &mut budget);
    }
    truncate_chars(&out, TOOL_BODY_TOTAL_MAX_CHARS)
}

fn split_diff_lines(text: &str) -> Vec<&str> {
    if text.is_empty() {
        Vec::new()
    } else {
        text.split('\n').collect()
    }
}

fn append_diff_line(out: &mut String, prefix: &str, line: &str, budget: &mut usize) {
    if *budget == 0 {
        return;
    }
    out.push('\n');
    *budget = budget.saturating_sub(1);
    for ch in prefix.chars().chain(line.chars()) {
        if *budget == 0 {
            out.push('…');
            return;
        }
        out.push(ch);
        *budget -= 1;
    }
}

fn extract_content_text(content: Option<&Value>) -> Option<String> {
    match content? {
        Value::String(text) => (!text.is_empty()).then(|| text.clone()),
        Value::Object(obj) => match string_field(obj, "type").as_deref() {
            Some("text") | None => string_field(obj, "text").filter(|text| !text.is_empty()),
            _ => None,
        },
        Value::Array(items) => {
            let mut combined = String::new();
            for item in items {
                if let Some(text) = extract_content_text(Some(item)) {
                    combined.push_str(&text);
                }
            }
            (!combined.is_empty()).then_some(combined)
        }
        _ => None,
    }
}

fn prompt_usage_event(value: Option<&Value>) -> Option<AgentEvent> {
    let value = value?;
    let usage: PromptUsage = serde_json::from_value(value.clone()).ok()?;
    if usage.input_tokens.is_none()
        && usage.output_tokens.is_none()
        && usage.cached_input_tokens.is_none()
        && usage.reasoning_output_tokens.is_none()
    {
        return None;
    }
    Some(AgentEvent::UsageUpdated {
        usage: UsageInfo {
            input_tokens: usage.input_tokens,
            output_tokens: usage.output_tokens,
            cached_input_tokens: usage.cached_input_tokens,
            reasoning_output_tokens: usage.reasoning_output_tokens,
            // Cost is accounted for by usage_update deltas; do not double count.
            cost_usd: None,
        },
    })
}

fn child_session_from_meta(meta: Option<&Value>) -> Option<ChildSessionInfo> {
    let meta = meta?.as_object()?;
    let value = meta.get(CHILD_SESSION_META_KEY)?;
    match value {
        Value::Null | Value::Bool(false) => None,
        Value::Bool(true) => Some(ChildSessionInfo { label: None }),
        Value::String(label) => {
            let label = label.trim();
            (!label.is_empty()).then(|| ChildSessionInfo {
                label: Some(label.to_string()),
            })
        }
        Value::Object(obj) => {
            let label = string_field(obj, "title")
                .or_else(|| string_field(obj, "name"))
                .or_else(|| string_field(obj, "label"))
                .or_else(|| string_field(obj, "id"))
                .or_else(|| string_field(obj, "sessionId"))
                .map(|label| label.trim().to_string())
                .filter(|label| !label.is_empty());
            Some(ChildSessionInfo { label })
        }
        _ => None,
    }
}

fn string_field(obj: &Map<String, Value>, key: &str) -> Option<String> {
    obj.get(key).and_then(Value::as_str).map(str::to_string)
}

fn u64_from_value(value: &Value) -> Option<u64> {
    value
        .as_u64()
        .or_else(|| {
            value
                .as_f64()
                .filter(|number| number.is_finite() && *number >= 0.0)
                .map(|number| number as u64)
        })
        .or_else(|| value.as_str().and_then(|text| text.parse::<u64>().ok()))
}

fn u64_field_any(obj: &Map<String, Value>, keys: &[&str]) -> Option<u64> {
    keys.iter()
        .find_map(|key| obj.get(*key).and_then(u64_from_value))
}

fn f64_field_any(obj: &Map<String, Value>, keys: &[&str]) -> Option<f64> {
    keys.iter().find_map(|key| {
        obj.get(*key).and_then(|value| {
            value
                .as_f64()
                .or_else(|| value.as_str().and_then(|text| text.parse::<f64>().ok()))
        })
    })
}

fn i64_field(obj: &Map<String, Value>, key: &str) -> Option<i64> {
    obj.get(key).and_then(|value| {
        value
            .as_i64()
            .or_else(|| value.as_u64().and_then(|number| i64::try_from(number).ok()))
            .or_else(|| value.as_f64().map(|number| number as i64))
            .or_else(|| value.as_str().and_then(|text| text.parse::<i64>().ok()))
    })
}

fn parse_cost(value: Option<&Value>) -> Option<f64> {
    match value? {
        Value::Number(number) => number.as_f64(),
        Value::String(text) => text.parse::<f64>().ok(),
        Value::Object(obj) => obj
            .get("amount")
            .and_then(|value| value.as_f64())
            .or_else(|| obj.get("usd").and_then(Value::as_f64))
            .or_else(|| obj.get("value").and_then(Value::as_f64)),
        _ => None,
    }
}

fn positive_delta_u64(current: Option<u64>, previous: &mut Option<u64>) -> Option<u64> {
    let current = current?;
    let old = previous.unwrap_or(0);
    *previous = Some(current);
    let delta = current.saturating_sub(old);
    (delta > 0).then_some(delta)
}

fn value_plain_string(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        Value::Bool(flag) => Some(flag.to_string()),
        _ => None,
    }
}

fn clip_error_message(message: &str) -> String {
    truncate_chars(&mask_emails(message), ERROR_MESSAGE_MAX_CHARS)
}

/// Build a terminal error event from an ACP JSON-RPC error object.
pub fn acp_error_event(error: &Value, locale: Localizer) -> AgentEvent {
    AgentEvent::TurnFailed {
        error: AgentError::new(format_acp_error(error, locale)),
    }
}

/// Format a JSON-RPC/ACP error into a readable, truncated message.
pub fn format_acp_error(error: &Value, locale: Localizer) -> String {
    let obj = error
        .get("error")
        .and_then(Value::as_object)
        .or_else(|| error.as_object());
    let Some(obj) = obj else {
        return clip_error_message(&error.to_string());
    };

    let message = string_field(obj, "message").unwrap_or_default();
    let code = obj.get("code").and_then(Value::as_i64).or_else(|| {
        obj.get("code")
            .and_then(Value::as_u64)
            .and_then(|number| i64::try_from(number).ok())
    });
    let data = obj.get("data");
    let data_obj = data.and_then(Value::as_object);

    let error_name = string_field(obj, "errorName")
        .or_else(|| string_field(obj, "error_name"))
        .or_else(|| data_obj.and_then(|data| string_field(data, "errorName")))
        .or_else(|| data_obj.and_then(|data| string_field(data, "error_name")))
        .or_else(|| {
            data.and_then(Value::as_str)
                .filter(|value| value.eq_ignore_ascii_case("auth_required"))
                .map(str::to_string)
        });
    let status = data_obj
        .and_then(|data| data.get("status"))
        .or_else(|| obj.get("status"))
        .and_then(value_plain_string);
    let retry_after_ms = data_obj
        .and_then(|data| {
            i64_field(data, "retryAfterMs").or_else(|| i64_field(data, "retry_after_ms"))
        })
        .or_else(|| i64_field(obj, "retryAfterMs"))
        .or_else(|| i64_field(obj, "retry_after_ms"));

    let lower_name = error_name.as_deref().unwrap_or("").to_ascii_lowercase();
    let lower_message = message.to_ascii_lowercase();
    let lower_data = data
        .map(|value| value.to_string().to_ascii_lowercase())
        .unwrap_or_default();
    let auth_required = lower_name.contains("auth_required")
        || lower_name.contains("authentication_required")
        || lower_message.contains("auth_required")
        || lower_message.contains("authentication required")
        || lower_message.contains("not authenticated")
        || lower_message.contains("unauthorized")
        || lower_data.contains("auth_required")
        || lower_data.contains("unauthorized")
        || code == Some(-32000);
    if auth_required {
        return clip_error_message(&locale.t("agent.acp.error.auth_required", &[]));
    }

    let mut extras = Vec::new();
    if let Some(name) = error_name.as_deref().filter(|name| !name.is_empty()) {
        extras.push(format!("errorName={name}"));
    }
    if let Some(status) = status.as_deref().filter(|status| !status.is_empty()) {
        extras.push(format!("status={status}"));
    }
    if let Some(ms) = retry_after_ms {
        let seconds = if ms <= 0 {
            0
        } else {
            ((ms as u64).saturating_add(999)) / 1000
        };
        extras.push(larkline_i18n::tr!(
            locale,
            "agent.acp.error.retry_after",
            seconds = seconds
        ));
    }

    let message = mask_emails(message.trim());
    let request_failed = || locale.t("agent.acp.error.request_failed", &[]);
    let mut text = if extras.is_empty() {
        if !message.is_empty() {
            message
        } else if let Some(code) = code {
            larkline_i18n::tr!(locale, "agent.acp.error.json_rpc", code = code)
        } else {
            request_failed()
        }
    } else {
        let base = if message.is_empty() {
            request_failed()
        } else {
            message
        };
        let separator = locale.t("agent.acp.extras_separator", &[]);
        larkline_i18n::tr!(
            locale,
            "agent.acp.error.with_extras",
            base = base,
            extras = extras.join(&separator)
        )
    };

    // Keep error messages bounded even when the provider includes a huge body.
    if text.is_empty() {
        text = request_failed();
    }
    clip_error_message(&text)
}

// Exact port of the bridge's email masking contract (`maskEmails`): a raw
// `local@domain.tld` becomes `local[at]domain.tld`. Kept private to the agent
// crate so tool output/error previews never depend on the bridge.
pub fn mask_emails(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;

    while i < bytes.len() {
        if is_local_byte(bytes[i]) {
            let run_start = i;
            while i < bytes.len() && is_local_byte(bytes[i]) {
                i += 1;
            }
            if i < bytes.len()
                && bytes[i] == b'@'
                && let Some(end) = match_domain(bytes, i + 1)
            {
                out.push_str(&text[run_start..i]);
                out.push_str("[at]");
                out.push_str(&text[i + 1..end]);
                i = end;
                continue;
            }
            out.push_str(&text[run_start..i]);
            continue;
        }

        let ch = text[i..]
            .chars()
            .next()
            .expect("index is at a character boundary");
        out.push(ch);
        i += ch.len_utf8();
    }

    out
}

fn is_local_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'%' | b'+' | b'-')
}

fn is_domain_label_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'-'
}

fn match_domain(bytes: &[u8], start: usize) -> Option<usize> {
    let mut candidates = Vec::new();
    let mut cursor = start;

    loop {
        let label_start = cursor;
        while cursor < bytes.len() && is_domain_label_byte(bytes[cursor]) {
            cursor += 1;
        }
        if cursor == label_start || cursor >= bytes.len() || bytes[cursor] != b'.' {
            break;
        }
        cursor += 1;
        candidates.push(cursor);
    }

    for &tld_start in candidates.iter().rev() {
        let mut end = tld_start;
        while end < bytes.len() && bytes[end].is_ascii_alphabetic() {
            end += 1;
        }
        if end - tld_start >= 2 {
            return Some(end);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use larkline_kernel::domain::agent_event::ContentBlock;
    use serde_json::json;

    fn update(session_id: &str, update: Value) -> Value {
        json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": session_id,
                "update": update
            }
        })
    }

    #[test]
    fn text_and_thinking_chunks_become_unified_deltas() {
        let mut translator = AcpTranslator::new();
        let events = translator.translate(&update(
            "ses-1",
            json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "hello" }
            }),
        ));
        assert!(matches!(
            events.as_slice(),
            [AgentEvent::TextDelta { text, .. }] if text == "hello"
        ));
        let events = translator.translate(&update(
            "ses-1",
            json!({
                "sessionUpdate": "agent_thought_chunk",
                "content": { "type": "text", "text": "thinking" }
            }),
        ));
        assert!(matches!(
            events.as_slice(),
            [AgentEvent::ThinkingDelta { text, .. }] if text == "thinking"
        ));
    }

    #[test]
    fn tool_lifecycle_maps_to_unified_tool_events() {
        let mut translator = AcpTranslator::new();
        let events = translator.translate(&update(
            "ses-1",
            json!({
                "sessionUpdate": "tool_call",
                "toolCallId": "call-1",
                "title": "Read file",
                "kind": "read",
                "rawInput": { "path": "a.rs" },
                "locations": [{ "path": "a.rs" }]
            }),
        ));
        let tool = match events.as_slice() {
            [AgentEvent::ToolStarted { tool }] => tool,
            other => panic!("unexpected events: {other:?}"),
        };
        assert_eq!(tool.tool_call_id, "call-1");
        assert_eq!(tool.name, "Read");
        assert_eq!(tool.title.as_deref(), Some("Read file"));
        assert_eq!(tool.kind.as_deref(), Some("read"));
        assert_eq!(tool.locations, vec!["a.rs".to_string()]);

        let events = translator.translate(&update(
            "ses-1",
            json!({
                "sessionUpdate": "tool_call_update",
                "toolCallId": "call-1",
                "status": "completed",
                "content": [{ "type": "text", "text": "done" }]
            }),
        ));
        assert!(matches!(
            events.as_slice(),
            [AgentEvent::ToolCompleted { tool_call_id, result }]
                if tool_call_id == "call-1"
                    && !result.is_error
                    && matches!(result.content.as_slice(), [ContentBlock::Text { text }] if text == "done")
        ));
    }

    #[test]
    fn usage_updates_emit_unified_usage() {
        let mut translator = AcpTranslator::new();
        let events = translator.translate(&update(
            "ses-1",
            json!({
                "sessionUpdate": "usage_update",
                "used": 10,
                "size": 100,
                "inputTokens": 3,
                "outputTokens": 4,
                "cost": 0.5
            }),
        ));
        assert!(matches!(
            events.as_slice(),
            [AgentEvent::UsageUpdated { usage }]
                if usage.input_tokens == Some(3)
                    && usage.output_tokens == Some(4)
                    && usage.cost_usd == Some(0.5)
        ));
    }

    #[test]
    fn prompt_result_and_error_map_to_unified_terminal_events() {
        let mut translator = AcpTranslator::new();
        let events = translator.finish_prompt(&json!({
            "stopReason": "end_turn",
            "usage": { "inputTokens": 3, "outputTokens": 4 }
        }));
        assert!(matches!(
            events.first(),
            Some(AgentEvent::UsageUpdated { usage })
                if usage.input_tokens == Some(3) && usage.output_tokens == Some(4)
        ));
        assert_eq!(events.last(), Some(&AgentEvent::TurnCompleted));

        let mut failed = AcpTranslator::new();
        let events = failed.fail_with_error(&json!({
            "error": { "code": -32000, "message": "unauthorized" }
        }));
        assert!(matches!(
            events.as_slice(),
            [AgentEvent::TurnFailed { error }]
                if error.message.contains("opencode auth login")
        ));

        assert_eq!(
            AcpPromptTermination::from_stop_reason("cancelled", Localizer::zh()).terminal_event(),
            AgentEvent::TurnCancelled
        );
        let max_tokens = AcpPromptTermination::from_stop_reason("max_tokens", Localizer::zh());
        assert!(matches!(
            max_tokens.terminal_event(),
            AgentEvent::TurnFailed { error } if error.message.contains("max_tokens")
        ));
    }

    #[test]
    fn unknown_and_foreign_updates_are_counted_and_child_prefixes_apply() {
        let mut translator = AcpTranslator::for_session("ses-1");
        let events = translator.translate(&update(
            "ses-1",
            json!({
                "sessionUpdate": "future_update",
                "payload": 42
            }),
        ));
        assert!(events.is_empty());
        assert_eq!(translator.unknown_updates(), 1);

        let events = translator.translate(&update(
            "other-session",
            json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "ignored" }
            }),
        ));
        assert!(events.is_empty());
        assert_eq!(translator.ignored_other_sessions(), 1);

        let events = translator.translate(&json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "ses-1",
                "update": {
                    "sessionUpdate": "tool_call",
                    "toolCallId": "child-1",
                    "title": "Search",
                    "kind": "search",
                    "_meta": { "opencode/child-session": { "title": "sub" } }
                }
            }
        }));
        assert!(matches!(
            events.as_slice(),
            [AgentEvent::ToolStarted { tool }] if tool.name.starts_with("[sub] ")
        ));
    }

    #[test]
    fn config_options_are_cached_and_canonicalized() {
        let mut translator = AcpTranslator::new();
        translator.set_config_options_from_value(&json!([{
            "id": "model",
            "name": "Model",
            "type": "select",
            "currentValue": "m1",
            "options": [{ "value": "m1", "name": "Model 1" }]
        }]));
        let options = translator.config_options();
        assert_eq!(options.len(), 1);
        assert_eq!(options[0].current_string(), Some("m1"));

        let wrapped = translator.translate(&json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "ses-1",
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "ok" }
                }
            }
        }));
        assert_eq!(wrapped.len(), 1);
    }
}
