use super::*;

impl CoreRuntime {
    fn config_option_current<'a>(view: &'a ConversationView, id: &str) -> Option<&'a str> {
        view.config_options
            .iter()
            .find(|option| {
                option.id.eq_ignore_ascii_case(id) || option.name.eq_ignore_ascii_case(id)
            })
            .and_then(|option| option.current.as_deref())
            .map(str::trim)
            .filter(|value| !value.is_empty())
    }

    fn format_card_elapsed(elapsed: std::time::Duration) -> String {
        if elapsed.as_secs() >= 60 {
            let seconds = elapsed.as_secs();
            format!("{}m{:02}s", seconds / 60, seconds % 60)
        } else {
            format!("{:.1}s", elapsed.as_secs_f64())
        }
    }

    pub(super) fn card_metadata_note(
        profile: &ProfileConfig,
        view: &ConversationView,
        started: Instant,
        locale: larkline_i18n::Localizer,
    ) -> String {
        let status = match view.status {
            larkline_contract::model::view_model::ConversationStatus::Running => {
                locale.t("card.metadata.running", &[])
            }
            larkline_contract::model::view_model::ConversationStatus::WaitingForInteraction => {
                locale.t("execution.card.status_waiting", &[])
            }
            larkline_contract::model::view_model::ConversationStatus::Completed => {
                locale.t("card.metadata.completed", &[])
            }
            larkline_contract::model::view_model::ConversationStatus::Failed => {
                locale.t("card.metadata.failed", &[])
            }
            larkline_contract::model::view_model::ConversationStatus::Cancelled => {
                locale.t("card.metadata.cancelled", &[])
            }
            larkline_contract::model::view_model::ConversationStatus::Idle => {
                locale.t("execution.card.status_idle", &[])
            }
        };
        let mut parts = vec![
            profile.agent_kind.display_name().to_string(),
            status,
            Self::format_card_elapsed(started.elapsed()),
        ];
        let model = view
            .model
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .or_else(|| Self::config_option_current(view, "model"));
        if let Some(model) = model {
            parts.push(locale.t("card.metadata.model", &[("model", model)]));
        }
        let effort = view
            .effort
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .or_else(|| Self::config_option_current(view, "effort"));
        if let Some(effort) = effort {
            parts.push(locale.t("card.metadata.effort", &[("effort", effort)]));
        }
        if let Some(output_tokens) = view.usage.output_tokens {
            parts.push(larkline_i18n::tr!(
                locale,
                "card.metadata.output_tokens",
                tokens = output_tokens
            ));
        }
        parts.join(" · ")
    }

    fn markdown_card_options(
        profile: &ProfileConfig,
        view: &ConversationView,
        started: Instant,
        stop: Option<(&str, &str)>,
        locale: larkline_i18n::Localizer,
    ) -> CardRenderOptions {
        CardRenderOptions {
            show_reasoning: card_reasoning(profile),
            show_tools: profile.show_tool_calls(),
            locale,
            metadata_note: Some(Self::card_metadata_note(profile, view, started, locale)),
            stop_value: stop.map(Self::stop_callback_value),
            answer_element_id: Some(STREAMING_ELEMENT_ID.to_string()),
            ..CardRenderOptions::default()
        }
    }

    fn stop_callback_value((scope, token): (&str, &str)) -> serde_json::Value {
        serde_json::json!({
            "__bridge_cb": true,
            "action": "stop",
            "scope": scope,
            "token": token
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn conversation_card(
        &self,
        profile: &ProfileConfig,
        view: &ConversationView,
        format: CardFormat,
        scope: &str,
        started: Instant,
        stop: Option<(&str, &str)>,
        paused: bool,
    ) -> RenderedCard {
        let locale = self.localizer_for_scope(scope).await;
        match format {
            CardFormat::Markdown => self.cards.render_markdown_card(
                view,
                &Self::markdown_card_options(profile, view, started, stop, locale),
            ),
            CardFormat::Rich => {
                let note = Self::card_metadata_note(profile, view, started, locale);
                let options = CardRenderOptions {
                    show_reasoning: card_reasoning(profile),
                    show_tools: profile.show_tool_calls(),
                    locale,
                    metadata_note: Some(note),
                    stop_value: stop.map(Self::stop_callback_value),
                    answer_element_id: Some(STREAMING_ELEMENT_ID.to_string()),
                    max_bytes: 0,
                    summary_override: paused
                        .then_some(locale.t("execution.card.paused_summary", &[])),
                    trailing_note: paused
                        .then(|| locale.t(crate::chat::STREAM_PAUSED_NOTE_KEY, &[])),
                };
                let _ = scope;
                self.cards.render_conversation_card(view, &options)
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn refresh_conversation_card(
        &self,
        scope: &str,
        streaming: &mut Option<Box<dyn PlatformStream>>,
        message_id: Option<&str>,
        profile: &ProfileConfig,
        view: &ConversationView,
        format: CardFormat,
        started: Instant,
        stop: Option<(&str, &str)>,
    ) {
        let card = self
            .conversation_card(profile, view, format, scope, started, stop, false)
            .await;
        if let Some(handle) = streaming.as_mut()
            && handle.is_live()
        {
            match handle.set_live_card(&card).await {
                Ok(true) => return,
                Ok(false) => {
                    tracing::debug!("streaming card window closed; using message updates");
                }
                Err(error) => {
                    tracing::warn!(%error, "cannot update streaming card");
                }
            }
        }
        if let Some(id) = message_id {
            let _ = self.transport.update_card_message(id, &card).await;
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn build_final_reply_payload(
        &self,
        profile: &ProfileConfig,
        scope: &str,
        chat_id: &str,
        source_message_id: &str,
        message_id: Option<&str>,
        view: &ConversationView,
        reply_mode: MessageReplyMode,
        started: Instant,
        paused: bool,
    ) -> serde_json::Value {
        let locale = self.localizer_for_scope(scope).await;
        match reply_mode {
            MessageReplyMode::Text => serde_json::json!({
                "kind": "text",
                "scope": scope,
                "chat_id": chat_id,
                "source_message_id": source_message_id,
                "text": text_final_body(profile, view, locale),
            }),
            MessageReplyMode::Markdown => {
                if !paused && message_id.is_some() {
                    let card = self
                        .conversation_card(
                            profile,
                            view,
                            CardFormat::Markdown,
                            scope,
                            started,
                            None,
                            false,
                        )
                        .await;
                    serde_json::json!({
                        "kind": "card_update",
                        "scope": scope,
                        "chat_id": chat_id,
                        "source_message_id": source_message_id,
                        "message_id": message_id.unwrap_or_default(),
                        "card": card,
                    })
                } else {
                    serde_json::json!({
                        "kind": "markdown",
                        "scope": scope,
                        "chat_id": chat_id,
                        "source_message_id": source_message_id,
                        "markdown": markdown_final_body(profile, view, locale),
                    })
                }
            }
            MessageReplyMode::Card => {
                let card = self
                    .conversation_card(profile, view, CardFormat::Rich, scope, started, None, false)
                    .await;
                if !paused && message_id.is_some() {
                    serde_json::json!({
                        "kind": "card_update",
                        "scope": scope,
                        "chat_id": chat_id,
                        "source_message_id": source_message_id,
                        "message_id": message_id.unwrap_or_default(),
                        "card": card,
                    })
                } else {
                    serde_json::json!({
                        "kind": "card",
                        "scope": scope,
                        "chat_id": chat_id,
                        "source_message_id": source_message_id,
                        "card": card,
                    })
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn finalize_conversation(
        &self,
        scope: &str,
        chat_id: &str,
        streaming: &mut Option<Box<dyn PlatformStream>>,
        message_id: Option<&str>,
        source_message_id: Option<&str>,
        view: &ConversationView,
        reply_mode: MessageReplyMode,
        started: Instant,
        paused: bool,
        agent: AgentKind,
        durable_run: Option<&mut DurableRun>,
        terminal_status: TurnStatus,
        terminal_error: Option<&AgentError>,
    ) -> bool {
        self.record_scope_usage(
            scope,
            &UsageInfo {
                input_tokens: view.usage.input_tokens,
                output_tokens: view.usage.output_tokens,
                cached_input_tokens: view.usage.cached_input_tokens,
                reasoning_output_tokens: view.usage.reasoning_output_tokens,
                cost_usd: view.usage.cost_usd,
            },
        );
        let mut profile = self.live_profile();
        profile.agent_kind = agent;
        let source_id = source_message_id.unwrap_or_default();
        let payload = self
            .build_final_reply_payload(
                &profile, scope, chat_id, source_id, message_id, view, reply_mode, started, paused,
            )
            .await;
        if let Some(handle) = streaming.as_mut() {
            let _ = handle.finish("").await;
        }
        if let Some(run) = durable_run {
            if let Err(error) = run.save_final_reply(&payload).await {
                tracing::warn!(%error, "cannot persist final reply snapshot");
            }
            match run
                .finalize_with_outbox(
                    &self.profile_name,
                    chat_id,
                    payload,
                    terminal_status,
                    terminal_error,
                )
                .await
            {
                Ok(result) if result.turn_updated || result.outbox_enqueued => {
                    if result.outbox_enqueued {
                        self.metrics.outbox_enqueued();
                    }
                    let _ = self.dispatch_outbox_due().await;
                    return true;
                }
                Ok(_) => {
                    tracing::warn!(
                        "final turn transition was rejected; falling back to direct delivery"
                    );
                    run.finish(terminal_status, terminal_error).await;
                }
                Err(error) => {
                    tracing::warn!(
                        %error,
                        "atomic turn/outbox finalization failed; falling back to direct delivery"
                    );
                    self.metrics.transaction_failure();
                    run.finish(terminal_status, terminal_error).await;
                }
            }
        } else {
            let turn_key = format!("run-{}", uuid::Uuid::new_v4());
            match self
                .durable
                .enqueue_platform_effect(&self.profile_name, &turn_key, chat_id, payload)
                .await
            {
                Ok(true) => {
                    self.metrics.outbox_enqueued();
                    let _ = self.dispatch_outbox_due().await;
                    return true;
                }
                Ok(false) => {}
                Err(error) => {
                    tracing::warn!(%error, "cannot enqueue final platform effect; sending directly");
                }
            }
        }
        // Fallback to direct delivery only if durable enqueue failed.
        let locale = self.localizer_for_scope(scope).await;
        match reply_mode {
            MessageReplyMode::Text => reply::send_text(
                &*self.transport,
                scope,
                chat_id,
                source_message_id,
                text_final_body(&profile, view, locale),
            )
            .await
            .is_ok(),
            MessageReplyMode::Markdown => reply::send_markdown(
                &*self.transport,
                scope,
                chat_id,
                source_message_id,
                markdown_final_body(&profile, view, locale),
            )
            .await
            .is_ok(),
            MessageReplyMode::Card => {
                let card = self
                    .conversation_card(
                        &profile,
                        view,
                        CardFormat::Rich,
                        scope,
                        started,
                        None,
                        false,
                    )
                    .await;
                reply::send_card(&*self.transport, scope, chat_id, source_message_id, &card)
                    .await
                    .is_ok()
            }
        }
    }
}
