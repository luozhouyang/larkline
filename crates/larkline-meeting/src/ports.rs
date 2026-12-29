//! Meeting gateway and host ports implemented by adapters and the composition root.

use std::future::Future;
use std::pin::Pin;

use async_trait::async_trait;
use larkline_contract::model::settings::EffectiveSessionSettings;
use larkline_contract::ports::agent::{AgentError, HeadlessAgentOutcome, HeadlessAgentRequest};
use larkline_core::chat::RunLimiter;
use larkline_i18n::Localizer;
use larkline_kernel::config::ProviderId;

use crate::domain::{MeetingActivityItem, MeetingConfig};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MeetingGatewayError {
    pub code: Option<i64>,
    pub message: String,
}

impl std::fmt::Display for MeetingGatewayError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.code {
            Some(code) => write!(formatter, "lark api error {code}: {}", self.message),
            None => formatter.write_str(&self.message),
        }
    }
}

impl std::error::Error for MeetingGatewayError {}

impl MeetingGatewayError {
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

    pub fn is_not_in_gray(&self) -> bool {
        self.code == Some(20017)
    }
}

pub type MeetingGatewayResult<T> = Result<T, MeetingGatewayError>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JoinedMeeting {
    pub meeting_id: String,
    pub meeting_no: String,
    pub topic: Option<String>,
}

/// Compatibility alias for the legacy API name.
pub type JoinResult = JoinedMeeting;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct MeetingEventsPage {
    pub events: Vec<MeetingActivityItem>,
    pub page_token: Option<String>,
    pub has_more: bool,
}

/// Compatibility alias for the legacy API name.
pub type EventsPage = MeetingEventsPage;

#[async_trait]
pub trait MeetingGateway: Send + Sync {
    async fn join(
        &self,
        meeting_no: &str,
        locale: Localizer,
    ) -> MeetingGatewayResult<JoinedMeeting>;
    async fn leave(&self, meeting_id: &str) -> MeetingGatewayResult<()>;
    async fn send_message(&self, meeting_id: &str, text: &str) -> MeetingGatewayResult<()>;
    async fn events(
        &self,
        meeting_id: &str,
        page_size: u32,
        page_token: Option<&str>,
    ) -> MeetingGatewayResult<MeetingEventsPage>;
}

/// Where an IM-side meeting reply should go.
#[derive(Debug, Clone, Copy, Default)]
pub struct ImReplyTarget<'a> {
    pub scope: Option<&'a str>,
    pub parent_message_id: Option<&'a str>,
}

/// Runtime services a meeting manager needs from the composition root.
#[async_trait]
pub trait MeetingHost: Send + Sync {
    async fn localizer(&self, _scope: &str) -> Localizer {
        Localizer::default()
    }
    async fn headless_settings(&self, scope: &str) -> EffectiveSessionSettings;
    fn profile_name(&self) -> String;
    async fn run_headless(
        &self,
        request: HeadlessAgentRequest,
    ) -> Result<HeadlessAgentOutcome, AgentError>;
    async fn resume_session(&self, scope: &str, agent: ProviderId, cwd: &str) -> Option<String>;
    async fn save_session(&self, scope: &str, agent: ProviderId, session_key: &str, cwd: &str);
    async fn send_im_text(&self, to: &str, text: &str);
    async fn send_im_text_reply(&self, to: &str, target: ImReplyTarget<'_>, text: &str) {
        let _ = target;
        self.send_im_text(to, text).await;
    }
    fn spawn_tracked_run(
        &self,
        scope: &str,
        future: Pin<Box<dyn Future<Output = ()> + Send>>,
    ) -> tokio::task::JoinHandle<()> {
        let _ = scope;
        tokio::spawn(future)
    }
    fn run_limiter(&self) -> Option<std::sync::Arc<RunLimiter>> {
        None
    }
}

/// Placeholder so fake hosts/tests can construct configs without adapter types.
pub fn _assert_meeting_config(_: &MeetingConfig) {}
