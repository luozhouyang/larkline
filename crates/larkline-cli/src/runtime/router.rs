//! Cross-context event routing in the CLI composition root.

use std::sync::Arc;

use larkline_comments::domain::is_file_comment_event;
use larkline_contract::model::action::CardActionEvent;
use larkline_kernel::domain::message::InboundMessage;
use larkline_meeting::ports::ImReplyTarget;
use larkline_meeting::{MEETING_DENIED_REPLY, MEETING_DISABLED_REPLY, MEETING_NOT_READY_REPLY};
use serde_json::Value;

use crate::runtime::Runtime;

pub type RuntimeEventRouter = Runtime;

impl Runtime {
    pub async fn handle_inbound_message(self: &Arc<Self>, message: InboundMessage) {
        if !self.core.message_allowed(&message) {
            return;
        }
        let text = message.text.trim();
        if text.is_empty() {
            return;
        }
        let command = text.split_whitespace().next().unwrap_or_default();
        if command == "/meeting" {
            let scope = larkline_core::run::scope_key(&message);
            self.core.discard_pending(&scope);
            // `/meeting join|ask|notes` can perform REST calls or run the
            // agent for up to `RUN_TIMEOUT`; detach it so the WebSocket event
            // loop keeps acknowledging frames and heartbeats.
            let runtime = Arc::clone(self);
            tokio::spawn(async move {
                let reply = runtime.handle_meeting_command(&message).await;
                if reply.is_empty() {
                    return;
                }
                let scope = larkline_core::run::scope_key(&message);
                runtime
                    .core
                    .send_text_reply_with_target(
                        &message.chat_id.0,
                        Some(&scope),
                        Some(&message.message_id.0),
                        &reply,
                    )
                    .await;
            });
            return;
        }
        self.core.handle_message(message).await;
    }

    async fn handle_meeting_command(self: &Arc<Self>, message: &InboundMessage) -> String {
        let profile = self.core.live_profile();
        let config = larkline_meeting::domain::config_from_profile(&profile);
        let scope = larkline_core::run::scope_key(message);
        let locale = self.core.display_locale_for_scope(&scope).await;
        if !config.enabled {
            return larkline_i18n::translate_text(locale, MEETING_DISABLED_REPLY);
        }
        let sender = if message.sender.open_id.is_empty() {
            message.sender_id.0.as_str()
        } else {
            message.sender.open_id.as_str()
        };
        if !self.core.can_run_admin_command(sender).await {
            tracing::info!(command = "/meeting", "admin-deny");
            return larkline_i18n::translate_text(locale, MEETING_DENIED_REPLY);
        }
        if !self.start_meeting() {
            return larkline_i18n::translate_text(locale, MEETING_NOT_READY_REPLY);
        }
        let text = message.text.trim();
        let command = text.split_whitespace().next().unwrap_or_default();
        let args = text.get(command.len()..).unwrap_or_default().trim();
        self.meeting
            .handle_command_with_reply(
                args,
                sender,
                &message.chat_id.0,
                ImReplyTarget {
                    scope: Some(&scope),
                    parent_message_id: Some(&message.message_id.0),
                },
            )
            .await
    }

    pub async fn handle_card_action_event(&self, action: CardActionEvent) -> Option<String> {
        self.core.handle_card_action(&action).await
    }

    pub async fn handle_unknown_raw(self: &Arc<Self>, raw: &Value) {
        if is_file_comment_event(raw) {
            tracing::info!("inbound file-comment event");
            let comments = Arc::clone(&self.comments);
            let raw = raw.clone();
            tokio::spawn(async move {
                comments.handle_comment_mention(&raw).await;
            });
        } else if self.meeting_is_started() && self.meeting.handle_push(raw) {
            tracing::debug!("routed meeting event");
        } else {
            tracing::debug!("ignoring unhandled event type");
        }
    }
}
