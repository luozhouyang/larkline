//! Callback verification and signing ports.

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::domain::{CallbackError, CardActionEvent, PlatformRawEvent};

/// Action name bound into tokens for agent-rendered buttons.
pub const AGENT_CALLBACK_ACTION: &str = "agent_callback";
/// Marker key on a button value that flags the click as a bridge callback.
pub const BRIDGE_CALLBACK_MARKER: &str = "__bridge_cb";
/// Token field of an agent-rendered callback button.
pub const BRIDGE_TOKEN_FIELD: &str = "bridge_token";

pub trait CallbackVerifier: Send + Sync {
    fn verify(&self, raw: &PlatformRawEvent) -> Result<CardActionEvent, CallbackError>;
}

/// Process-local callback token signer/verifier (implemented by lark adapter).
pub trait CallbackTokenPort: Send + Sync {
    fn sign(&self, scope: &str, action: &str) -> String;
    fn verify(&self, scope: &str, action: &str, token: &str) -> bool;
}

/// Decoded version 1 payload. The short field names are the wire format.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CallbackPayload {
    pub r: String,
    pub s: String,
    pub c: String,
    pub o: String,
    pub a: String,
    pub exp: i64,
    pub fp: String,
    pub n: String,
    pub kv: u32,
}

/// Context a token must be bound to.
#[derive(Debug, Clone, Default)]
pub struct CallbackExpected {
    pub run_id: Option<String>,
    pub scope: String,
    pub chat_id: String,
    pub operator_open_id: String,
    pub action: String,
    pub policy_fingerprint: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallbackRejection {
    Malformed,
    UnknownKey,
    BadSignature,
    Expired,
    ContextMismatch,
    Replay,
    Revoked,
}

impl CallbackRejection {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Malformed => "malformed",
            Self::UnknownKey => "unknown-key",
            Self::BadSignature => "bad-signature",
            Self::Expired => "expired",
            Self::ContextMismatch => "context-mismatch",
            Self::Replay => "nonce-replay",
            Self::Revoked => "nonce-revoked",
        }
    }
}

impl fmt::Display for CallbackRejection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

pub trait CallbackAuthPort: Send + Sync {
    fn verify(
        &self,
        token: &str,
        expected: &CallbackExpected,
    ) -> Result<CallbackPayload, CallbackRejection>;
}
