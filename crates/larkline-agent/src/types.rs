//! Shared agent event model.
//!
//! Both adapters translate their CLI's wire format into these events; the
//! card renderer and the session store only ever see this enum. That is what
//! keeps the rest of the bridge independent of which agent is installed.

use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SandboxMode {
    ReadOnly,
    WorkspaceWrite,
    DangerFullAccess,
}

impl Default for SandboxMode {
    /// The safe default, matching the TypeScript profile default.
    fn default() -> Self {
        Self::WorkspaceWrite
    }
}

impl SandboxMode {
    pub fn as_str(self) -> &'static str {
        match self {
            SandboxMode::ReadOnly => "read-only",
            SandboxMode::WorkspaceWrite => "workspace-write",
            SandboxMode::DangerFullAccess => "danger-full-access",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "read-only" => Some(Self::ReadOnly),
            "workspace-write" => Some(Self::WorkspaceWrite),
            "danger-full-access" => Some(Self::DangerFullAccess),
            _ => None,
        }
    }
}

/// Why a run ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminationReason {
    /// The agent finished normally.
    Normal,
    /// The agent or the bridge failed.
    Failed,
    /// The user pressed stop.
    Interrupted,
    /// The idle timeout fired.
    Timeout,
}

/// A parent-process answer to an agent permission prompt.
#[derive(Debug, Clone, PartialEq)]
pub enum PermissionResponse {
    /// Run the tool with this input (normally the original input echoed back).
    Allow { updated_input: Value },
    /// Allow and remember the decision for the rest of the agent session.
    ///
    /// Claude receives `updatedPermissions` (from the CLI's
    /// `permission_suggestions`); Codex receives `acceptForSession` or a
    /// session-scoped permission grant.
    AllowForSession {
        updated_input: Value,
        updated_permissions: Vec<Value>,
    },
    /// Do not run the tool; the message is shown to the model.
    Deny { message: String },
}

/// One selectable option in a user question.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserQuestionOption {
    pub label: String,
    pub description: String,
}

/// One user-decision question (Claude `AskUserQuestion`, Codex
/// `request_user_input`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserQuestion {
    /// Stable key for the answer map. Claude uses the question text; Codex
    /// sends an explicit id.
    pub id: String,
    pub header: String,
    pub question: String,
    pub options: Vec<UserQuestionOption>,
    pub multi_select: bool,
    pub is_other: bool,
    pub is_secret: bool,
}

/// One answered question, ready to send back to the agent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuestionAnswer {
    pub question_id: String,
    pub answers: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum AgentEvent {
    /// The agent reported its identity / session.
    System {
        session_id: Option<String>,
        thread_id: Option<String>,
        cwd: Option<String>,
        model: Option<String>,
    },
    /// Streaming text (progress commentary).
    Text { delta: String },
    /// Streaming reasoning/thinking.
    Thinking { delta: String },
    /// The agent started a tool call.
    ToolUse {
        id: String,
        name: String,
        input: Value,
    },
    /// A tool call finished.
    ToolResult {
        id: String,
        output: String,
        is_error: bool,
    },
    /// The agent needs the user's decision before running a tool.
    ///
    /// Claude Code's `--permission-prompt-tool stdio` control protocol sends
    /// this; the bridge renders an approval card and answers with
    /// [`PermissionResponse`] through the agent process handle.
    PermissionRequest {
        request_id: String,
        tool_name: String,
        display_name: Option<String>,
        input: Value,
        description: Option<String>,
        /// `permission_suggestions` from the CLI (for example a
        /// `setMode acceptEdits` session rule); kept for a future
        /// "allow for this session" button.
        suggestions: Vec<Value>,
        tool_use_id: Option<String>,
    },
    /// The agent asks the user to choose between options (Claude
    /// `AskUserQuestion`, Codex `request_user_input`). Unlike a permission
    /// prompt, the card must collect an answer, not just allow/deny.
    QuestionRequest {
        request_id: String,
        tool_name: String,
        questions: Vec<UserQuestion>,
        /// Original provider input, retained so Claude's `updatedInput` can
        /// echo the questions alongside the `answers` map.
        raw_input: Value,
    },
    /// A non-terminal warning worth showing to the user (for example a Codex
    /// error that will be retried, or a failed thread resume).
    Notice { message: String },
    /// A pending permission/question request was withdrawn by the agent.
    PermissionCancelled { request_id: String },
    /// ACP interaction (permission or elicitation) is waiting on the user.
    ///
    /// This is a non-rendered activity signal for the idle watchdog: waiting
    /// on an approval/form card must keep the run alive, just like an
    /// in-flight tool call. Renderers ignore it.
    InteractionPending { request_id: String },
    /// ACP interaction finished or was withdrawn; the run may idle again.
    InteractionResolved { request_id: String },
    /// The final answer, when the protocol distinguishes it from commentary.
    FinalText { content: String },
    Usage {
        input_tokens: Option<u64>,
        output_tokens: Option<u64>,
        cached_input_tokens: Option<u64>,
        reasoning_output_tokens: Option<u64>,
        cost_usd: Option<f64>,
    },
    Done {
        session_id: Option<String>,
        thread_id: Option<String>,
        termination_reason: TerminationReason,
    },
    Error {
        message: String,
        termination_reason: TerminationReason,
    },
}

/// Total token count used for the card footer. Missing values are zero.
pub fn usage_total_tokens(event: &AgentEvent) -> Option<u64> {
    match event {
        AgentEvent::Usage {
            input_tokens,
            output_tokens,
            ..
        } => Some(input_tokens.unwrap_or(0) + output_tokens.unwrap_or(0)),
        _ => None,
    }
}

/// Truncate a message for logs and IM replies, keeping char boundaries sane.
pub fn truncate_chars(value: &str, max_chars: usize) -> String {
    if value.chars().count() <= max_chars {
        return value.to_string();
    }
    let mut out: String = value.chars().take(max_chars).collect();
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sandbox_roundtrip() {
        for mode in [
            SandboxMode::ReadOnly,
            SandboxMode::WorkspaceWrite,
            SandboxMode::DangerFullAccess,
        ] {
            assert_eq!(SandboxMode::parse(mode.as_str()), Some(mode));
        }
        assert_eq!(SandboxMode::parse("root"), None);
    }

    #[test]
    fn truncation_respects_char_boundaries() {
        assert_eq!(truncate_chars("小助手", 2), "小助…");
        assert_eq!(truncate_chars("ok", 5), "ok");
    }

    #[test]
    fn system_and_done_carry_claude_session_and_codex_thread_ids() {
        // Port of the TS type contract: both id flavors are optional and
        // independent, so one event can carry either or both.
        let system = AgentEvent::System {
            session_id: Some("sess-1".into()),
            thread_id: Some("thread-1".into()),
            cwd: Some("/repo".into()),
            model: Some("sonnet".into()),
        };
        match &system {
            AgentEvent::System {
                session_id,
                thread_id,
                ..
            } => {
                assert_eq!(session_id.as_deref(), Some("sess-1"));
                assert_eq!(thread_id.as_deref(), Some("thread-1"));
            }
            other => panic!("unexpected: {other:?}"),
        }

        let done = AgentEvent::Done {
            session_id: Some("sess-1".into()),
            thread_id: Some("thread-1".into()),
            termination_reason: TerminationReason::Normal,
        };
        match &done {
            AgentEvent::Done {
                session_id,
                thread_id,
                ..
            } => {
                assert_eq!(session_id.as_deref(), Some("sess-1"));
                assert_eq!(thread_id.as_deref(), Some("thread-1"));
            }
            other => panic!("unexpected: {other:?}"),
        }

        // Usage cost is optional, and missing counters are reported as zero.
        let usage_with_cost = AgentEvent::Usage {
            input_tokens: Some(12),
            output_tokens: Some(34),
            cached_input_tokens: Some(5),
            reasoning_output_tokens: None,
            cost_usd: Some(0.1234),
        };
        match &usage_with_cost {
            AgentEvent::Usage {
                cost_usd: Some(cost),
                ..
            } => assert!((cost - 0.1234).abs() < f64::EPSILON),
            other => panic!("unexpected: {other:?}"),
        }
        assert_eq!(usage_total_tokens(&usage_with_cost), Some(46));
        assert_eq!(
            usage_total_tokens(&AgentEvent::Usage {
                input_tokens: None,
                output_tokens: None,
                cached_input_tokens: None,
                reasoning_output_tokens: None,
                cost_usd: None,
            }),
            Some(0)
        );
    }

    #[test]
    fn terminal_events_carry_a_termination_reason() {
        // Port of the TS contract that `done`/`error` require a termination
        // reason. Rust makes this structural: the field is not an Option, so
        // every reason round-trips through both terminal variants.
        for reason in [
            TerminationReason::Normal,
            TerminationReason::Failed,
            TerminationReason::Interrupted,
            TerminationReason::Timeout,
        ] {
            match (AgentEvent::Done {
                session_id: None,
                thread_id: None,
                termination_reason: reason,
            }) {
                AgentEvent::Done {
                    termination_reason, ..
                } => assert_eq!(termination_reason, reason),
                other => panic!("unexpected: {other:?}"),
            }
            match (AgentEvent::Error {
                message: "boom".into(),
                termination_reason: reason,
            }) {
                AgentEvent::Error {
                    termination_reason, ..
                } => assert_eq!(termination_reason, reason),
                other => panic!("unexpected: {other:?}"),
            }
        }
    }
}
