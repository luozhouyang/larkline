use super::*;

impl CoreRuntime {
    /// Handle an inbound message after the CLI composition root has claimed
    /// cross-context commands (such as `/meeting`) that it routes elsewhere.
    pub async fn handle_message(self: &Arc<Self>, mut message: InboundMessage) {
        if !self.message_allowed(&message) {
            return;
        }
        if message.text.trim().is_empty() && message.resources.is_empty() {
            return;
        }
        let bot_open_id = self.bot_open_id();
        let text = policy::strip_bot_mentions(&message.text, &message, bot_open_id.as_deref());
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

        let command = text.split_whitespace().next().unwrap_or_default();
        let args = text.get(command.len()..).unwrap_or_default().trim();
        let is_known_command = crate::commands::router::is_owned_command(command);
        let is_admin_only = crate::commands::router::is_admin_command(command)
            || (command == "/config" && !args.is_empty());
        let sender = message_sender_id(&message);
        // For interrupting/context-resetting commands issued by an authorized
        // caller, discard queued messages BEFORE awaiting command I/O so the
        // pending driver cannot launch a stale batch mid-command; unauthorized
        // users cannot wipe another user's pending queue.
        let discarded_early = if is_known_command
            && !crate::commands::preserves_pending(command, args)
            && !matches!(command, "/raw" | "/meeting")
            && (!is_admin_only || self.can_run_admin_command(sender).await)
        {
            self.discard_pending(&scope);
            true
        } else {
            false
        };

        if let Some(outcome) = self.handle_command(&message, &text).await {
            let locale = self.localizer_for_scope(&scope).await;
            // Command handlers already return localized reply strings.
            let localized_reply = outcome.reply;
            if crate::commands::preserves_pending(command, args) {
                tracing::debug!(
                    command,
                    scope = %scope,
                    "keeping pending queue for non-interrupting command"
                );
            } else if !discarded_early
                && (!is_admin_only || self.can_run_admin_command(sender).await)
            {
                self.discard_pending(&scope);
            }
            // A command that already sent its own output (the no-argument
            // `/new` wizard card, or a direct `/new <args>` creation whose
            // success reply was sent by the provisioner) returns an empty
            // reply: do not send an empty text message in its place.
            let cards = match outcome.card {
                Some(card) => Some(self.cards.split_card(&card)),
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
                        icon_token: crate::commands::command_card_icon_token(command),
                    };
                    Some(self.cards.command_cards(&input))
                }
                None => None,
            };
            if let Some(cards) = cards.filter(|cards| !cards.is_empty()) {
                if let Err(err) = reply::send_cards(
                    &*self.transport,
                    &scope,
                    &message.chat_id.0,
                    Some(message.message_id.0.as_str()),
                    &cards,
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

        // Provider-command routing and explicit literal escape hatches.
        let trimmed = text.trim();
        if let Some(literal) = raw_escape_text(trimmed) {
            if literal.is_empty() {
                let locale = self.localizer_for_scope(&scope).await;
                let reply = locale.t("commands.agent.raw_usage", &[]);
                let _ = reply::send_text(
                    &*self.transport,
                    &scope,
                    &message.chat_id.0,
                    Some(message.message_id.0.as_str()),
                    reply,
                )
                .await;
                return;
            }
            // Keep a marker in `raw_content` so `run_batch` knows this message
            // was explicitly escaped via `//` or `/raw` and must NOT be
            // misclassified as a `raw_provider_command` (which skips prompt
            // context, attachments, and `/plan` instructions).
            message.text = literal;
            message.raw_content = "__larkline_escaped_literal__".to_string();
            self.enqueue(message);
            return;
        }
        if trimmed.starts_with('/') {
            let locale = self.localizer_for_scope(&scope).await;
            let command_name = trimmed
                .split_whitespace()
                .next()
                .unwrap_or_default()
                .trim_start_matches('/');
            let effective = self.resolve_effective_settings(&scope, false).await;
            let snapshot = crate::commands::session::command_snapshot(
                self,
                &scope,
                effective.agent,
                effective.cwd.as_path(),
            )
            .await;
            let advertised = snapshot
                .available_commands
                .iter()
                .any(|command| command.name.eq_ignore_ascii_case(command_name));
            if advertised {
                message.text = text.clone();
                self.enqueue(message);
                return;
            }
            let reply = larkline_i18n::tr!(
                locale,
                "commands.agent.unknown_slash",
                command = format!("/{command_name}")
            );
            let _ = reply::send_text(
                &*self.transport,
                &scope,
                &message.chat_id.0,
                Some(message.message_id.0.as_str()),
                reply,
            )
            .await;
            return;
        }

        self.enqueue(message);
    }
}

fn raw_escape_text(text: &str) -> Option<String> {
    if let Some(rest) = text.strip_prefix("//") {
        return Some(format!("/{rest}"));
    }
    if let Some(rest) = text.strip_prefix("/raw")
        && (rest.is_empty() || rest.starts_with(char::is_whitespace))
    {
        return Some(rest.trim_start().to_string());
    }
    None
}
