//! Shared runtime error model.
//!
//! Adapter crates stringify concrete SDK errors into this type at the port
//! boundary so core and kernel never depend on an agent SDK or platform API.

use serde::{Deserialize, Serialize};

/// Coarse failure classification used by the supervisor, recovery manager and
/// diagnostics. The exact provider message is preserved in `message`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentErrorKind {
    ProviderUnavailable,
    SpawnFailed,
    InitializeTimeout,
    RequestTimeout,
    CancelTimeout,
    Protocol,
    ProtocolParse,
    ProcessExited,
    Cancelled,
    Timeout,
    InvalidState,
    Unsupported,
    PermissionDenied,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[error("{message}")]
pub struct AgentError {
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<AgentErrorKind>,
}

impl AgentError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            kind: None,
        }
    }

    pub fn with_kind(kind: AgentErrorKind, message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            kind: Some(kind),
        }
    }

    pub fn provider_unavailable(message: impl Into<String>) -> Self {
        Self::with_kind(AgentErrorKind::ProviderUnavailable, message)
    }

    pub fn spawn_failed(message: impl Into<String>) -> Self {
        Self::with_kind(AgentErrorKind::SpawnFailed, message)
    }

    pub fn protocol(message: impl Into<String>) -> Self {
        Self::with_kind(AgentErrorKind::Protocol, message)
    }

    pub fn unsupported(message: impl Into<String>) -> Self {
        Self::with_kind(AgentErrorKind::Unsupported, message)
    }
}

impl From<String> for AgentError {
    fn from(value: String) -> Self {
        Self::new(value)
    }
}

impl From<&str> for AgentError {
    fn from(value: &str) -> Self {
        Self::new(value)
    }
}

impl From<std::io::Error> for AgentError {
    fn from(value: std::io::Error) -> Self {
        Self::with_kind(AgentErrorKind::SpawnFailed, value.to_string())
    }
}
