//! Presentation DTOs and pure labels shared by application and adapters.

pub mod cards;

pub use cards::*;

use larkline_i18n::Localizer;
use larkline_kernel::domain::permission::PermissionOptionKind;

use crate::model::view_model::{ConversationStatus, ConversationView};

/// Card payload byte cap used by renderers and option defaults.
pub const CARD_MAX_BYTES: usize = 30_000;
/// Sanity cap for one rendered answer block.
pub const MAX_CARD_TEXT_CHARS: usize = 100_000;
/// Form field/button name submitted by the `/new` wizard step 1.
pub const NEW_SESSION_FORM_NEXT_BUTTON: &str = "new_session_next";

pub fn conversation_summary(view: &ConversationView, locale: Localizer) -> String {
    let key = match view.status {
        ConversationStatus::Idle => "contract.conversation.status.idle",
        ConversationStatus::Running => "contract.conversation.status.running",
        ConversationStatus::WaitingForInteraction => {
            "contract.conversation.status.waiting_interaction"
        }
        ConversationStatus::Completed => "contract.conversation.status.completed",
        ConversationStatus::Failed => "contract.conversation.status.failed",
        ConversationStatus::Cancelled => "contract.conversation.status.cancelled",
    };
    locale.label(key)
}

pub fn conversation_status(view: &ConversationView, locale: Localizer) -> String {
    conversation_summary(view, locale)
}

/// User-facing label for a permission option kind.
pub fn permission_option_label(
    kind: PermissionOptionKind,
    name: &str,
    locale: Localizer,
) -> Option<String> {
    match kind {
        PermissionOptionKind::AllowOnce => Some(locale.label("contract.permission.allow_once")),
        PermissionOptionKind::AllowAlways => Some(locale.label("contract.permission.allow_always")),
        PermissionOptionKind::RejectOnce => Some(locale.label("contract.permission.reject_once")),
        PermissionOptionKind::RejectAlways => {
            Some(locale.label("contract.permission.reject_always"))
        }
        PermissionOptionKind::Other => {
            let name = name.trim();
            (!name.is_empty()).then(|| name.to_string())
        }
    }
}
