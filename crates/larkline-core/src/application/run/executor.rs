use super::*;

impl CoreRuntime {
    // `scope` (run/card-stop scope) and `chat_id` (reply target) differ for
    // topic runs, so both stay explicit rather than being re-derived.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn finalize(
        &self,
        scope: &str,
        chat_id: &str,
        streaming: &mut Option<Box<dyn PlatformStream>>,
        message_id: Option<&str>,
        source_message_id: Option<&str>,
        view: &RunView,
        reply_mode: MessageReplyMode,
        started: Instant,
        paused: bool,
        agent: AgentKind,
        conversation: Option<&crate::domain::view_model::ConversationView>,
    ) {
        let mut profile = self.live_profile();
        profile.agent_kind = agent;
        // With durable persistence enabled, the final answer is persisted as a
        // platform effect before any network call. The outbox dispatcher then
        // delivers with retries while the agent process is already done. Close
        // any live CardKit streaming entity first (empty finish writes nothing)
        // so a later retried card update is not competing with streaming mode.
        if self.durable.is_some() {
            if let Some(handle) = streaming.as_mut() {
                let _ = handle.finish("").await;
            }
            let destination = chat_id;
            let payload = match reply_mode {
                MessageReplyMode::Text => serde_json::json!({
                    "kind": "text",
                    "scope": scope,
                    "chat_id": chat_id,
                    "source_message_id": source_message_id,
                    "text": text_final_body(&profile, view),
                }),
                MessageReplyMode::Markdown => serde_json::json!({
                    "kind": if !paused && message_id.is_some() { "card_update" } else { "markdown" },
                    "scope": scope,
                    "chat_id": chat_id,
                    "source_message_id": source_message_id,
                    "message_id": message_id,
                    "card": (!paused && message_id.is_some()).then(|| build_markdown_card(&profile, view, true).into_value()),
                    "markdown": markdown_final_body(&profile, view),
                }),
                MessageReplyMode::Card => {
                    let card = conversation
                        .map(|conversation| self.cards.render_conversation_card(conversation))
                        .unwrap_or_else(|| self.final_card(view, started, agent));
                    serde_json::json!({
                        "kind": if !paused && message_id.is_some() { "card_update" } else { "card" },
                        "scope": scope,
                        "chat_id": chat_id,
                        "source_message_id": source_message_id,
                        "message_id": message_id,
                        "card": card,
                    })
                }
            };
            if self
                .durable_enqueue_platform_effect(destination, payload)
                .await
            {
                return;
            }
        }
        // Text mode has no progress message at all: post the full rendered
        // answer (including terminal notices such as "⏹ 已被中断").
        if reply_mode == MessageReplyMode::Text {
            let body = text_final_body(&profile, view);
            if let Err(err) =
                reply::send_text(&*self.transport, scope, chat_id, source_message_id, body).await
            {
                tracing::warn!(error = %err, chat = %chat_id, "cannot send final answer");
            }
            return;
        }

        let format = CardFormat::for_reply_mode(reply_mode).expect("card reply mode");
        // The card became a paused frame at the safe age: it must not be
        // updated again, and the answer goes out as its own message/card.
        if !paused {
            if let Some(handle) = streaming.as_mut() {
                match format {
                    CardFormat::Markdown => {
                        let body = markdown_final_body(&profile, view);
                        match handle.finish(&body).await {
                            Ok(true) => return,
                            Ok(false) => {
                                tracing::debug!(
                                    "streaming markdown window closed; trying the message-level final frame"
                                );
                            }
                            Err(err) => {
                                tracing::warn!(
                                    error = %err,
                                    "final streaming markdown update failed; trying the message-level final frame"
                                );
                            }
                        }
                        if self
                            .update_card(scope, message_id, view, started, format, agent)
                            .await
                        {
                            return;
                        }
                    }
                    CardFormat::Rich => {
                        // Whole-card PUT with streaming mode off and no stop
                        // button (build_card omits the button when `stop` is
                        // None). set_card applies the card safe-age guard.
                        let card = self.final_card(view, started, agent);
                        match handle.set_card(&card).await {
                            Ok(true) => return,
                            Ok(false) => {
                                tracing::debug!(
                                    "streaming card window closed; trying the message-level final frame"
                                );
                            }
                            Err(err) => {
                                tracing::warn!(
                                    error = %err,
                                    "final streaming card update failed; trying the message-level final frame"
                                );
                            }
                        }
                        if self
                            .update_card(scope, message_id, view, started, format, agent)
                            .await
                        {
                            return;
                        }
                    }
                }
            } else if started.elapsed() < self.card_safe_age
                && self
                    .update_card(scope, message_id, view, started, format, agent)
                    .await
            {
                return;
            }
        }

        match format {
            CardFormat::Markdown => {
                // Full answer, no 4k bridge cap; markdown keeps the TS text
                // renderer's formatting (reasoning/tools per profile).
                let body = markdown_final_body(&profile, view);
                if let Err(err) =
                    reply::send_markdown(&*self.transport, scope, chat_id, source_message_id, body)
                        .await
                {
                    tracing::warn!(error = %err, chat = %chat_id, "cannot send final markdown answer");
                }
            }
            CardFormat::Rich => {
                // Post-expiry (or card-dead) delivery: the paused/failed card
                // keeps its note, and the complete answer goes out as a fresh
                // card. A card send failure falls back to markdown rather than
                // losing the answer.
                let card = self.final_card(view, started, agent);
                match reply::send_card(&*self.transport, scope, chat_id, source_message_id, &card)
                    .await
                {
                    Ok(_) => {}
                    Err(err) => {
                        tracing::warn!(
                            error = %err,
                            chat = %chat_id,
                            "cannot send final card; falling back to a markdown message"
                        );
                        let body = markdown_final_body(&profile, view);
                        if let Err(err) = reply::send_markdown(
                            &*self.transport,
                            scope,
                            chat_id,
                            source_message_id,
                            body,
                        )
                        .await
                        {
                            tracing::warn!(error = %err, chat = %chat_id, "cannot send final answer");
                        }
                    }
                }
            }
        }
    }

    /// The progress card created before the agent starts.
    pub(super) fn initial_card(
        &self,
        scope: &str,
        profile: &ProfileConfig,
        view: &RunView,
        started: Instant,
        format: CardFormat,
    ) -> RenderedCard {
        match format {
            // The rich card is interactive from the first frame: a live run
            // always has its signed stop button (TS renders it while running).
            CardFormat::Rich => {
                let token = (!view.finished).then(|| self.tokens.sign(scope, "stop"));
                build_card(
                    self.cards.as_ref(),
                    profile,
                    view,
                    "启动中",
                    started,
                    token.as_deref().map(|token| (scope, token)),
                )
            }
            CardFormat::Markdown => build_markdown_card(profile, view, false),
        }
    }

    /// Push the current view to the run card.
    ///
    /// While the CardKit entity is live the whole card is PUT back through
    /// [`crate::ports::platform::PlatformStream::set_card`]. Once it is expired, finished, or a write
    /// failed, the same message is updated through the message API for the
    /// rest of the run (and only inside the safe window).
    pub(super) async fn refresh_card(
        &self,
        scope: &str,
        streaming: &mut Option<Box<dyn PlatformStream>>,
        message_id: Option<&str>,
        view: &RunView,
        started: Instant,
        style: CardStyle,
    ) {
        let CardStyle { format, agent } = style;
        if let Some(handle) = streaming.as_mut()
            && handle.is_live()
        {
            let card = self.live_card_for(scope, view, started, format, agent);
            match handle.set_live_card(&card).await {
                Ok(true) => return,
                Ok(false) => {
                    tracing::debug!(
                        "streaming card window closed; falling back to message updates"
                    );
                }
                Err(err) => {
                    tracing::warn!(
                        error = %err,
                        "streaming card update failed; falling back to message updates"
                    );
                }
            }
        }
        if started.elapsed() < self.card_safe_age {
            self.update_card(scope, message_id, view, started, format, agent)
                .await;
        }
    }

    /// Write the one-time paused frame at the configured card safe age.
    ///
    /// The run continues; after this frame the progress message is never
    /// touched again, and the full answer is sent separately by `finalize`.
    pub(super) async fn pause_progress(
        &self,
        scope: &str,
        streaming: &mut Option<Box<dyn PlatformStream>>,
        message_id: Option<&str>,
        view: &RunView,
        started: Instant,
        style: CardStyle,
    ) {
        let CardStyle { format, agent } = style;
        let mut profile = self.live_profile();
        profile.agent_kind = agent;
        let card = match format {
            CardFormat::Rich => paused_rich_card(self.cards.as_ref(), &profile, view, started),
            CardFormat::Markdown => build_markdown_card(&profile, view, true),
        };
        let mut written = false;
        if let Some(handle) = streaming.as_mut() {
            match handle.set_card(&card).await {
                Ok(true) => written = true,
                Ok(false) => tracing::debug!(
                    "streaming card window closed before the pause frame was written"
                ),
                Err(err) => tracing::warn!(
                    error = %err,
                    "paused card update failed; trying the message-level update"
                ),
            }
        }
        if !written
            && let Some(message_id) = message_id
            && let Err(err) = self.transport.update_card_message(message_id, &card).await
        {
            tracing::warn!(error = %err, "paused message-card update failed");
        }
        tracing::info!(
            scope,
            format = ?format,
            "progress card paused at the card safe age"
        );
    }

    /// Send the standalone permission-approval card.
    ///
    /// Two signed buttons (allow / deny) bind the scope, the operator allowed
    /// to answer, the request id and the decision. The card is a normal
    /// non-streaming message: it can outlive the 8.5-minute progress window and
    /// a new message is what notifies the user that the agent is waiting.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn send_approval_card(
        &self,
        scope: &str,
        chat_id: &str,
        source_message_id: &str,
        run_id: u64,
        operator: &str,
        context: &str,
        request: &PendingApproval,
        allow_session: bool,
    ) -> Option<String> {
        let allow_action = approval_action("allow", &request.request_id, operator, run_id);
        let deny_action = approval_action("deny", &request.request_id, operator, run_id);
        let session_action = allow_session
            .then(|| approval_action("allow_session", &request.request_id, operator, run_id));
        let session_token = session_action
            .as_ref()
            .map(|action| self.tokens.sign(scope, action));
        let (input_json, input_truncated) = approval_input_json(&request.input);
        let input_preview = approval_input_preview(&request.tool_name, &request.input);
        let timeout_minutes = self.approval_timeout.as_secs().div_ceil(60).max(1);
        let card = self.cards.approval_card(&ApprovalCardInput {
            scope,
            operator,
            run_id,
            request_id: &request.request_id,
            tool_name: &request.tool_name,
            context: Some(context),
            description: request.description.as_deref(),
            input_preview: &input_preview,
            input_json: &input_json,
            input_truncated,
            allow_action: &allow_action,
            allow_token: &self.tokens.sign(scope, &allow_action),
            deny_action: &deny_action,
            deny_token: &self.tokens.sign(scope, &deny_action),
            session_action: session_action.as_deref(),
            session_token: session_token.as_deref(),
            timeout_minutes,
        });
        match reply::send_card(
            &*self.transport,
            scope,
            chat_id,
            Some(source_message_id),
            &card,
        )
        .await
        {
            Ok(id) => {
                tracing::info!(
                    scope,
                    request_id = %request.request_id,
                    tool = %request.tool_name,
                    "approval card sent"
                );
                Some(id.0)
            }
            Err(err) => {
                tracing::warn!(error = %err, "cannot send the approval card");
                None
            }
        }
    }

    /// Deliver one approval choice and build the wait outcome. Used by both
    /// the normal decision branch and the timeout-boundary drain.
    pub(super) async fn finish_approval(
        &self,
        process: &mut dyn crate::ports::agent::AgentRun,
        request: &PendingApproval,
        allow_session: bool,
        choice: PermissionChoice,
        by: String,
    ) -> ApprovalWait {
        let effective_choice = if choice == PermissionChoice::AllowSession && !allow_session {
            PermissionChoice::Deny
        } else {
            choice
        };
        let response = match effective_choice {
            PermissionChoice::Allow => PermissionResponse::Allow {
                updated_input: request.input.clone(),
            },
            PermissionChoice::AllowSession => PermissionResponse::AllowForSession {
                updated_input: request.input.clone(),
                updated_permissions: request.suggestions.clone(),
            },
            PermissionChoice::Deny => PermissionResponse::Deny {
                message: "用户拒绝了该操作。".to_string(),
            },
        };
        if let Err(err) = process
            .respond_to_permission(&request.request_id, response)
            .await
        {
            tracing::warn!(error = %err, "cannot deliver the approval decision");
            return ApprovalWait::Interrupted;
        }
        ApprovalWait::Answered {
            choice: effective_choice,
            by,
        }
    }

    /// Wait for the user's decision, the timeout, or `/stop`.
    ///
    /// The run loop is not reading stdout here: the agent is blocked on the
    /// permission response, so there is no event to lose. The progress card is
    /// deliberately not rolled over mid-wait; if its safe age elapses, the next
    /// loop tick rolls it over immediately after the decision.
    pub(super) async fn wait_for_approval(
        &self,
        process: &mut dyn crate::ports::agent::AgentRun,
        rx: &mut tokio::sync::mpsc::UnboundedReceiver<InteractionDecision>,
        interrupt: &Arc<RunInterrupt>,
        request: &PendingApproval,
        allow_session: bool,
    ) -> ApprovalWait {
        let deadline = tokio::time::Instant::now() + self.approval_timeout;
        loop {
            tokio::select! {
                biased;
                _ = interrupt.wait() => return ApprovalWait::Interrupted,
                decision = rx.recv() => {
                    let Some(decision) = decision else {
                        // The broker was dropped (run removed): treat it as a
                        // stop so the loop kills the child and finalizes.
                        return ApprovalWait::Interrupted;
                    };
                    let InteractionDecision::Approval { request_id, choice, by } = decision else {
                        // A stale question click, or an answer for another
                        // interaction; only one is active at a time.
                        continue;
                    };
                    if request_id != request.request_id {
                        // A stale click for an already-answered request.
                        continue;
                    }
                    return self
                        .finish_approval(process, request, allow_session, choice, by)
                        .await;
                }
                _ = tokio::time::sleep_until(deadline) => {
                    // A click can race the timeout; prefer a decision already
                    // sitting in the channel before writing the denial.
                    while let Ok(decision) = rx.try_recv() {
                        if let InteractionDecision::Approval { request_id, choice, by } = decision
                            && request_id == request.request_id {
                                return self
                                    .finish_approval(
                                        process,
                                        request,
                                        allow_session,
                                        choice,
                                        by,
                                    )
                                    .await;
                            }
                    }
                    if let Err(err) = process
                        .respond_to_permission(
                            &request.request_id,
                            PermissionResponse::Deny {
                                message: "审批超时，已自动拒绝。".to_string(),
                            },
                        )
                        .await
                    {
                        tracing::warn!(error = %err, "cannot deliver the timeout denial");
                        return ApprovalWait::Interrupted;
                    }
                    tracing::info!(
                        request_id = %request.request_id,
                        "approval timed out; denied automatically"
                    );
                    return ApprovalWait::TimedOut;
                }
            }
        }
    }

    /// Render and send/update a question card for the current selections.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn send_question_card(
        &self,
        scope: &str,
        chat_id: &str,
        source_message_id: &str,
        operator: &str,
        run_id: u64,
        question: &PendingQuestion,
        update: bool,
    ) -> Option<String> {
        let actions: Vec<Vec<(String, String)>> = question
            .questions
            .iter()
            .enumerate()
            .map(|(question_index, item)| {
                item.options
                    .iter()
                    .enumerate()
                    .map(|(option_index, _)| {
                        let action = answer_action(
                            &question.request_id,
                            question_index,
                            option_index,
                            false,
                            operator,
                            run_id,
                        );
                        let token = self.tokens.sign(scope, &action);
                        (action, token)
                    })
                    .collect()
            })
            .collect();
        let mut card_questions = question_card_questions(&question.questions, &actions);
        for (index, card_question) in card_questions.iter_mut().enumerate() {
            card_question.selected = question.selected[index].clone();
            card_question.locked = question.locked[index];
        }
        let all_selected =
            question.questions.iter().enumerate().all(|(index, item)| {
                !item.options.is_empty() && !question.selected[index].is_empty()
            });
        let any_multi = question.questions.iter().any(|item| item.multi_select);
        let submit_action = (any_multi && all_selected).then(|| {
            let action = answer_action(&question.request_id, 0, 0, true, operator, run_id);
            let token = self.tokens.sign(scope, &action);
            (action, token)
        });
        let timeout_minutes = self.approval_timeout.as_secs().div_ceil(60).max(1);
        let card = self.cards.question_card(&QuestionCardInput {
            scope,
            operator,
            run_id,
            request_id: &question.request_id,
            questions: &card_questions,
            submit_action: submit_action
                .as_ref()
                .map(|(action, token)| (action.as_str(), token.as_str())),
            timeout_minutes,
        });
        if update && let Some(message_id) = question.card_message_id.as_deref() {
            if let Err(err) = self.transport.update_card_message(message_id, &card).await {
                tracing::warn!(error = %err, "cannot update the question card");
            }
            return Some(message_id.to_string());
        }
        match reply::send_card(
            &*self.transport,
            scope,
            chat_id,
            Some(source_message_id),
            &card,
        )
        .await
        {
            Ok(id) => Some(id.0),
            Err(err) => {
                tracing::warn!(error = %err, "cannot send the question card");
                None
            }
        }
    }
}
