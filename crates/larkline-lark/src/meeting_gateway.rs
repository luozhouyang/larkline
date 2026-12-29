//! Lark VC bot adapter implementing the meeting `MeetingGateway` port.

use async_trait::async_trait;
use larkline_i18n::Localizer;
use larkline_meeting::ports::{
    JoinedMeeting, MeetingEventsPage, MeetingGateway, MeetingGatewayError, MeetingGatewayResult,
};

use crate::meeting::VcBotClient;
use crate::rest::{RestClient, RestError};

fn map_error(error: RestError) -> MeetingGatewayError {
    match error {
        RestError::Api { code, message } => MeetingGatewayError::api(code, message),
        other => MeetingGatewayError::message(other.to_string()),
    }
}

#[derive(Clone)]
pub struct LarkMeetingGateway {
    rest: RestClient,
}

impl LarkMeetingGateway {
    pub fn new(rest: RestClient) -> Self {
        Self { rest }
    }
}

#[async_trait]
impl MeetingGateway for LarkMeetingGateway {
    async fn join(
        &self,
        meeting_no: &str,
        locale: Localizer,
    ) -> MeetingGatewayResult<JoinedMeeting> {
        let result = VcBotClient::new(&self.rest)
            .join(meeting_no, locale)
            .await
            .map_err(map_error)?;
        Ok(JoinedMeeting {
            meeting_id: result.meeting_id,
            meeting_no: result.meeting_no,
            topic: result.topic,
        })
    }

    async fn leave(&self, meeting_id: &str) -> MeetingGatewayResult<()> {
        VcBotClient::new(&self.rest)
            .leave(meeting_id)
            .await
            .map_err(map_error)
    }

    async fn send_message(&self, meeting_id: &str, text: &str) -> MeetingGatewayResult<()> {
        VcBotClient::new(&self.rest)
            .send_message(meeting_id, "text", text)
            .await
            .map_err(map_error)
    }

    async fn events(
        &self,
        meeting_id: &str,
        page_size: u32,
        page_token: Option<&str>,
    ) -> MeetingGatewayResult<MeetingEventsPage> {
        let page = VcBotClient::new(&self.rest)
            .events(meeting_id, page_size, page_token)
            .await
            .map_err(map_error)?;
        Ok(MeetingEventsPage {
            events: page.events,
            page_token: page.page_token,
            has_more: page.has_more,
        })
    }
}
