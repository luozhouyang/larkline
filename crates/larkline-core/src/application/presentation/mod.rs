//! Application presentation helpers: pure labels and card input models.

pub mod cards;
pub mod prompt;

pub use cards::*;
pub use prompt::{
    PromptContext, PromptMention, build_agent_prompt, build_agent_prompt_with_attachments,
};

use larkline_i18n::{DisplayLocale, localize_text};
use larkline_kernel::domain::permission::PermissionOptionKind;

use crate::domain::view_model::{ConversationStatus, ConversationView};

/// Card payload byte cap used by renderers and option defaults.
pub const CARD_MAX_BYTES: usize = 30_000;
/// Sanity cap for one rendered answer block.
pub const MAX_CARD_TEXT_CHARS: usize = 100_000;

pub fn conversation_summary(view: &ConversationView) -> &'static str {
    match view.status {
        ConversationStatus::Idle => "空闲",
        ConversationStatus::Running => "运行中",
        ConversationStatus::WaitingForInteraction => "等待交互",
        ConversationStatus::Completed => "已完成",
        ConversationStatus::Failed => "出错",
        ConversationStatus::Cancelled => "已中断",
    }
}

pub fn conversation_status(view: &ConversationView) -> &'static str {
    conversation_summary(view)
}

/// User-facing label for a permission option kind.
pub fn permission_option_label(
    kind: PermissionOptionKind,
    name: &str,
    locale: DisplayLocale,
) -> Option<String> {
    match kind {
        PermissionOptionKind::AllowOnce => Some(localize_text(locale, "允许一次")),
        PermissionOptionKind::AllowAlways => Some(localize_text(locale, "始终允许")),
        PermissionOptionKind::RejectOnce => Some(localize_text(locale, "拒绝一次")),
        PermissionOptionKind::RejectAlways => Some(localize_text(locale, "始终拒绝")),
        PermissionOptionKind::Other => {
            let name = name.trim();
            (!name.is_empty()).then(|| name.to_string())
        }
    }
}
