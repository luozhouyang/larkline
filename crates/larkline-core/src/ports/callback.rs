//! Callback verification port.

use crate::domain::{CallbackError, CardActionEvent, PlatformRawEvent};

pub trait CallbackVerifier: Send + Sync {
    fn verify(&self, raw: &PlatformRawEvent) -> Result<CardActionEvent, CallbackError>;
}
