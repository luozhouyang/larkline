//! Comment gateway and runtime-host ports.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use async_trait::async_trait;
use larkline_contract::model::settings::EffectiveSessionSettings;
use larkline_contract::ports::agent::{AgentError, HeadlessAgentOutcome, HeadlessAgentRequest};
use larkline_core::run::RunLimiter;
use larkline_i18n::DisplayLocale;
use larkline_kernel::config::{AgentKind, ProfileConfig};

use crate::domain::{Comment, CommentRef};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommentGatewayError {
    pub code: Option<i64>,
    pub message: String,
}

impl std::fmt::Display for CommentGatewayError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.code {
            Some(code) => write!(formatter, "lark api error {code}: {}", self.message),
            None => formatter.write_str(&self.message),
        }
    }
}

impl std::error::Error for CommentGatewayError {}

impl CommentGatewayError {
    pub fn message(message: impl Into<String>) -> Self {
        Self {
            code: None,
            message: message.into(),
        }
    }

    pub fn api(code: i64, message: impl Into<String>) -> Self {
        Self {
            code: Some(code),
            message: message.into(),
        }
    }
}

#[async_trait]
pub trait CommentGateway: Send + Sync {
    async fn fetch_thread(
        &self,
        target: &CommentRef,
    ) -> Result<Option<Comment>, CommentGatewayError>;
    async fn reply(&self, target: &CommentRef, text: &str) -> Result<(), CommentGatewayError>;
    async fn reply_top_level(
        &self,
        file_token: &str,
        file_type: &str,
        text: &str,
    ) -> Result<(), CommentGatewayError>;
    async fn add_reaction(
        &self,
        file_token: &str,
        file_type: &str,
        reply_id: &str,
        emoji_type: &str,
    ) -> Result<(), CommentGatewayError>;
    async fn remove_reaction(
        &self,
        file_token: &str,
        file_type: &str,
        reply_id: &str,
        emoji_type: &str,
    ) -> Result<(), CommentGatewayError>;
}

#[async_trait]
pub trait CommentHost: Send + Sync {
    async fn display_locale(&self, _scope: &str) -> DisplayLocale {
        DisplayLocale::Zh
    }
    fn live_profile(&self) -> ProfileConfig;
    fn profile_name(&self) -> String;
    fn bot_open_id(&self) -> Option<String>;
    fn bot_name(&self) -> Option<String>;
    async fn headless_settings(&self, scope: &str) -> EffectiveSessionSettings;
    async fn resume_session(&self, scope: &str, agent: AgentKind, cwd: &str) -> Option<String>;
    async fn save_session(&self, scope: &str, agent: AgentKind, session_key: &str, cwd: &str);
    async fn run_headless(
        &self,
        request: HeadlessAgentRequest,
    ) -> Result<HeadlessAgentOutcome, AgentError>;
    fn run_limiter(&self) -> Arc<RunLimiter>;
    fn spawn_tracked(
        &self,
        scope: &str,
        future: Pin<Box<dyn Future<Output = ()> + Send>>,
    ) -> tokio::task::JoinHandle<()>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gateway_error_display_preserves_api_codes() {
        assert_eq!(
            CommentGatewayError::api(1061001, "denied").to_string(),
            "lark api error 1061001: denied"
        );
        assert_eq!(
            CommentGatewayError::message("transport boom").to_string(),
            "transport boom"
        );
    }
}
