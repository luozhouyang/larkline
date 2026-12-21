use super::*;

impl Bridge {
    pub(super) fn question_answers(question: &PendingQuestion) -> Vec<QuestionAnswer> {
        question
            .questions
            .iter()
            .enumerate()
            .map(|(index, item)| {
                let text = question
                    .text_answers
                    .get(index)
                    .cloned()
                    .unwrap_or_default();
                QuestionAnswer {
                    question_id: item.id.clone(),
                    answers: if text.trim().is_empty() {
                        question.selected[index]
                            .iter()
                            .filter_map(|option| item.options.get(*option))
                            .map(|option| option.label.clone())
                            .collect()
                    } else {
                        vec![text]
                    },
                }
            })
            .collect()
    }

    pub(super) fn question_answer_pairs(question: &PendingQuestion) -> Vec<(String, String)> {
        question
            .questions
            .iter()
            .enumerate()
            .map(|(index, item)| {
                let answer = question
                    .text_answers
                    .get(index)
                    .cloned()
                    .filter(|text| !text.trim().is_empty())
                    .unwrap_or_else(|| {
                        question.selected[index]
                            .iter()
                            .filter_map(|option| item.options.get(*option))
                            .map(|option| option.label.clone())
                            .collect::<Vec<_>>()
                            .join("、")
                    });
                (item.question.clone(), answer)
            })
            .collect()
    }

    /// Collect a mix of option clicks and free-text input in one card.
    ///
    /// Option clicks only update in-memory state; they do not re-render the
    /// card because that would clear text the user has already typed. The
    /// form submit carries the text inputs and finalizes the answer.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn run_hybrid_question(
        &self,
        scope: &str,
        chat_id: &str,
        source_message_id: &str,
        operator: &str,
        run_id: u64,
        process: &mut AgentProcess,
        rx: &mut tokio::sync::mpsc::UnboundedReceiver<InteractionDecision>,
        interrupt: &Arc<RunInterrupt>,
        question: &mut PendingQuestion,
    ) -> QuestionOutcome {
        let submit_action = answer_action(&question.request_id, 0, 0, true, operator, run_id);
        let submit_token = self.tokens.sign(scope, &submit_action);
        let option_actions: Vec<Vec<(String, String)>> = question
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
        let timeout_minutes = self.approval_timeout.as_secs().div_ceil(60).max(1);
        let value = question_hybrid_card(&QuestionHybridCardInput {
            scope,
            operator,
            run_id,
            request_id: &question.request_id,
            questions: &question.questions,
            selected: &question.selected,
            option_actions: &option_actions,
            submit_action: &submit_action,
            submit_token: &submit_token,
            timeout_minutes,
        });
        let Ok(card) = lark_channel::Card::from_value(value) else {
            let _ = reply::send_text(
                &*self.transport,
                scope,
                chat_id,
                Some(source_message_id),
                "无法创建问题卡片，已跳过本次提问。",
            )
            .await;
            let _ = process
                .respond_to_question(&question.request_id, &question.raw_input, &[])
                .await;
            return QuestionOutcome::Answered;
        };
        let message_id = match reply::send_card(
            &*self.transport,
            scope,
            chat_id,
            Some(source_message_id),
            &card,
        )
        .await
        {
            Ok(id) => id.0,
            Err(err) => {
                tracing::warn!(error = %err, "cannot send the hybrid question card");
                let _ = process
                    .respond_to_question(&question.request_id, &question.raw_input, &[])
                    .await;
                return QuestionOutcome::Answered;
            }
        };
        question.card_message_id = Some(message_id.clone());
        let deadline = tokio::time::Instant::now() + self.approval_timeout;
        loop {
            tokio::select! {
                biased;
                _ = interrupt.wait() => {
                    let card = question_decided_card("⏹ 已停止", &[]);
                    if let Ok(card) = lark_channel::Card::from_value(card) {
                        let _ = self.transport.update_card_message(&message_id, &card).await;
                    }
                    return QuestionOutcome::Interrupted;
                }
                decision = rx.recv() => {
                    let Some(decision) = decision else {
                        return QuestionOutcome::Interrupted;
                    };
                    let InteractionDecision::Answer {
                        request_id,
                        question_index,
                        option_index,
                        submit,
                        texts,
                        by,
                    } = decision else {
                        continue;
                    };
                    if request_id != question.request_id {
                        continue;
                    }
                    if !submit {
                        let Some(item) = question.questions.get(question_index) else {
                            continue;
                        };
                        if option_index >= item.options.len() {
                            continue;
                        }
                        if item.multi_select {
                            if let Some(selected) = question.selected.get_mut(question_index) {
                                if let Some(position) =
                                    selected.iter().position(|index| *index == option_index)
                                {
                                    selected.remove(position);
                                } else {
                                    selected.push(option_index);
                                }
                            }
                        } else if let Some(selected) = question.selected.get_mut(question_index) {
                            *selected = vec![option_index];
                        }
                        // Do not refresh the card: it would drop text already
                        // typed into the form inputs.
                        continue;
                    }
                    if texts.len() != question.questions.len() {
                        continue;
                    }
                    let mut incomplete = false;
                    for (index, item) in question.questions.iter().enumerate() {
                        let typed = texts[index].trim();
                        if item.options.is_empty() {
                            if typed.is_empty() {
                                incomplete = true;
                                break;
                            }
                        } else if question.selected[index].is_empty() && typed.is_empty() {
                            incomplete = true;
                            break;
                        }
                    }
                    if incomplete {
                        // Keep the form (and its inputs) intact for a retry.
                        let _ = reply::send_text(
                            &*self.transport,
                            scope,
                            chat_id,
                            Some(source_message_id),
                            "请为每个问题选择选项或填写回答后再提交。",
                        )
                        .await;
                        continue;
                    }
                    question.text_answers = texts;
                    let answers = Self::question_answers(question);
                    if let Err(err) = process
                        .respond_to_question(&question.request_id, &question.raw_input, &answers)
                        .await
                    {
                        tracing::warn!(error = %err, "cannot deliver the hybrid answer");
                        return QuestionOutcome::Interrupted;
                    }
                    tracing::info!(
                        scope,
                        request_id = %question.request_id,
                        by,
                        "hybrid question answered"
                    );
                    let card = question_decided_card(
                        "✅ 已回答",
                        &Self::question_answer_pairs(question),
                    );
                    if let Ok(card) = lark_channel::Card::from_value(card) {
                        let _ = self.transport.update_card_message(&message_id, &card).await;
                    }
                    return QuestionOutcome::Answered;
                }
                _ = tokio::time::sleep_until(deadline) => {
                    let _ = process
                        .respond_to_question(&question.request_id, &question.raw_input, &[])
                        .await;
                    let card = question_decided_card("⌛ 超时未回答", &[]);
                    if let Ok(card) = lark_channel::Card::from_value(card) {
                        let _ = self.transport.update_card_message(&message_id, &card).await;
                    }
                    return QuestionOutcome::TimedOut;
                }
            }
        }
    }

    /// Collect free-text answers in a Feishu form card.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn run_text_question(
        &self,
        scope: &str,
        chat_id: &str,
        source_message_id: &str,
        operator: &str,
        run_id: u64,
        process: &mut AgentProcess,
        rx: &mut tokio::sync::mpsc::UnboundedReceiver<InteractionDecision>,
        interrupt: &Arc<RunInterrupt>,
        question: &mut PendingQuestion,
    ) -> QuestionOutcome {
        let action = answer_action(&question.request_id, 0, 0, true, operator, run_id);
        let token = self.tokens.sign(scope, &action);
        let timeout_minutes = self.approval_timeout.as_secs().div_ceil(60).max(1);
        let value = question_text_card(&QuestionTextCardInput {
            scope,
            operator,
            run_id,
            request_id: &question.request_id,
            questions: &question.questions,
            submit_action: &action,
            submit_token: &token,
            timeout_minutes,
        });
        let Ok(card) = lark_channel::Card::from_value(value) else {
            let _ = reply::send_text(
                &*self.transport,
                scope,
                chat_id,
                Some(source_message_id),
                "无法创建文本回答卡片，已跳过本次提问。",
            )
            .await;
            let _ = process
                .respond_to_question(&question.request_id, &question.raw_input, &[])
                .await;
            return QuestionOutcome::Answered;
        };
        let message_id = match reply::send_card(
            &*self.transport,
            scope,
            chat_id,
            Some(source_message_id),
            &card,
        )
        .await
        {
            Ok(id) => id.0,
            Err(err) => {
                tracing::warn!(error = %err, "cannot send the text question card");
                let _ = process
                    .respond_to_question(&question.request_id, &question.raw_input, &[])
                    .await;
                return QuestionOutcome::Answered;
            }
        };
        question.card_message_id = Some(message_id.clone());
        let deadline = tokio::time::Instant::now() + self.approval_timeout;
        loop {
            tokio::select! {
                biased;
                _ = interrupt.wait() => {
                    let card = question_decided_card("⏹ 已停止", &[]);
                    if let Ok(card) = lark_channel::Card::from_value(card) {
                        let _ = self.transport.update_card_message(&message_id, &card).await;
                    }
                    return QuestionOutcome::Interrupted;
                }
                decision = rx.recv() => {
                    let Some(decision) = decision else {
                        return QuestionOutcome::Interrupted;
                    };
                    let InteractionDecision::Answer {
                        request_id,
                        submit,
                        texts,
                        by,
                        ..
                    } = decision else {
                        continue;
                    };
                    if request_id != question.request_id || !submit {
                        continue;
                    }
                    if texts.len() != question.questions.len()
                        || texts.iter().any(|text| text.trim().is_empty())
                    {
                        // Keep the form intact so the user can retry; replacing
                        // it with a status card would remove the input boxes.
                        let _ = reply::send_text(
                            &*self.transport,
                            scope,
                            chat_id,
                            Some(source_message_id),
                            "请填写所有问题后再提交。",
                        )
                        .await;
                        continue;
                    }
                    question.text_answers = texts;
                    let answers = Self::question_answers(question);
                    if let Err(err) = process
                        .respond_to_question(&question.request_id, &question.raw_input, &answers)
                        .await
                    {
                        tracing::warn!(error = %err, "cannot deliver the text answer");
                        return QuestionOutcome::Interrupted;
                    }
                    tracing::info!(
                        scope,
                        request_id = %question.request_id,
                        by,
                        "text question answered"
                    );
                    let card = question_decided_card(
                        "✅ 已回答",
                        &Self::question_answer_pairs(question),
                    );
                    if let Ok(card) = lark_channel::Card::from_value(card) {
                        let _ = self.transport.update_card_message(&message_id, &card).await;
                    }
                    return QuestionOutcome::Answered;
                }
                _ = tokio::time::sleep_until(deadline) => {
                    let _ = process
                        .respond_to_question(&question.request_id, &question.raw_input, &[])
                        .await;
                    let card = question_decided_card("⌛ 超时未回答", &[]);
                    if let Ok(card) = lark_channel::Card::from_value(card) {
                        let _ = self.transport.update_card_message(&message_id, &card).await;
                    }
                    return QuestionOutcome::TimedOut;
                }
            }
        }
    }

    /// Collect answers to one question request. Cards are updated after every
    /// click; a multi-select card submits explicitly, a single-select card
    /// submits as soon as every question has an answer.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn run_question(
        &self,
        scope: &str,
        chat_id: &str,
        source_message_id: &str,
        operator: &str,
        run_id: u64,
        process: &mut AgentProcess,
        rx: &mut tokio::sync::mpsc::UnboundedReceiver<InteractionDecision>,
        interrupt: &Arc<RunInterrupt>,
        question: &mut PendingQuestion,
    ) -> QuestionOutcome {
        let has_options = question
            .questions
            .iter()
            .any(|item| !item.options.is_empty());
        let has_text = question
            .questions
            .iter()
            .any(|item| item.options.is_empty() || item.is_other);
        if has_options && has_text {
            return self
                .run_hybrid_question(
                    scope,
                    chat_id,
                    source_message_id,
                    operator,
                    run_id,
                    process,
                    rx,
                    interrupt,
                    question,
                )
                .await;
        }
        if !has_options {
            return self
                .run_text_question(
                    scope,
                    chat_id,
                    source_message_id,
                    operator,
                    run_id,
                    process,
                    rx,
                    interrupt,
                    question,
                )
                .await;
        }
        let Some(message_id) = self
            .send_question_card(
                scope,
                chat_id,
                source_message_id,
                operator,
                run_id,
                question,
                false,
            )
            .await
        else {
            let _ = reply::send_text(
                &*self.transport,
                scope,
                chat_id,
                Some(source_message_id),
                "无法创建问题卡片，已跳过本次提问。",
            )
            .await;
            let _ = process
                .respond_to_question(&question.request_id, &question.raw_input, &[])
                .await;
            return QuestionOutcome::Answered;
        };
        question.card_message_id = Some(message_id.clone());
        let deadline = tokio::time::Instant::now() + self.approval_timeout;
        loop {
            tokio::select! {
                biased;
                _ = interrupt.wait() => {
                    let card = question_decided_card("⏹ 已停止", &[]);
                    if let Ok(card) = lark_channel::Card::from_value(card) {
                        let _ = self.transport.update_card_message(&message_id, &card).await;
                    }
                    return QuestionOutcome::Interrupted;
                }
                _ = tokio::time::sleep_until(deadline) => {
                    let _ = process
                        .respond_to_question(&question.request_id, &question.raw_input, &[])
                        .await;
                    let card = question_decided_card("⌛ 超时未回答", &Self::question_answer_pairs(question));
                    if let Ok(card) = lark_channel::Card::from_value(card) {
                        let _ = self.transport.update_card_message(&message_id, &card).await;
                    }
                    return QuestionOutcome::TimedOut;
                }
                decision = rx.recv() => {
                    let Some(decision) = decision else {
                        let card = question_decided_card("⏹ 已停止", &[]);
                        if let Ok(card) = lark_channel::Card::from_value(card) {
                            let _ = self.transport.update_card_message(&message_id, &card).await;
                        }
                        return QuestionOutcome::Interrupted;
                    };
                    let InteractionDecision::Answer {
                        request_id,
                        question_index,
                        option_index,
                        submit,
                        texts: _,
                        by,
                    } = decision else {
                        continue;
                    };
                    if request_id != question.request_id {
                        continue;
                    }
                    if submit {
                        let complete = question
                            .questions
                            .iter()
                            .enumerate()
                            .all(|(index, item)| !item.options.is_empty() && !question.selected[index].is_empty());
                        if !complete {
                            continue;
                        }
                    } else {
                        let Some(item) = question.questions.get(question_index) else {
                            continue;
                        };
                        if option_index >= item.options.len() {
                            continue;
                        }
                        if item.multi_select {
                            if let Some(position) = question.selected[question_index]
                                .iter()
                                .position(|selected| *selected == option_index)
                            {
                                question.selected[question_index].remove(position);
                            } else {
                                question.selected[question_index].push(option_index);
                            }
                        } else {
                            question.selected[question_index] = vec![option_index];
                            question.locked[question_index] = true;
                        }
                    }
                    let all_locked = question.locked.iter().all(|locked| *locked);
                    let multi_complete = question.questions.iter().any(|item| item.multi_select)
                        && question.questions.iter().enumerate().all(|(index, item)| {
                            !item.options.is_empty() && !question.selected[index].is_empty()
                        });
                    if all_locked || (submit && multi_complete) {
                        let answers = Self::question_answers(question);
                        if let Err(err) = process
                            .respond_to_question(
                                &question.request_id,
                                &question.raw_input,
                                &answers,
                            )
                            .await
                        {
                            tracing::warn!(error = %err, "cannot deliver the question answer");
                            return QuestionOutcome::Interrupted;
                        }
                        tracing::info!(
                            scope,
                            request_id = %question.request_id,
                            by,
                            "question answered"
                        );
                        let card = question_decided_card(
                            "✅ 已回答",
                            &Self::question_answer_pairs(question),
                        );
                        if let Ok(card) = lark_channel::Card::from_value(card) {
                            let _ = self.transport.update_card_message(&message_id, &card).await;
                        }
                        return QuestionOutcome::Answered;
                    }
                    let _ = self
                        .send_question_card(
                            scope,
                            chat_id,
                            source_message_id,
                            operator,
                            run_id,
                            question,
                            true,
                        )
                        .await;
                }
            }
        }
    }

    /// Hand the progress over to a fresh card when the current one reaches
    /// its safe age.
    ///
    /// The new CardKit entity starts its own 8.5-minute window. The old card
    /// is finalized with a pointer to the new one and no live stop button.
    /// The new card is created first: if that fails the caller keeps the old
    /// behavior (pause the card and send the answer separately), so the old
    /// card must not claim a successor exists.
    ///
    /// Returns `true` when the continuation card is live.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn rollover_progress(
        &self,
        scope: &str,
        chat_id: &str,
        source_message_id: &str,
        streaming: &mut Option<Box<dyn BridgeStream>>,
        message_id: &mut Option<String>,
        view: &RunView,
        started: Instant,
        format: CardFormat,
        agent: AgentKind,
    ) -> bool {
        let mut profile = self.live_profile();
        profile.agent_kind = agent;
        let next_view = RunView {
            continuation_note: Some(STREAM_CONTINUATION_NOTE.to_string()),
            ..RunView::default()
        };
        let next_card = self.live_card_for(scope, &next_view, started, format, agent);
        let next = match reply::start_streaming_card(
            &*self.transport,
            scope,
            chat_id,
            Some(source_message_id),
            next_card,
            STREAMING_ELEMENT_ID,
        )
        .await
        {
            Ok(handle) => handle,
            Err(err) => {
                tracing::warn!(
                    error = %err,
                    scope,
                    "cannot start the continuation card; pausing instead"
                );
                return false;
            }
        };

        let head = match format {
            CardFormat::Rich => rollover_rich_card(&profile, view, started),
            CardFormat::Markdown => rollover_markdown_card(&profile, view),
        };
        let mut written = false;
        if let Some(handle) = streaming.as_mut() {
            match handle.set_card(&head).await {
                Ok(true) => written = true,
                Ok(false) => tracing::debug!(
                    "streaming card window closed before the rollover frame was written"
                ),
                Err(err) => tracing::warn!(
                    error = %err,
                    "rollover frame failed; trying the message-level update"
                ),
            }
        }
        if !written
            && let Some(old_id) = message_id.as_deref()
            && let Err(err) = self.transport.update_card_message(old_id, &head).await
        {
            tracing::warn!(error = %err, "rollover message-card update failed");
        }

        *message_id = Some(next.message_id().to_string());
        *streaming = Some(next);
        tracing::info!(
            scope,
            format = ?format,
            "progress card rolled over to a fresh card"
        );
        true
    }

    /// Card for a running frame.
    ///
    /// The rich card carries a signed stop button whose token is bound to the
    /// run scope (not just the chat), so a topic run's button aborts that
    /// topic and leaves sibling topics alone. The markdown card is a single
    /// markdown element and intentionally has no controls.
    pub(super) fn live_card_for(
        &self,
        scope: &str,
        view: &RunView,
        started: Instant,
        format: CardFormat,
        agent: AgentKind,
    ) -> lark_channel::Card {
        let mut profile = self.live_profile();
        profile.agent_kind = agent;
        match format {
            CardFormat::Rich => {
                let token = if view.finished {
                    None
                } else {
                    Some(self.tokens.sign(scope, "stop"))
                };
                build_card(
                    &profile,
                    view,
                    card_status(view),
                    started,
                    token.as_deref().map(|token| (scope, token)),
                )
            }
            CardFormat::Markdown => build_markdown_card(&profile, view, false),
        }
    }

    /// Card for the last frame (streaming mode off, no stop button).
    pub(super) fn final_card(
        &self,
        view: &RunView,
        started: Instant,
        agent: AgentKind,
    ) -> lark_channel::Card {
        let mut profile = self.live_profile();
        profile.agent_kind = agent;
        build_card(&profile, view, card_status(view), started, None)
    }

    pub(super) async fn update_card(
        &self,
        scope: &str,
        message_id: Option<&str>,
        view: &RunView,
        started: Instant,
        format: CardFormat,
        agent: AgentKind,
    ) -> bool {
        let Some(message_id) = message_id else {
            return false;
        };
        let card = self.live_card_for(scope, view, started, format, agent);
        match self.transport.update_card_message(message_id, &card).await {
            Ok(()) => true,
            Err(err) => {
                tracing::warn!(error = %err, "card update failed");
                false
            }
        }
    }

    /// Download every resource attached to the batch.
    ///
    /// Failure semantics follow the TS bridge: individual download errors are
    /// logged and omitted by [`MediaCache::resolve`], and the run continues
    /// with whatever resolved (possibly nothing). Policy rejections stay in
    /// the result so the prompt can report them with their reason.
    pub(super) async fn resolve_attachments(
        &self,
        batch: &[NormalizedMessage],
        profile: &ProfileConfig,
    ) -> Vec<NormalizedAttachment> {
        let mut resources = Vec::new();
        for message in batch {
            for resource in &message.resources {
                let mut resource = resource.clone();
                // The SDK normalizer stamps the message id already; keep the
                // fallback for synthetic messages (card clicks, fixtures).
                if resource.message_id.is_empty() {
                    resource.message_id = message.message_id.clone();
                }
                resources.push(resource);
            }
        }
        if resources.is_empty() {
            return Vec::new();
        }

        let policy = MediaPolicy::from_profile(profile);
        let attachments = self.media.resolve(&resources, &policy).await;
        for attachment in &attachments {
            tracing::info!(
                decision = attachment.decision.as_str(),
                kind = attachment.kind.as_str(),
                hash = %attachment.hash,
                size = attachment.size,
                source_message_id = %attachment.source_message_id,
                reason = attachment.rejection_reason.as_deref().unwrap_or(""),
                "attachment decision"
            );
        }
        attachments
    }

    /// Prompt for one debounced batch, including its `<attachments>` section.
    pub(super) fn build_batch_prompt(
        &self,
        batch: &[NormalizedMessage],
        attachments: &[NormalizedAttachment],
    ) -> String {
        let context = self.prompt_context(batch);
        build_agent_prompt_with_attachments(
            &context,
            &batch_user_input(batch, !attachments.is_empty()),
            &to_prompt_attachments(attachments),
        )
    }

    /// Prompt context for a debounced batch: identity from the first message,
    /// mentions merged across the batch, and every message id recorded.
    pub(super) fn prompt_context(&self, batch: &[NormalizedMessage]) -> PromptContext {
        let first = &batch[0];
        let chat_type = match first.chat_type {
            MessageChatType::P2p => "p2p",
            MessageChatType::Group => "group",
            MessageChatType::Unknown => "unknown",
        };
        let sender_type = match first.sender.sender_type {
            MessageSenderType::User => "user",
            MessageSenderType::Bot => "bot",
            MessageSenderType::Unknown => "unknown",
        };
        let mentions = merge_mentions(batch);

        PromptContext {
            chat_id: first.chat_id.clone(),
            chat_type: chat_type.to_string(),
            sender_id: first.sender_id.clone(),
            // `NormalizedMessage` carries no display name (the TS SDK enriches
            // it); the bridge prompt gets the open id only.
            sender_name: None,
            sender_type: Some(sender_type.to_string()),
            bot_open_id: self.bot_open_id.clone(),
            mentions: if mentions.is_empty() {
                None
            } else {
                Some(mentions)
            },
            thread_id: first.thread_id.clone(),
            message_ids: Some(
                batch
                    .iter()
                    .map(|message| message.message_id.clone())
                    .collect(),
            ),
            source: "im".to_string(),
        }
    }
}
