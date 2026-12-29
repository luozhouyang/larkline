//! Meeting bounded context: domain model, gateway/host ports and orchestration.

pub mod domain;
pub mod ports;
pub mod presentation;
pub mod service;

pub use domain::*;
pub use ports::*;
pub use service::{
    AgentSettings, EVENTS_PAGE_SIZE, JoinOutcome, MEETING_DENIED_KEY, MEETING_DISABLED_KEY,
    MEETING_NOT_READY_KEY, MeetingHandle, MeetingManager, MeetingPushHealth, MeetingService,
    can_run_meeting_command, describe_meeting_error,
};
