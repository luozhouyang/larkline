//! Thin wrapper around the `lark-channel` SDK.
//!
//! Everything that the SDK already models goes through it (messages, CardKit,
//! media, the event consumer). The bridge only wraps it so the rest of the
//! codebase depends on one small surface instead of the whole crate.

use std::sync::Arc;

use lark_channel::lark_openapi::{OpenApiClient, ReqwestOpenApiTransport};
use lark_channel::message::{MessageContent, MessageId, MessageSender, Recipient};
use lark_channel::{Card, ChannelConfig, Domain, MediaDownloader};

use crate::rate_limit::LarkRateLimiter;
use crate::rest::RestClient;

pub type LarkResult<T> = lark_channel::Result<T>;

/// One authenticated app connection.
#[derive(Clone)]
pub struct Channel {
    config: ChannelConfig,
    openapi: OpenApiClient<ReqwestOpenApiTransport>,
    sender: MessageSender<ReqwestOpenApiTransport>,
    rest: RestClient,
    rate_limiter: Arc<LarkRateLimiter>,
}

impl std::fmt::Debug for Channel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Channel")
            .field("app_id", &self.config.app_id)
            .finish_non_exhaustive()
    }
}

impl Channel {
    pub fn new(
        app_id: impl Into<String>,
        app_secret: impl Into<String>,
        tenant: larkline_kernel::config::TenantBrand,
    ) -> Self {
        let domain = match tenant {
            larkline_kernel::config::TenantBrand::Feishu => Domain::Feishu,
            larkline_kernel::config::TenantBrand::Lark => Domain::Lark,
        };
        let mut config = ChannelConfig::new(app_id, app_secret);
        config.domain = domain;
        let openapi = OpenApiClient::new(config.clone(), ReqwestOpenApiTransport::new());
        let sender = MessageSender::new(openapi.clone());
        let rest = RestClient::new(tenant, &config.app_id, &config.app_secret);
        let rate_limiter = Arc::new(LarkRateLimiter::default());
        Self {
            config,
            openapi,
            sender,
            rest,
            rate_limiter,
        }
    }

    pub fn with_rate_limiter(mut self, rate_limiter: Arc<LarkRateLimiter>) -> Self {
        self.rate_limiter = rate_limiter;
        self
    }

    pub fn rate_limiter(&self) -> &Arc<LarkRateLimiter> {
        &self.rate_limiter
    }

    pub fn app_id(&self) -> &str {
        &self.config.app_id
    }

    pub fn openapi(&self) -> &OpenApiClient<ReqwestOpenApiTransport> {
        &self.openapi
    }

    pub fn sender(&self) -> &MessageSender<ReqwestOpenApiTransport> {
        &self.sender
    }

    pub fn rest(&self) -> &RestClient {
        &self.rest
    }

    /// Downloader for inbound message resources (images, files, audio, video).
    ///
    /// It reuses this channel's authenticated OpenAPI client, so the tenant
    /// token cache is shared with message sending. Sticker/folder descriptors
    /// are rejected by the SDK before any request is made; callers treat that
    /// as a skipped attachment rather than a run failure.
    pub fn media_downloader(&self) -> MediaDownloader<ReqwestOpenApiTransport> {
        MediaDownloader::new(self.openapi.clone())
    }

    pub async fn send_text(&self, chat_id: &str, text: impl Into<String>) -> LarkResult<MessageId> {
        self.sender
            .text_message(Recipient::Chat(chat_id.to_owned()), text)
            .send()
            .await
    }

    pub async fn send_card(&self, chat_id: &str, card: &Card) -> LarkResult<MessageId> {
        self.sender
            .card_message(Recipient::Chat(chat_id.to_owned()), card.clone())
            .send()
            .await
    }

    /// Replace the card attached to an existing message.
    pub async fn update_card_message(&self, message_id: &str, card: &Card) -> LarkResult<()> {
        let id = MessageId(message_id.to_owned());
        self.openapi.update_message_card(&id, card).await
    }

    /// Create a CardKit entity (the streaming path updates it by id).
    pub async fn create_card_entity(&self, card: &Card) -> LarkResult<lark_channel::CardId> {
        self.openapi.create_card_entity(card).await
    }

    /// Low-level send, for post/raw card payloads the typed helpers do not cover.
    pub async fn send_content(
        &self,
        chat_id: &str,
        content: MessageContent,
    ) -> LarkResult<MessageId> {
        self.sender
            .message(Recipient::Chat(chat_id.to_owned()), content)
            .send()
            .await
    }
}

/// Build the SDK domain value for a tenant.
pub fn domain_for(tenant: larkline_kernel::config::TenantBrand) -> Domain {
    match tenant {
        larkline_kernel::config::TenantBrand::Feishu => Domain::Feishu,
        larkline_kernel::config::TenantBrand::Lark => Domain::Lark,
    }
}
