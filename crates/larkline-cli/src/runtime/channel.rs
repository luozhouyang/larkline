//! Conversion from lark-channel SDK event types to core boundary types.

use lark_channel::event::{
    CardActionEvent as LarkCardActionEvent, CardActionOperator, CardActionPayload,
};
use lark_channel::message::{
    MessageChatType, MessageMention as LarkMention, MessageSenderInfo as LarkSender,
    MessageSenderType as LarkSenderType, NormalizedMessage,
};
use larkline_contract::model::action::{
    CardActionContext, CardActionEvent, CardActionOperator as CoreOperator,
    CardActionPayload as CorePayload,
};
use larkline_kernel::domain::ids::{ChatId, MessageId, OpenId};
use larkline_kernel::domain::message::{
    ChatType, InboundMessage, MessageMention, MessageSenderInfo, MessageSenderType,
    ResourceDescriptor, ResourceType,
};

fn map_chat_type(value: MessageChatType) -> ChatType {
    match value {
        MessageChatType::P2p => ChatType::P2p,
        MessageChatType::Group => ChatType::Group,
        MessageChatType::Unknown => ChatType::Unknown,
    }
}

fn map_sender_type(value: LarkSenderType) -> MessageSenderType {
    match value {
        LarkSenderType::User => MessageSenderType::User,
        LarkSenderType::Bot => MessageSenderType::Bot,
        LarkSenderType::Unknown => MessageSenderType::Unknown,
    }
}

fn map_sender(value: LarkSender) -> MessageSenderInfo {
    MessageSenderInfo {
        open_id: value.open_id,
        user_id: value.user_id,
        union_id: value.union_id,
        sender_type: map_sender_type(value.sender_type),
    }
}

fn map_mention(value: LarkMention) -> MessageMention {
    MessageMention {
        key: value.key,
        open_id: value.open_id,
        user_id: value.user_id,
        union_id: value.union_id,
        name: value.name,
        mentioned_type: map_sender_type(value.mentioned_type),
    }
}

fn map_resource_type(value: lark_channel::media::ResourceType) -> ResourceType {
    match value {
        lark_channel::media::ResourceType::Image => ResourceType::Image,
        lark_channel::media::ResourceType::File => ResourceType::File,
        lark_channel::media::ResourceType::Folder => ResourceType::Folder,
        lark_channel::media::ResourceType::Audio => ResourceType::Audio,
        lark_channel::media::ResourceType::Media => ResourceType::Media,
        lark_channel::media::ResourceType::Sticker => ResourceType::Sticker,
        _ => ResourceType::Unknown,
    }
}

fn map_resource(value: lark_channel::media::ResourceDescriptor) -> ResourceDescriptor {
    ResourceDescriptor {
        message_id: value.message_id,
        resource_type: map_resource_type(value.resource_type),
        file_key: value.file_key,
        image_key: value.image_key,
        file_name: value.file_name,
        duration_ms: value.duration_ms,
    }
}

pub fn inbound_message(value: NormalizedMessage) -> InboundMessage {
    InboundMessage {
        message_id: MessageId(value.message_id),
        chat_id: ChatId(value.chat_id),
        chat_type: map_chat_type(value.chat_type),
        sender_id: OpenId(value.sender_id),
        sender: map_sender(value.sender),
        message_type: value.message_type,
        text: value.text,
        raw_content: value.raw_content,
        content: value.content,
        root_id: value.root_id,
        parent_id: value.parent_id,
        thread_id: value.thread_id,
        mentions: value.mentions.into_iter().map(map_mention).collect(),
        resources: value.resources.into_iter().map(map_resource).collect(),
        raw: value.raw,
    }
}

pub fn card_action(value: LarkCardActionEvent) -> CardActionEvent {
    let operator: CardActionOperator = value.operator;
    let action: CardActionPayload = value.action;
    CardActionEvent {
        operator: CoreOperator {
            tenant_key: operator.tenant_key,
            user_id: operator.user_id,
            open_id: operator.open_id,
            union_id: operator.union_id,
        },
        action: CorePayload {
            value: action.value,
            form_value: action.form_value,
            raw: action.raw,
        },
        card_context: value.card_context.map(|ctx| CardActionContext {
            url: ctx.url,
            preview_token: ctx.preview_token,
            open_message_id: ctx.open_message_id,
            open_chat_id: ctx.open_chat_id,
            raw: ctx.raw,
        }),
        raw: value.raw,
    }
}
