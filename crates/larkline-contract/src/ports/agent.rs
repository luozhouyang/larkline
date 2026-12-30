//! Provider-neutral agent runtime catalog and driver access.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;

use larkline_i18n::Localizer;
use larkline_kernel::config::ProviderId;
use larkline_kernel::domain::{
    AgentAvailability, AgentCapabilities, AgentTransport, ConfigOption, ProfileId,
    ProviderCommandInfo, RunPermissions, RuntimeHealth, RuntimeKey, SessionModeSnapshot, UsageInfo,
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
    /// Commands currently advertised by the provider session.
    pub available_commands: Vec<ProviderCommandInfo>,
    /// Provider session modes (ACP `SessionModeState`).
    pub modes: SessionModeSnapshot,
}

/// Provider-native session operations exposed through the runtime port.
///
/// Implementations must return [`AgentError::unsupported`] when the provider
/// protocol cannot perform the operation. The bridge never simulates these
/// operations by sending slash text as a normal prompt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionOperation {
    Compact {
        instructions: Option<String>,
    },
    Fork,
    ExportHtml,
    GetStats,
    Undo,
    /// Close one native provider session (ACP `session/close`).
    Close,
    /// Select a provider session mode (ACP `session/set_mode`).
    SetMode {
        mode: String,
    },
    /// Invoke an explicitly advertised provider command (ACP prompt text).
    ProviderCommand {
        name: String,
        args: String,
    },
}

/// Result of one provider-native session operation.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SessionOperationOutcome {
    /// Human-readable summary returned by the provider or adapter.
    pub message: String,
    /// Provider-native session id created by the operation (for example fork).
    pub native_session_id: Option<String>,
    /// Current context tokens reported by the provider, when available.
    pub context_used: Option<u64>,
    /// Context window size reported by the provider, when available.
    pub context_size: Option<u64>,
    /// Session usage totals reported by the provider, when available.
    pub usage: Option<UsageInfo>,
    /// Output file path produced by export operations.
    pub path: Option<String>,
    /// Provider-specific structured details for diagnostics.
    pub metadata: serde_json::Value,
}

/// Request for one non-interactive (headless) agent turn used by comment and
/// meeting flows.
#[derive(Debug, Clone)]
pub struct HeadlessAgentRequest {
    pub profile_id: ProfileId,
    pub scope: String,
    pub idempotency_key: String,
    pub kind: ProviderId,
    pub cwd: PathBuf,
    pub prompt: String,
    pub native_session_id: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub permissions: RunPermissions,
    pub images: Vec<String>,
    pub display_locale: larkline_i18n::DisplayLocale,
}

#[derive(Debug, Clone, PartialEq)]
pub struct HeadlessAgentOutcome {
    pub answer: String,
    pub native_session_id: Option<String>,
    pub usage: UsageInfo,
}

#[async_trait]
pub trait AgentRuntime: Send + Sync {
    fn is_enabled(&self, kind: ProviderId) -> bool;

    /// Apply a refreshed live profile so newly added providers and enablement
    /// changes become visible without restarting the bridge.
    fn refresh_profile(&self, _profile: &larkline_kernel::config::ProfileConfig) {}

    /// Snapshot of managed provider runtimes for diagnostics.
    fn runtime_health(&self) -> Vec<RuntimeHealth> {
        Vec::new()
    }

    /// Resolve the runtime identity a driver would be registered under.
    ///
    /// Managed runtimes use this to deduplicate/reuse provider processes
    /// without coupling the core runtime manager to concrete providers. Raw
    /// runtimes must resolve the launch selection without spawning a process.
    fn driver_runtime_key(
        &self,
        kind: ProviderId,
        project: Option<&Path>,
    ) -> Result<RuntimeKey, AgentError> {
        let _ = (kind, project);
        Err(AgentError::unsupported(
            "runtime does not expose a driver runtime key",
        ))
    }

    async fn availability(&self, kind: ProviderId) -> AgentAvailability;

    async fn capabilities(
        &self,
        kind: ProviderId,
        project: Option<&Path>,
        locale: Localizer,
    ) -> AgentCapabilities;

    /// Whether a negotiated capability snapshot from a live provider
    /// handshake is currently cached for `kind`.
    fn has_negotiated_capabilities(&self, _kind: ProviderId) -> bool {
        false
    }

    async fn runtime_snapshot(
        &self,
        kind: ProviderId,
        project: Option<&Path>,
        session_id: Option<&str>,
    ) -> AgentRuntimeSnapshot;

    /// Optional live/probed runtime details (commands, modes, config options)
    /// used by commands when no active driver session is held in memory.
    async fn probe_runtime_details(
        &self,
        _kind: ProviderId,
        _cwd: &Path,
        _session_id: Option<&str>,
    ) -> crate::ports::agent_driver::DriverRuntimeDetails {
        crate::ports::agent_driver::DriverRuntimeDetails::default()
    }

    /// Perform a provider-native session operation when the adapter supports
    /// it. The default is an explicit unsupported error so callers can show
    /// honest guidance instead of pretending the operation succeeded.
    async fn session_operation(
        &self,
        kind: ProviderId,
        _cwd: &Path,
        _native_session_id: Option<&str>,
        _model: Option<&str>,
        operation: SessionOperation,
    ) -> Result<SessionOperationOutcome, AgentError> {
        Err(AgentError::unsupported(format!(
            "{} does not support {:?} through the bridge runtime",
            kind.display_name(),
            operation
        )))
    }

    /// Age in seconds of the cached provider snapshot when available.
    fn snapshot_cache_age_secs(&self, kind: ProviderId) -> Option<i64> {
        let _ = kind;
        None
    }

    async fn list_sessions(
        &self,
        kind: ProviderId,
        cwd: &Path,
    ) -> Result<Vec<AgentSessionSummary>, AgentError>;

    async fn apply_session_config(
        &self,
        _kind: ProviderId,
        _session_id: &str,
        _cwd: &Path,
        _model: Option<&str>,
        _effort: Option<&str>,
    ) -> Result<(), AgentError> {
        Ok(())
    }

    /// One-shot fallback for providers whose driver session is no longer live.
    /// Returns `Ok(true)` when applied through a provider protocol and
    /// `Ok(false)` when the provider has no one-shot config path.
    async fn apply_session_config_oneshot(
        &self,
        _kind: ProviderId,
        _session_id: &str,
        _cwd: &Path,
        _model: Option<&str>,
        _effort: Option<&str>,
    ) -> Result<bool, AgentError> {
        Ok(false)
    }

    async fn driver(
        &self,
        kind: ProviderId,
        project: Option<&Path>,
    ) -> Result<Arc<dyn AgentDriver>, AgentError>;

    async fn close_all(&self);
}
