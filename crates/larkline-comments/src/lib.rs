//! Cloud-doc comment bounded context: domain rules, gateway/host ports and service orchestration.

pub mod domain;
pub mod ports;
pub mod service;

pub use domain::*;
pub use ports::{CommentGateway, CommentGatewayError, CommentHost};
pub use service::CommentService;
