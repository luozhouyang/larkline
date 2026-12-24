//! Provider-neutral agent runtime catalog and driver access.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;

use larkline_kernel::config::AgentKind;
use larkline_kernel::domain::{
    AgentAvailability, AgentCapabilities, AgentTransport, ConfigOption, ProfileId, RunPermissions,
    RuntimeHealth, UsageInfo,
};

use crate::ports::agent_driver::AgentDriver;
pub use larkline_kernel::domain::AgentError;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentSessionSummary {
    pub id: String,
    pub title: Option<String>,
    pub updated_at: Option<i64>,
    /// Catalog source label, e.g. `native:claude`, `native:codex` or `opencode`.
    pub source: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AgentRuntimeSnapshot {
    pub runtime_started: Option<bool>,
    pub version: Option<String>,
    pub transport: Option<AgentTransport>,
    pub current_model: Option<String>,
    pub current_effort: Option<String>,
    pub config_options: Vec<ConfigOption>,
}

/// Request for one non-interactive (headless) agent turn used by comment and
/// meeting flows.
#[derive(Debug, Clone)]
pub struct HeadlessAgentRequest {
    pub profile_id: ProfileId,
    pub scope: String,
    pub idempotency_key: String,
    pub kind: AgentKind,
    pub cwd: PathBuf,
    pub prompt: String,
    pub native_session_id: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub permissions: RunPermissions,
    pub images: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct HeadlessAgentOutcome {
    pub answer: String,
    pub native_session_id: Option<String>,
    pub usage: UsageInfo,
}

#[async_trait]
pub trait AgentRuntime: Send + Sync {
    fn is_enabled(&self, kind: AgentKind) -> bool;

    /// Snapshot of managed provider runtimes for diagnostics.
    fn runtime_health(&self) -> Vec<RuntimeHealth> {
        Vec::new()
    }

    async fn availability(&self, kind: AgentKind) -> AgentAvailability;

    async fn capabilities(&self, kind: AgentKind, project: Option<&Path>) -> AgentCapabilities;

    async fn runtime_snapshot(
        &self,
        kind: AgentKind,
        project: Option<&Path>,
        session_id: Option<&str>,
    ) -> AgentRuntimeSnapshot;

    /// Age in seconds of the cached provider snapshot when available.
    fn snapshot_cache_age_secs(&self, kind: AgentKind) -> Option<i64> {
        let _ = kind;
        None
    }

    async fn list_sessions(
        &self,
        kind: AgentKind,
        cwd: &Path,
    ) -> Result<Vec<AgentSessionSummary>, AgentError>;

    async fn apply_session_config(
        &self,
        _kind: AgentKind,
        _session_id: &str,
        _cwd: &Path,
        _model: Option<&str>,
        _effort: Option<&str>,
    ) -> Result<(), AgentError> {
        Ok(())
    }

    async fn driver(
        &self,
        kind: AgentKind,
        project: Option<&Path>,
    ) -> Result<Arc<dyn AgentDriver>, AgentError>;

    async fn close_all(&self);
}
