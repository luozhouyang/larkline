//! Connection status DTO shared with the connection-control port.

/// A snapshot of the long-connection state as exposed by the platform SDK.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectionStatus {
    /// SDK state string; only `"connected"` is treated as healthy.
    pub state: String,
    pub reconnect_attempts: u32,
}

impl ConnectionStatus {
    pub fn new(state: impl Into<String>, reconnect_attempts: u32) -> Self {
        Self {
            state: state.into(),
            reconnect_attempts,
        }
    }

    pub fn is_connected(&self) -> bool {
        self.state == "connected"
    }
}
