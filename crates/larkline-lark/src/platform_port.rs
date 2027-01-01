//! Core port implementations over the real Lark transport/adapters.

use async_trait::async_trait;
use lark_channel::lark_openapi::OpenApiTransport;
use lark_channel::message::{
    MessageContent, MessageId as LarkMessageId, MessageReplyBuilder, MessageSender, Recipient,
};
use lark_channel::{Card, MediaUpload, MediaUploader};

use larkline_contract::model::cot::{CotCompleteReason, CotEvent, CotRef};
use larkline_contract::ports::callback::{
    CallbackAuthPort, CallbackExpected, CallbackPayload, CallbackRejection, CallbackTokenPort,
};
use larkline_contract::ports::chat::{ChatInfo, ChatProvisionError, ChatProvisioner};
use larkline_contract::ports::cot::{CotPortError, CotTransportPort};
use larkline_contract::ports::media::{
    MediaAttachmentKind, MediaDecision, MediaRequiredness, MediaResolverPort, NormalizedAttachment,
};
use larkline_contract::ports::owner::{OwnerDirectory, OwnerInfo};
use larkline_contract::ports::platform::{
    PlatformError, PlatformPort, PlatformStream, ReactionPort, StreamTarget,
};
use larkline_kernel::config::ProfileConfig;
use larkline_kernel::domain::card::RenderedCard;
use larkline_kernel::domain::ids::MessageId;
use larkline_kernel::domain::message::ResourceDescriptor;

use crate::callback::{CallbackAuth, CallbackTokens};
use crate::chat_provisioner::RestChatProvisioner;
use crate::cot::CotClient;
use crate::media::MediaCache;
use crate::owner::RestOwnerSource;
use crate::rest::RestClient;
use crate::transport::{BridgeStream, BridgeTransport, ReactionTransport};

fn lark_card(card: &RenderedCard) -> Result<Card, PlatformError> {
    Card::from_value(card.as_value().clone()).map_err(map_channel_error)
}

fn core_mid(id: LarkMessageId) -> MessageId {
    MessageId(id.0)
}

/// Map `lark_channel::Error` into structured `PlatformError` variants so
/// outbox and reply fallback logic can accurately distinguish permanent
/// failures, missing/expired targets, and rate limits from transient errors.
pub(crate) fn map_channel_error(error: lark_channel::Error) -> PlatformError {
    match &error {
        lark_channel::Error::HttpStatus { status } => match *status {
            404 => PlatformError::NotFound(error.to_string()),
            401 | 403 => PlatformError::PermissionDenied(error.to_string()),
            429 => PlatformError::RateLimited(error.to_string()),
            400 | 422 => PlatformError::BadRequest(error.to_string()),
            _ => PlatformError::Other(error.to_string()),
        },
        lark_channel::Error::Api { code, .. } => match *code {
            // Feishu missing/withdrawn/deleted message or card entity codes
            230002 | 230011 | 230072 | 231003 | 200300 => {
                PlatformError::NotFound(error.to_string())
            }
            // Feishu permission / bot-not-in-chat / auth denied codes
            230027 | 230013 | 99991663 | 99991668 | 99991672 => {
                PlatformError::PermissionDenied(error.to_string())
            }
            // Feishu rate limit / QPS exceeded codes
            99991400 | 11232 => PlatformError::RateLimited(error.to_string()),
            // Feishu invalid parameter / oversized content / schema errors
            230001 | 230025 | 200621 | 200622 => PlatformError::BadRequest(error.to_string()),
            _ => PlatformError::Other(error.to_string()),
        },
        lark_channel::Error::Validation(_)
        | lark_channel::Error::Config(_)
        | lark_channel::Error::Url(_) => PlatformError::BadRequest(error.to_string()),
        lark_channel::Error::Transport(_) | lark_channel::Error::Serde(_) => {
            PlatformError::Other(error.to_string())
        }
    }
}

fn card_reply_keyed<'a, T: OpenApiTransport>(
    sender: &'a MessageSender<T>,
    parent: LarkMessageId,
    card: Card,
    idempotency_key: &str,
) -> MessageReplyBuilder<'a, T> {
    sender
        .card_reply(parent, card)
        .reply_in_thread(true)
        .uuid(idempotency_key)
}

async fn run_high_priority<T, F>(
    channel: &crate::Channel,
    target: &str,
    op: F,
) -> Result<T, PlatformError>
where
    F: std::future::Future<Output = crate::LarkResult<T>>,
{
    if let Err(wait) = channel.rate_limiter().acquire_high(target).await {
        return Err(PlatformError::RateLimited(format!(
            "local rate limit cooldown ({}ms)",
            wait.as_millis().max(1)
        )));
    }
    match op.await {
        Ok(value) => {
            channel.rate_limiter().record_success(target);
            Ok(value)
        }
        Err(error) => {
            if crate::streaming::is_rate_limit_error(&error) {
                channel.rate_limiter().record_rate_limited(target, None);
            }
            Err(map_channel_error(error))
        }
    }
}

struct LarkStream(Box<dyn BridgeStream>);

#[async_trait]
impl PlatformStream for LarkStream {
    fn message_id(&self) -> &str {
        self.0.message_id()
    }

    fn is_live(&self) -> bool {
        self.0.is_live()
    }

    async fn set_content(&mut self, content: &str) -> Result<bool, PlatformError> {
        self.0.set_content(content).await.map_err(map_channel_error)
    }

    async fn set_card(&mut self, card: &RenderedCard) -> Result<bool, PlatformError> {
        let card = lark_card(card)?;
        self.0.set_card(&card).await.map_err(map_channel_error)
    }

    async fn set_live_card(&mut self, card: &RenderedCard) -> Result<bool, PlatformError> {
        let card = lark_card(card)?;
        let card = crate::enable_streaming(card).map_err(map_channel_error)?;
        self.0.set_card(&card).await.map_err(map_channel_error)
    }

    async fn finish(&mut self, content: &str) -> Result<bool, PlatformError> {
        self.0.finish(content).await.map_err(map_channel_error)
    }
}

#[async_trait]
impl PlatformPort for crate::Channel {
    async fn send_text(&self, chat_id: &str, text: String) -> Result<MessageId, PlatformError> {
        <Self as BridgeTransport>::send_text(self, chat_id, text)
            .await
            .map(core_mid)
            .map_err(map_channel_error)
    }

    async fn send_text_keyed(
        &self,
        chat_id: &str,
        text: String,
        idempotency_key: &str,
    ) -> Result<MessageId, PlatformError> {
        run_high_priority(
            self,
            chat_id,
            self.sender()
                .text_message(Recipient::Chat(chat_id.to_owned()), text)
                .uuid(idempotency_key)
                .send(),
        )
        .await
        .map(core_mid)
    }

    async fn send_dm_text(&self, open_id: &str, text: String) -> Result<MessageId, PlatformError> {
        <Self as BridgeTransport>::send_dm_text(self, open_id, text)
            .await
            .map(core_mid)
            .map_err(map_channel_error)
    }

    async fn send_markdown(
        &self,
        chat_id: &str,
        markdown: String,
    ) -> Result<MessageId, PlatformError> {
        <Self as BridgeTransport>::send_markdown(self, chat_id, markdown)
            .await
            .map(core_mid)
            .map_err(map_channel_error)
    }

    async fn send_markdown_keyed(
        &self,
        chat_id: &str,
        markdown: String,
        idempotency_key: &str,
    ) -> Result<MessageId, PlatformError> {
        run_high_priority(
            self,
            chat_id,
            self.sender()
                .post_message(
                    Recipient::Chat(chat_id.to_owned()),
                    lark_channel::message::PostContent::markdown(markdown),
                )
                .uuid(idempotency_key)
                .send(),
        )
        .await
        .map(core_mid)
    }

    async fn send_card(
        &self,
        chat_id: &str,
        card: &RenderedCard,
    ) -> Result<MessageId, PlatformError> {
        let card = lark_card(card)?;
        run_high_priority(
            self,
            chat_id,
            <Self as BridgeTransport>::send_card(self, chat_id, &card),
        )
        .await
        .map(core_mid)
    }

    async fn send_card_keyed(
        &self,
        chat_id: &str,
        card: &RenderedCard,
        idempotency_key: &str,
    ) -> Result<MessageId, PlatformError> {
        let card = lark_card(card)?;
        run_high_priority(
            self,
            chat_id,
            self.sender()
                .card_message(Recipient::Chat(chat_id.to_owned()), card)
                .uuid(idempotency_key)
                .send(),
        )
        .await
        .map(core_mid)
    }

    async fn reply_text(
        &self,
        parent: &MessageId,
        text: String,
    ) -> Result<MessageId, PlatformError> {
        let parent = LarkMessageId(parent.0.clone());
        <Self as BridgeTransport>::reply_text(self, &parent, text)
            .await
            .map(core_mid)
            .map_err(map_channel_error)
    }

    async fn reply_text_keyed(
        &self,
        parent: &MessageId,
        text: String,
        idempotency_key: &str,
    ) -> Result<MessageId, PlatformError> {
        let parent_id = parent.0.clone();
        let parent = LarkMessageId(parent_id.clone());
        run_high_priority(
            self,
            &parent_id,
            self.sender()
                .text_reply(parent, text)
                .reply_in_thread(true)
                .uuid(idempotency_key)
                .send(),
        )
        .await
        .map(core_mid)
    }

    async fn reply_markdown(
        &self,
        parent: &MessageId,
        markdown: String,
    ) -> Result<MessageId, PlatformError> {
        let parent = LarkMessageId(parent.0.clone());
        <Self as BridgeTransport>::reply_markdown(self, &parent, markdown)
            .await
            .map(core_mid)
            .map_err(map_channel_error)
    }

    async fn reply_markdown_keyed(
        &self,
        parent: &MessageId,
        markdown: String,
        idempotency_key: &str,
    ) -> Result<MessageId, PlatformError> {
        let parent_id = parent.0.clone();
        let parent = LarkMessageId(parent_id.clone());
        run_high_priority(
            self,
            &parent_id,
            self.sender()
                .post_reply(
                    parent,
                    lark_channel::message::PostContent::markdown(markdown),
                )
                .reply_in_thread(true)
                .uuid(idempotency_key)
                .send(),
        )
        .await
        .map(core_mid)
    }

    async fn reply_card(
        &self,
        parent: &MessageId,
        card: &RenderedCard,
    ) -> Result<MessageId, PlatformError> {
        let parent_id = parent.0.clone();
        let parent = LarkMessageId(parent_id.clone());
        let card = lark_card(card)?;
        run_high_priority(
            self,
            &parent_id,
            <Self as BridgeTransport>::reply_card(self, &parent, &card),
        )
        .await
        .map(core_mid)
    }

    async fn reply_card_keyed(
        &self,
        parent: &MessageId,
        card: &RenderedCard,
        idempotency_key: &str,
    ) -> Result<MessageId, PlatformError> {
        let parent_id = parent.0.clone();
        let parent = LarkMessageId(parent_id.clone());
        let card = lark_card(card)?;
        run_high_priority(
            self,
            &parent_id,
            card_reply_keyed(self.sender(), parent, card, idempotency_key).send(),
        )
        .await
        .map(core_mid)
    }

    async fn send_card_reference(
        &self,
        chat_id: &str,
        card_id: &str,
    ) -> Result<MessageId, PlatformError> {
        let card_id = lark_channel::CardId(card_id.to_string());
        <Self as BridgeTransport>::send_card_reference(self, chat_id, &card_id)
            .await
            .map(core_mid)
            .map_err(map_channel_error)
    }

    async fn reply_card_reference(
        &self,
        parent: &MessageId,
        card_id: &str,
    ) -> Result<MessageId, PlatformError> {
        let parent = LarkMessageId(parent.0.clone());
        let card_id = lark_channel::CardId(card_id.to_string());
        <Self as BridgeTransport>::reply_card_reference(self, &parent, &card_id)
            .await
            .map(core_mid)
            .map_err(map_channel_error)
    }

    async fn update_card_message(
        &self,
        message_id: &str,
        card: &RenderedCard,
    ) -> Result<(), PlatformError> {
        let card = lark_card(card)?;
        run_high_priority(
            self,
            message_id,
            <Self as BridgeTransport>::update_card_message(self, message_id, &card),
        )
        .await
    }

    async fn create_card_entity(&self, card: &RenderedCard) -> Result<String, PlatformError> {
        let card = lark_card(card)?;
        <Self as BridgeTransport>::create_card_entity(self, &card)
            .await
            .map(|id| id.0)
            .map_err(map_channel_error)
    }

    async fn send_file(
        &self,
        chat_id: &str,
        file_name: String,
        bytes: Vec<u8>,
    ) -> Result<MessageId, PlatformError> {
        let uploader = MediaUploader::new(self.openapi().clone());
        let uploaded = uploader
            .upload(MediaUpload::file(file_name, bytes))
            .await
            .map_err(map_channel_error)?;
        let content = MessageContent::try_from(uploaded).map_err(map_channel_error)?;
        self.sender()
            .message(Recipient::Chat(chat_id.to_owned()), content)
            .send()
            .await
            .map(core_mid)
            .map_err(map_channel_error)
    }

    async fn start_stream(
        &self,
        target: StreamTarget<'_>,
        card: RenderedCard,
        element_id: &str,
    ) -> Result<Box<dyn PlatformStream>, PlatformError> {
        let card = lark_card(&card)?;
        let target = match target {
            StreamTarget::Chat(chat) => crate::transport::StreamTarget::Chat(chat),
            StreamTarget::Thread(parent) => {
                crate::transport::StreamTarget::Thread(&LarkMessageId(parent.to_string()))
            }
        };
        let stream = <Self as BridgeTransport>::start_stream(self, target, card, element_id)
            .await
            .map_err(map_channel_error)?;
        Ok(Box::new(LarkStream(stream)))
    }
}

#[async_trait]
impl ReactionPort for RestClient {
    async fn add(&self, message_id: &str, emoji_type: &str) -> Result<String, PlatformError> {
        <Self as ReactionTransport>::add(self, message_id, emoji_type)
            .await
            .map_err(PlatformError::other)
    }

    async fn remove(&self, message_id: &str, reaction_id: &str) -> Result<(), PlatformError> {
        <Self as ReactionTransport>::remove(self, message_id, reaction_id)
            .await
            .map_err(PlatformError::other)
    }
}

impl CallbackTokenPort for CallbackTokens {
    fn sign(&self, scope: &str, action: &str) -> String {
        CallbackTokens::sign(self, scope, action)
    }

    fn verify(&self, scope: &str, action: &str, token: &str) -> bool {
        CallbackTokens::verify(self, scope, action, token)
    }
}

impl CallbackAuthPort for CallbackAuth {
    fn verify(
        &self,
        token: &str,
        expected: &CallbackExpected,
    ) -> Result<CallbackPayload, CallbackRejection> {
        CallbackAuth::verify(self, token, expected)
    }
}

#[async_trait]
impl MediaResolverPort for MediaCache {
    async fn resolve(
        &self,
        resources: &[ResourceDescriptor],
        profile: &ProfileConfig,
    ) -> Vec<NormalizedAttachment> {
        let resources: Vec<lark_channel::media::ResourceDescriptor> = resources
            .iter()
            .map(|resource| lark_channel::media::ResourceDescriptor {
                message_id: resource.message_id.clone(),
                resource_type: match resource.resource_type {
                    larkline_kernel::domain::message::ResourceType::Image => {
                        lark_channel::media::ResourceType::Image
                    }
                    larkline_kernel::domain::message::ResourceType::File => {
                        lark_channel::media::ResourceType::File
                    }
                    larkline_kernel::domain::message::ResourceType::Folder => {
                        lark_channel::media::ResourceType::Folder
                    }
                    larkline_kernel::domain::message::ResourceType::Audio => {
                        lark_channel::media::ResourceType::Audio
                    }
                    larkline_kernel::domain::message::ResourceType::Media => {
                        lark_channel::media::ResourceType::Media
                    }
                    larkline_kernel::domain::message::ResourceType::Sticker => {
                        lark_channel::media::ResourceType::Sticker
                    }
                    larkline_kernel::domain::message::ResourceType::Unknown => {
                        lark_channel::media::ResourceType::Unknown
                    }
                },
                file_key: resource.file_key.clone(),
                image_key: resource.image_key.clone(),
                file_name: resource.file_name.clone(),
                duration_ms: resource.duration_ms,
            })
            .collect();
        let policy = crate::media::MediaPolicy::from_profile(profile);
        self.resolve(&resources, &policy)
            .await
            .into_iter()
            .map(|attachment| NormalizedAttachment {
                path: attachment.path,
                kind: match attachment.kind {
                    crate::media::AttachmentKind::Image => MediaAttachmentKind::Image,
                    crate::media::AttachmentKind::File => MediaAttachmentKind::File,
                    crate::media::AttachmentKind::Audio => MediaAttachmentKind::Audio,
                    crate::media::AttachmentKind::Video => MediaAttachmentKind::Video,
                    crate::media::AttachmentKind::Sticker => MediaAttachmentKind::Sticker,
                },
                size: attachment.size,
                mime: attachment.mime,
                hash: attachment.hash,
                source_message_id: attachment.source_message_id,
                source_file_key: attachment.source_file_key,
                original_name: attachment.original_name,
                requiredness: match attachment.requiredness {
                    crate::media::AttachmentRequiredness::Required => MediaRequiredness::Required,
                    crate::media::AttachmentRequiredness::Optional => MediaRequiredness::Optional,
                },
                decision: match attachment.decision {
                    crate::media::AttachmentDecision::Accepted => MediaDecision::Accepted,
                    crate::media::AttachmentDecision::Rejected => MediaDecision::Rejected,
                    crate::media::AttachmentDecision::Skipped => MediaDecision::Skipped,
                },
                rejection_reason: attachment.rejection_reason,
            })
            .collect()
    }
}

#[async_trait]
impl ChatProvisioner for RestChatProvisioner {
    async fn create_group(
        &self,
        name: &str,
        member_open_ids: &[String],
        locale: larkline_i18n::Localizer,
    ) -> Result<ChatInfo, ChatProvisionError> {
        let chat = crate::chat_provisioner::ChatProvisioner::create_group(
            self,
            name,
            member_open_ids,
            locale,
        )
        .await?;
        Ok(ChatInfo {
            chat_id: chat.chat_id,
            name: chat.name,
        })
    }
}

#[async_trait]
impl CotTransportPort for CotClient {
    async fn create(
        &self,
        chat_id: &str,
        origin_message_id: Option<&str>,
    ) -> Result<CotRef, CotPortError> {
        CotClient::create(self, chat_id, origin_message_id)
            .await
            .map_err(|error| CotPortError(error.to_string()))
    }

    async fn update(&self, reference: &CotRef, events: &[CotEvent]) -> Result<(), CotPortError> {
        CotClient::update(self, reference, events)
            .await
            .map_err(|error| CotPortError(error.to_string()))
    }

    async fn complete(
        &self,
        reference: &CotRef,
        reason: CotCompleteReason,
    ) -> Result<(), CotPortError> {
        CotClient::complete(self, reference, reason)
            .await
            .map_err(|error| CotPortError(error.to_string()))
    }
}

#[async_trait]
impl OwnerDirectory for RestOwnerSource {
    async fn fetch_owner(&self, app_id: &str) -> Result<Option<OwnerInfo>, String> {
        crate::owner::OwnerSource::fetch_owner(self, app_id)
            .await
            .map(|id| id.map(|open_id| OwnerInfo { open_id }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};

    use lark_channel::lark_openapi::{BoxFuture, HttpRequest, HttpResponse, OpenApiClient};
    use larkline_kernel::domain::card::RenderedCard;
    use serde_json::{Value, json};

    #[derive(Clone)]
    struct MockTransport {
        state: Arc<Mutex<MockState>>,
    }

    struct MockState {
        responses: VecDeque<HttpResponse>,
        calls: Vec<HttpRequest>,
    }

    impl MockTransport {
        fn new(responses: Vec<HttpResponse>) -> Self {
            Self {
                state: Arc::new(Mutex::new(MockState {
                    responses: responses.into(),
                    calls: Vec::new(),
                })),
            }
        }

        fn calls(&self) -> Vec<HttpRequest> {
            self.state.lock().unwrap().calls.clone()
        }
    }

    impl OpenApiTransport for MockTransport {
        fn send_json(
            &self,
            request: HttpRequest,
        ) -> BoxFuture<'static, lark_channel::Result<HttpResponse>> {
            let response = {
                let mut state = self.state.lock().unwrap();
                state.calls.push(request);
                state
                    .responses
                    .pop_front()
                    .expect("mock response for every request")
            };
            Box::pin(async move { Ok(response) })
        }
    }

    struct CaptureStream {
        cards: Arc<Mutex<Vec<Value>>>,
    }

    #[async_trait]
    impl BridgeStream for CaptureStream {
        fn message_id(&self) -> &str {
            "om_stream"
        }

        fn is_live(&self) -> bool {
            true
        }

        async fn set_content(&mut self, _content: &str) -> crate::LarkResult<bool> {
            Ok(true)
        }

        async fn set_card(&mut self, card: &Card) -> crate::LarkResult<bool> {
            self.cards.lock().unwrap().push(card.as_value().clone());
            Ok(true)
        }

        async fn finish(&mut self, _content: &str) -> crate::LarkResult<bool> {
            Ok(true)
        }
    }

    fn rendered_card(streaming_mode: bool) -> RenderedCard {
        RenderedCard::from_value(json!({
            "schema": "2.0",
            "config": { "streaming_mode": streaming_mode },
            "body": { "elements": [{ "tag": "markdown", "content": "hi" }] }
        }))
        .expect("valid card")
    }

    #[tokio::test]
    async fn keyed_card_reply_keeps_thread_and_uuid_options() {
        let transport = MockTransport::new(vec![
            HttpResponse::json(
                200,
                json!({
                    "code": 0,
                    "msg": "ok",
                    "tenant_access_token": "tenant-token-1",
                    "expire": 7200
                }),
            ),
            HttpResponse::json(
                200,
                json!({
                    "code": 0,
                    "msg": "ok",
                    "data": { "message_id": "om_reply" }
                }),
            ),
        ]);
        let client = OpenApiClient::new(
            lark_channel::ChannelConfig::new("cli_a", "secret"),
            transport.clone(),
        );
        let sender = MessageSender::new(client);
        let card = Card::from_value(json!({
            "schema": "2.0",
            "body": { "elements": [{ "tag": "markdown", "content": "hi" }] }
        }))
        .expect("valid card");

        let id = card_reply_keyed(
            &sender,
            LarkMessageId("om_parent".to_owned()),
            card,
            "lk-key",
        )
        .send()
        .await
        .expect("keyed reply");

        assert_eq!(id.0, "om_reply");
        let calls = transport.calls();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[1].body["uuid"], "lk-key");
        assert_eq!(calls[1].body["reply_in_thread"], true);
        assert_eq!(calls[1].body["msg_type"], "interactive");
    }

    #[tokio::test]
    async fn set_card_writes_verbatim_while_set_live_card_enables_streaming() {
        let cards = Arc::new(Mutex::new(Vec::new()));
        let mut stream = LarkStream(Box::new(CaptureStream {
            cards: Arc::clone(&cards),
        }));

        stream
            .set_card(&rendered_card(false))
            .await
            .expect("final card");
        stream
            .set_live_card(&rendered_card(false))
            .await
            .expect("live card");

        let cards = cards.lock().unwrap();
        assert_eq!(cards.len(), 2);
        assert_eq!(cards[0]["config"]["streaming_mode"], false);
        assert!(cards[0]["config"].get("streaming_config").is_none());
        assert_eq!(cards[1]["config"]["streaming_mode"], true);
        assert!(cards[1]["config"]["streaming_config"].is_object());
    }
}
