//! Feishu/Lark transport glue.
//!
//! Wraps the `lark-channel` crate (the Rust counterpart of the npm
//! `@larksuite/channel` SDK) and fills the gaps the bridge needs through the
//! raw OpenAPI: reactions, chat metadata, file comments, VC bot endpoints and
//! the QR app-registration device flow.

pub mod callback;
pub mod callback_store;
mod card_split;
pub mod cards;
pub mod chat_provisioner;
pub mod client;
pub mod comment_gateway;
pub mod comments;
pub mod cot;
mod icons;
pub mod media;
pub mod meeting;
pub mod meeting_gateway;
pub mod owner;
pub mod platform_port;
pub mod qr;
pub mod rate_limit;
pub mod reactions;
pub mod reply;
pub mod rest;
pub mod streaming;
pub mod transport;

pub use cards::{LarkCardRenderer, error_card, final_card, running_card};
pub use client::{Channel, LarkResult, domain_for};
pub use comment_gateway::LarkCommentGateway;
pub use cot::{
    COT_CREATE_PATH, COT_UPDATE_PATH, CotClient, CotCompleteReason, CotEvent, CotEventType, CotRef,
    CotTransport,
};
pub use meeting::{EventsPage, JoinResult, MeetingActivityItem, VcBotClient, is_not_in_gray};
pub use meeting_gateway::LarkMeetingGateway;
pub use platform_port as _platform_port_impl;
pub use qr::{QrError, RegistrationOptions, RegistrationResult, RegistrationSession};
pub use rate_limit::{LarkRateLimiter, RateLimitConfig, RateLimitPriority};
pub use rest::{RestClient, RestError, RestResult};
pub use streaming::{
    CARD_SAFE_AGE, FinishPlan, STREAMING_ELEMENT_ID, SkipReason, StreamingCard, StreamingState,
    UpdatePlan, enable_streaming, enable_streaming_with_config,
};
pub mod scheduler;
pub mod view_model;
