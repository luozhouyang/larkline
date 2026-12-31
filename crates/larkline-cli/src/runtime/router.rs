//! Cross-context event routing in the CLI composition root.

use std::sync::Arc;

use larkline_comments::domain::is_file_comment_event;
use larkline_contract::model::action::CardActionEvent;
use larkline_kernel::domain::message::InboundMessage;
use larkline_meeting::ports::ImReplyTarget;
use larkline_meeting::{MEETING_DENIED_KEY, MEETING_DISABLED_KEY, MEETING_NOT_READY_KEY};
use serde_json::Value;

use crate::runtime::Runtime;

pub type RuntimeEventRouter = Runtime;

impl Runtime {
    pub async fn handle_inbound_message(self: &Arc<Self>, message: InboundMessage) {
        if !self.core.message_allowed(&message) {
            return;
        }
        // Allow media-only messages (image/file/audio/video) whose normalized
        // text is empty but `resources` is non-empty.
        if message.text.trim().is_empty() && message.resources.is_empty() {
            return;
        }
        // Strip leading `@Bot` mentions before matching `/meeting` so group
        // invocations like `@Bot /meeting join ...` route properly.
        let bot_open_id = self.core.bot_open_id();
        let stripped = larkline_core::policy::strip_bot_mentions(
            &message.text,
            &message,
            bot_open_id.as_deref(),
        );
        let text = stripped.trim();
        let command = text.split_whitespace().next().unwrap_or_default();
        if command == "/meeting" {
            let scope = larkline_core::chat::scope_key(&message);
            // Deduplicate WebSocket redeliveries before executing `/meeting`.
            match self
                .core
                .mark_inbound_seen(&message.message_id.0, &scope)
                .await
            {
                Ok(true) => {}
                Ok(false) => {
                    tracing::info!(
                        message_id = %message.message_id.0,
                        scope = %scope,
                        "duplicate inbound /meeting message ignored"
                    );
                    return;
                }
                Err(error) => {
                    tracing::warn!(%error, "cannot record inbound /meeting idempotency key");
                }
            }
            let args = text
                .get(command.len()..)
                .unwrap_or_default()
                .trim()
                .to_string();
            // `/meeting join|ask|notes` can perform REST calls or run the
            // agent for up to `RUN_TIMEOUT`; track the detached task so
            // shutdown aborts/drains it cleanly.
            let runtime = Arc::clone(self);
            let handle = tokio::spawn(async move {
                let reply = runtime.handle_meeting_command(&message, &args).await;
                if reply.is_empty() {
                    return;
                }
                let scope = larkline_core::chat::scope_key(&message);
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
            self.track_detached_task(handle.abort_handle());
            return;
        }
        self.core.handle_message(message).await;
    }

    async fn handle_meeting_command(
        self: &Arc<Self>,
        message: &InboundMessage,
        args: &str,
    ) -> String {
        let profile = self.core.live_profile();
        let config = larkline_meeting::domain::config_from_profile(&profile);
        let scope = larkline_core::chat::scope_key(message);
        let locale = self.core.localizer_for_scope(&scope).await;
        if !config.enabled {
            return locale.t(MEETING_DISABLED_KEY, &[]);
        }
        let sender = if message.sender.open_id.is_empty() {
            message.sender_id.0.as_str()
        } else {
            message.sender.open_id.as_str()
        };
        if !self.core.can_run_admin_command(sender).await {
            tracing::info!(command = "/meeting", "admin-deny");
            return locale.t(MEETING_DENIED_KEY, &[]);
        }
        // Only discard the scope's pending queue after verifying meetings are
        // enabled and the sender is authorized.
        self.core.discard_pending(&scope);
        if !self.start_meeting() {
            return locale.t(MEETING_NOT_READY_KEY, &[]);
        }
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

    pub async fn handle_card_action_event(&self, action: &CardActionEvent) -> Option<String> {
        self.core.handle_card_action(action).await
    }

    pub async fn handle_unknown_raw(self: &Arc<Self>, raw: &Value) {
        if is_file_comment_event(raw) {
            tracing::info!("inbound file-comment event");
            let comments = Arc::clone(&self.comments);
            let raw = raw.clone();
            let handle = tokio::spawn(async move {
                comments.handle_comment_mention(&raw).await;
            });
            self.track_detached_task(handle.abort_handle());
        } else if self.meeting_is_started() && self.meeting.handle_push(raw) {
            tracing::debug!("routed meeting event");
        } else {
            tracing::debug!("ignoring unhandled event type");
        }
    }
}
