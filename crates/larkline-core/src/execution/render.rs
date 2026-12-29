use crate::chat::{BRIDGE_CALLBACK_MARKER, BRIDGE_TOKEN_FIELD};
use crate::presentation::text::{TextFormat, TextRenderOptions, render_conversation_text};
use larkline_contract::model::action::CardActionEvent;
use larkline_contract::model::view_model::ConversationView;
use larkline_kernel::config::{
    MessageReplyMode, ProfileConfig, ProfileMode, ReasoningDisplay, TenantBrand,
};
use larkline_kernel::domain::message::{
    ChatType, InboundMessage, MessageSenderInfo, MessageSenderType,
};
use serde_json::Value;

/// How the progress message is rendered for a reply mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CardFormat {
    /// Full interactive card: answer, tool panel, footer and stop button.
    Rich,
    /// Lightweight streaming markdown card: collapsible process panels plus a
    /// streamable answer element, without the rich card's interactive controls.
    Markdown,
}

impl CardFormat {
    pub(crate) fn for_reply_mode(mode: MessageReplyMode) -> Option<Self> {
        match mode {
            MessageReplyMode::Card => Some(Self::Rich),
            MessageReplyMode::Markdown => Some(Self::Markdown),
            MessageReplyMode::Text => None,
        }
    }
}

/// Build the rich card for the current view.
///
/// Thin adapter around [`render::render_card`]: it maps the profile preferences
/// and the bridge's signed stop token onto [`CardRenderOptions`] and appends the
/// bridge-only metadata note (agent · status · elapsed/tokens). The 30KB
/// degradation policy and every panel/collapse rule live in the renderer; the
/// final/paused frames keep `streaming_mode: false`, and the live CardKit path
/// re-enables streaming with `enable_streaming`.
pub(crate) fn card_reasoning(profile: &ProfileConfig) -> bool {
    profile.reasoning_display() != ReasoningDisplay::Off
}

pub(crate) fn text_render_options(
    profile: &ProfileConfig,
    locale: larkline_i18n::Localizer,
) -> TextRenderOptions {
    TextRenderOptions {
        format: TextFormat::Plain,
        show_tool_calls: profile.show_tool_calls(),
        reasoning: profile.reasoning_display() == ReasoningDisplay::Inline,
        locale,
        ..TextRenderOptions::default()
    }
}

pub(crate) fn markdown_render_options(
    profile: &ProfileConfig,
    locale: larkline_i18n::Localizer,
) -> TextRenderOptions {
    TextRenderOptions {
        format: TextFormat::Markdown,
        show_tool_calls: profile.show_tool_calls(),
        reasoning: profile.reasoning_display() == ReasoningDisplay::Inline,
        locale,
        ..TextRenderOptions::default()
    }
}

pub(crate) fn text_final_body(
    profile: &ProfileConfig,
    view: &ConversationView,
    locale: larkline_i18n::Localizer,
) -> String {
    let body = render_conversation_text(view, &text_render_options(profile, locale));
    if body.trim().is_empty() {
        locale.t("execution.render.no_output", &[])
    } else {
        body
    }
}

pub(crate) fn markdown_final_body(
    profile: &ProfileConfig,
    view: &ConversationView,
    locale: larkline_i18n::Localizer,
) -> String {
    let body = render_conversation_text(view, &markdown_render_options(profile, locale));
    if body.trim().is_empty() {
        locale.t("execution.render.no_output", &[])
    } else {
        body
    }
}

pub(crate) fn tenant_label(tenant: TenantBrand) -> &'static str {
    match tenant {
        TenantBrand::Feishu => "feishu",
        TenantBrand::Lark => "lark",
    }
}

pub(crate) fn reply_mode_label(mode: MessageReplyMode) -> &'static str {
    match mode {
        MessageReplyMode::Card => "card",
        MessageReplyMode::Markdown => "markdown",
        MessageReplyMode::Text => "text",
    }
}

/// Access check for an agent-rendered card click.
///
/// Mirrors the TypeScript dispatcher's `canUseDm`/`canUseGroup` union: the card
/// action event carries no chat mode, so the operator may pass through either
/// the DM allowlist (`allowedUsers`) or the group allowlist (`allowedChats`).
/// Team mode opens usage to everyone. Empty lists fail closed for non-owners.
/// The runtime app owner is allowed through the same policy as admin commands.
pub(crate) fn card_click_allowed(
    profile: &ProfileConfig,
    owner_id: Option<&str>,
    chat_id: &str,
    operator: &str,
) -> bool {
    if profile.mode == ProfileMode::Team {
        return true;
    }
    if profile.access.as_ref().is_some_and(|access| {
        access.admins.iter().any(|id| id == operator)
            || access.allowed_users.iter().any(|id| id == operator)
            || access.allowed_chats.iter().any(|id| id == chat_id)
    }) {
        return true;
    }
    crate::chat::owner::is_runtime_owner(owner_id, operator)
}

/// Remove the bridge markers from a signed agent callback and merge CardKit
/// form values, matching the TypeScript `forwardToAgent`.
pub(crate) fn strip_callback_markers(
    value: &serde_json::Map<String, Value>,
    form_value: Option<&Value>,
) -> Value {
    let mut payload: serde_json::Map<String, Value> = value
        .iter()
        .filter(|(key, _)| {
            key.as_str() != BRIDGE_CALLBACK_MARKER && key.as_str() != BRIDGE_TOKEN_FIELD
        })
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    if let Some(form_value) = form_value {
        payload.insert("form_value".to_string(), form_value.clone());
    }
    Value::Object(payload)
}

/// Synthetic user message carrying a verified card click into the run flow.
pub(crate) fn card_click_message(
    action: &CardActionEvent,
    chat_id: &str,
    operator: &str,
    text: String,
) -> InboundMessage {
    InboundMessage {
        message_id: larkline_kernel::domain::ids::MessageId(
            action
                .card_context
                .as_ref()
                .and_then(|context| context.open_message_id.clone())
                .unwrap_or_default(),
        ),
        chat_id: larkline_kernel::domain::ids::ChatId(chat_id.to_string()),
        // Card action events carry no chat mode; the run prompt reports
        // "unknown" rather than guessing p2p/group.
        chat_type: ChatType::Unknown,
        sender_id: larkline_kernel::domain::ids::OpenId(operator.to_string()),
        sender: MessageSenderInfo {
            open_id: operator.to_string(),
            user_id: action.operator.user_id.clone(),
            union_id: action.operator.union_id.clone(),
            sender_type: MessageSenderType::User,
        },
        message_type: "interactive".to_string(),
        text,
        raw_content: String::new(),
        content: None,
        root_id: None,
        parent_id: None,
        thread_id: None,
        mentions: Vec::new(),
        resources: Vec::new(),
        raw: Value::Null,
    }
}
