//! Agent runtime ports implemented by `larkline-agent`.

use std::path::{Path, PathBuf};

use async_trait::async_trait;
use serde_json::Value;

use larkline_kernel::config::AgentKind;
use larkline_kernel::domain::acp::AgentRunRequest;
use larkline_kernel::domain::capabilities::{AgentAvailability, AgentCapabilities};
use larkline_kernel::domain::event::{AgentEvent, PermissionResponse, QuestionAnswer};

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct AgentError(pub String);

impl AgentError {
    pub fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

impl From<String> for AgentError {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl From<&str> for AgentError {
    fn from(value: &str) -> Self {
        Self(value.to_string())
    }
}

/// One historical session returned by an adapter that supports listing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentSessionSummary {
    pub id: String,
    pub title: Option<String>,
    /// Milliseconds since the Unix epoch when the session was last updated.
    pub updated_at: Option<i64>,
}

/// One config option currently cached/reported by an adapter runtime.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentConfigOptionView {
    pub id: String,
    pub name: String,
    pub current: Option<String>,
}

/// Best-effort runtime snapshot for `/status` / `/doctor`. Querying it must
/// never start a long-lived agent process.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AgentRuntimeSnapshot {
    pub runtime_started: Option<bool>,
    pub version: Option<String>,
    pub current_model: Option<String>,
    pub current_effort: Option<String>,
    pub config_options: Vec<AgentConfigOptionView>,
}

/// A live agent process/run handle.
#[async_trait]
pub trait AgentRun: Send {
    async fn next_events(&mut self) -> Option<Vec<AgentEvent>>;

    async fn respond_to_permission(
        &mut self,
        request_id: &str,
        response: PermissionResponse,
    ) -> Result<(), AgentError>;

    async fn respond_to_question(
        &mut self,
        request_id: &str,
        raw_input: &Value,
        answers: &[QuestionAnswer],
    ) -> Result<(), AgentError>;

    async fn close_stdin(&mut self);

    /// Flush any final synthesized events after the agent exits.
    async fn finish(&mut self) -> Vec<AgentEvent>;

    async fn kill(&mut self);
}

/// Agent catalog and run starter.
#[async_trait]
pub trait AgentRuntime: Send + Sync {
    fn is_enabled(&self, kind: AgentKind) -> bool;

    async fn availability(&self, kind: AgentKind) -> AgentAvailability;

    async fn capabilities(&self, kind: AgentKind, project: Option<&Path>) -> AgentCapabilities;

    fn runtime_snapshot(
        &self,
        kind: AgentKind,
        project: Option<&Path>,
        session_id: Option<&str>,
    ) -> AgentRuntimeSnapshot;

    async fn list_sessions(
        &self,
        kind: AgentKind,
        cwd: &Path,
    ) -> Result<Vec<AgentSessionSummary>, AgentError>;

    async fn apply_session_config(
        &self,
        kind: AgentKind,
        session_id: &str,
        cwd: &Path,
        model: Option<&str>,
        effort: Option<&str>,
    ) -> Result<(), AgentError>;

    async fn start_run(&self, request: AgentRunRequest) -> Result<Box<dyn AgentRun>, AgentError>;

    async fn close_all(&self);
}

/// Convenience type alias matching the shared contract module.
pub type AgentRunCommand = AgentRunRequest;

/// Default workspace binary path helper for display/tests.
pub fn binary_path_for(request: &AgentRunRequest) -> Option<&PathBuf> {
    request.binary.as_ref()
}

pub fn _assert_path(_: &Path) {}
