use super::*;

impl CoreRuntime {
    /// Handle an inbound message after the CLI composition root has claimed
    /// cross-context commands (such as `/meeting`) that it routes elsewhere.
    pub async fn handle_message(self: &Arc<Self>, message: InboundMessage) {
        if !self.message_allowed(&message) {
            return;
        }
        if message.text.trim().is_empty() {
            return;
        }
        let text = policy::strip_bot_mentions(&message.text, &message, self.bot_open_id.as_deref());
        // Resolve once for command side effects; `scope_key` is pure, so the
        // command handlers can resolve the same scope from the same message.
        let scope = scope_key(&message);
        match self
            .durable
            .mark_inbound_seen(&message.message_id.0, &scope)
            .await
        {
            Ok(true) => {}
            Ok(false) => {
                self.metrics.duplicate_inbound();
                tracing::info!(
                    message_id = %message.message_id.0,
                    scope = %scope,
                    "duplicate inbound message event ignored"
                );
                return;
            }
            Err(error) => {
                tracing::warn!(%error, "cannot record inbound message idempotency key");
            }
        }

        if let Some(outcome) = self.handle_command(&message, &text).await {
            let locale = self.localizer_for_scope(&scope).await;
            // Command handlers already return localized reply strings.
            let localized_reply = outcome.reply;
            // Boundary/location commands bypass the debounce queue and drop
            // anything waiting for this scope (TS: `pending.cancel(scope)`).
            // Non-interrupting `/session show|model|effort` keep queued
            // messages because they neither interrupt the run nor reset its
            // context.
            let command = text.split_whitespace().next().unwrap_or_default();
            let args = text.get(command.len()..).unwrap_or_default().trim();
            if crate::commands::preserves_pending(command, args) {
                tracing::debug!(
                    command,
                    scope = %scope,
                    "keeping pending queue for non-interrupting command"
                );
            } else {
                self.discard_pending(&scope);
            }
            // A command that already sent its own output (the no-argument
            // `/new` wizard card, or a direct `/new <args>` creation whose
            // success reply was sent by the provisioner) returns an empty
            // reply: do not send an empty text message in its place.
            let card = match outcome.card {
                Some(card) => Some(card),
                // `/new` has its own wizard/result cards; its direct-argument
                // validation errors stay plain text so the caller sees the
                // parser error immediately.
                None if command != "/new" && !localized_reply.trim().is_empty() => {
                    let title = locale.t(crate::commands::command_card_title_key(command), &[]);
                    let input = larkline_contract::presentation::cards::CommandCardInput {
                        command,
                        title: &title,
                        body: &localized_reply,
                        locale,
                    };
                    Some(self.cards.command_card(&input))
                }
                None => None,
            };
            if let Some(card) = card {
                if let Err(err) = reply::send_card(
                    &*self.transport,
                    &scope,
                    &message.chat_id.0,
                    Some(message.message_id.0.as_str()),
                    &card,
                )
                .await
                {
                    tracing::warn!(error = %err, "cannot send command card");
                    if !localized_reply.is_empty() {
                        let _ = reply::send_text(
                            &*self.transport,
                            &scope,
                            &message.chat_id.0,
                            Some(message.message_id.0.as_str()),
                            localized_reply.clone(),
                        )
                        .await;
                    }
                }
                return;
            }
            let reply = localized_reply;
            if reply.is_empty() {
                return;
            }
            // Topic scopes reply to the triggering message with
            // `reply_in_thread`; everything else stays a top-level send.
            if let Err(err) = reply::send_text(
                &*self.transport,
                &scope,
                &message.chat_id.0,
                Some(message.message_id.0.as_str()),
                reply,
            )
            .await
            {
                tracing::warn!(error = %err, "cannot send command reply");
            }
            return;
        }

        self.enqueue(message);
    }
}
