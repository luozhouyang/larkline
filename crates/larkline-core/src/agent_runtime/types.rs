use larkline_kernel::domain::{AgentError, RuntimeId, RuntimeKey, SessionId, TurnId, TurnStatus};

/// Per-runtime concurrency limits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RuntimeLimits {
    pub max_sessions: usize,
    pub max_active_turns: usize,
}

impl RuntimeLimits {
    pub fn new(max_sessions: usize, max_active_turns: usize) -> Self {
        Self {
            max_sessions: max_sessions.max(1),
            max_active_turns: max_active_turns.max(1),
        }
    }
}

impl Default for RuntimeLimits {
    fn default() -> Self {
        Self {
            max_sessions: 16,
            max_active_turns: 16,
        }
    }
}

/// Public snapshot of one registered runtime.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeInfo {
    pub runtime_id: RuntimeId,
    pub key: RuntimeKey,
    pub limits: RuntimeLimits,
    pub alive: bool,
    pub shutting_down: bool,
    pub active_sessions: usize,
    pub active_turns: usize,
    pub version: Option<String>,
    pub last_error: Option<String>,
}

/// A turn interrupted by runtime exit/crash and parked in `Unknown`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InterruptedTurn {
    pub runtime_id: RuntimeId,
    pub session_id: SessionId,
    pub turn_id: TurnId,
    pub status: TurnStatus,
    /// Always `false` for unknown turns: replay requires explicit operator
    /// reconciliation.
    pub replay_allowed: bool,
}

impl InterruptedTurn {
    pub(super) fn unknown(runtime_id: RuntimeId, session_id: SessionId, turn_id: TurnId) -> Self {
        Self {
            runtime_id,
            session_id,
            turn_id,
            status: TurnStatus::Unknown,
            replay_allowed: false,
        }
    }
}

/// Notification delivered to subscribers when a runtime exits or shuts down.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessExitNotification {
    pub runtime_id: RuntimeId,
    pub key: RuntimeKey,
    pub error: Option<AgentError>,
    pub interrupted_turns: Vec<InterruptedTurn>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RuntimeNotification {
    ProcessExited(ProcessExitNotification),
    Shutdown(ProcessExitNotification),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeShutdownFailure {
    pub runtime_id: RuntimeId,
    pub error: AgentError,
}

/// Outcome of `shutdown_all`. Every runtime is attempted even if some fail.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ShutdownReport {
    pub total: usize,
    pub succeeded: Vec<RuntimeId>,
    pub failed: Vec<RuntimeShutdownFailure>,
    pub interrupted_turns: Vec<InterruptedTurn>,
}

impl ShutdownReport {
    pub fn is_ok(&self) -> bool {
        self.failed.is_empty()
    }
}
