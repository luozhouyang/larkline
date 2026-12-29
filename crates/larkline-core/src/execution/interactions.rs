use super::*;

impl CoreRuntime {
    pub(super) async fn handle_unified_permission(
        &self,
        scope: &str,
        chat_id: &str,
        source_message_id: &str,
        operator: &str,
        run_id: u64,
        profile: &ProfileConfig,
        cwd: &str,
        session: &AgentSessionHandle,
        driver: &dyn larkline_contract::ports::agent_driver::AgentDriver,
        request: UnifiedPermissionRequest,
        started: Instant,
        rx: &mut tokio::sync::mpsc::UnboundedReceiver<InteractionDecision>,
        interrupt: &Arc<RunInterrupt>,
        watchdog: &mut IdleWatchdog,
        view: &mut ConversationView,
        streaming: &mut Option<Box<dyn PlatformStream>>,
        _message_id: Option<&str>,
        durable_run: &mut crate::durable::DurableRun,
    ) -> anyhow::Result<()> {
        let request_id = request.id.to_string();
        // Non-interactive runs (no operator) deny immediately.
        if operator.trim().is_empty() {
            driver
                .respond_permission_request(session, &request, PermissionDecision::DenyOnce)
                .await?;
            watchdog.interaction_resolved(&request_id, tokio::time::Instant::now());
            return Ok(());
        }
        if let Err(error) = self
            .permissions
            .create_permission(request.clone(), operator.to_string())
            .await
        {
            self.metrics.transaction_failure();
            return Err(anyhow::anyhow!("{error}"));
        }
        durable_run.set_tracked_status(TurnStatus::WaitingForPermission);
        let options: Vec<larkline_contract::presentation::PermissionCardOption> = request
            .options
            .iter()
            .enumerate()
            .map(|(index, option)| {
                let action = larkline_kernel::domain::interaction::permission_action(
                    index,
                    run_id,
                    request.id.as_str(),
                    operator,
                );
                let token = self.tokens.sign(scope, &action);
                larkline_contract::presentation::PermissionCardOption {
                    option_index: index,
                    label: option.label.clone(),
                    kind: option.kind,
                    action,
                    token,
                }
            })
            .collect();
        let preview = permission_preview(&request);
        let kind_label = permission_kind_label(&request.kind);
        let context = format!(
            "{} · {}",
            profile.agent_kind.display_name(),
            cwd_display(cwd)
        );
        let locale = self.localizer_for_scope(scope).await;
        let card = self.cards.permission_card(&PermissionCardInput {
            locale,
            scope,
            operator,
            run_id,
            request_id: &request_id,
            tool_title: &request.title,
            tool_kind: Some(kind_label),
            preview: &preview,
            context: Some(&context),
            options: &options,
            timeout_minutes: self.approval_timeout.as_secs().div_ceil(60).max(1),
        });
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
            Err(error) => {
                tracing::warn!(%error, "cannot deliver permission card; denying");
                let _ = self
                    .permissions
                    .resolve_permission(&request.id, operator, PermissionDecision::DenyOnce, None)
                    .await;
                durable_run.set_tracked_status(TurnStatus::Running);
                driver
                    .respond_permission_request(session, &request, PermissionDecision::DenyOnce)
                    .await?;
                watchdog.interaction_resolved(&request_id, tokio::time::Instant::now());
                return Ok(());
            }
        };

        let deadline = tokio::time::Instant::now() + self.approval_timeout;
        let result = loop {
            tokio::select! {
                biased;
                _ = interrupt.wait() => break PermissionDecision::DenyOnce,
                _ = tokio::time::sleep_until(deadline) => {
                    let _ = self.permissions.expire_due().await;
                    break PermissionDecision::DenyOnce;
                }
                decision = rx.recv() => {
                    let Some(InteractionDecision::Permission { request_id: id, decision, .. }) = decision else {
                        continue;
                    };
                    if id != request_id {
                        continue;
                    }
                    break decision;
                }
            }
        };
        let _ = self
            .permissions
            .cancel(
                &request.id,
                "permission interaction finished without a response",
                crate::permissions::InteractionSource::Cancellation,
            )
            .await;
        durable_run.set_tracked_status(TurnStatus::Running);
        let _ = driver
            .respond_permission_request(session, &request, result.clone())
            .await;
        let selected = request
            .options
            .iter()
            .find(|option| crate::permissions::decision_for_option(option) == result);
        let label = selected
            .map(|option| option.label.as_str())
            .unwrap_or("拒绝");
        let card =
            self.cards
                .permission_decided_card(locale, &request.title, &format!("已选择：{label}"));
        let _ = self.transport.update_card_message(&message_id, &card).await;
        let _ = view.resolve_interaction(
            &request.id,
            larkline_kernel::domain::InteractionStatus::Responded,
            Utc::now(),
        );
        watchdog.interaction_resolved(&request_id, tokio::time::Instant::now());
        if let Some(format) = CardFormat::for_reply_mode(profile.message_reply())
            && !view.status.is_terminal()
        {
            self.refresh_conversation_card(
                scope,
                streaming,
                Some(message_id.as_str()),
                profile,
                view,
                format,
                started,
                None,
            )
            .await;
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn handle_unified_question(
        &self,
        scope: &str,
        chat_id: &str,
        source_message_id: &str,
        operator: &str,
        run_id: u64,
        profile: &ProfileConfig,
        session: &AgentSessionHandle,
        driver: &dyn larkline_contract::ports::agent_driver::AgentDriver,
        request: UnifiedQuestionRequest,
        rx: &mut tokio::sync::mpsc::UnboundedReceiver<InteractionDecision>,
        interrupt: &Arc<RunInterrupt>,
        watchdog: &mut IdleWatchdog,
        view: &mut ConversationView,
        durable_run: &mut crate::durable::DurableRun,
    ) -> anyhow::Result<()> {
        let request_id = request.id.to_string();
        if operator.trim().is_empty() {
            let _ = driver.decline_interaction(session, &request_id).await;
            watchdog.interaction_resolved(&request_id, tokio::time::Instant::now());
            return Ok(());
        }
        if let Err(error) = self
            .permissions
            .create_question(request.clone(), operator.to_string())
            .await
        {
            self.metrics.transaction_failure();
            return Err(anyhow::anyhow!("{error}"));
        }
        durable_run.set_tracked_status(TurnStatus::WaitingForUserInput);
        let locale = self.localizer_for_scope(scope).await;
        let mut selected: Vec<Vec<usize>> = vec![Vec::new(); request.questions.len()];
        let option_actions: Vec<Vec<(String, String)>> = request
            .questions
            .iter()
            .enumerate()
            .map(|(question_index, question)| {
                question
                    .options
                    .iter()
                    .enumerate()
                    .map(|(option_index, _)| {
                        let action = larkline_kernel::domain::interaction::question_action(
                            &request_id,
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
        let submit_action = larkline_kernel::domain::interaction::question_action(
            &request_id,
            0,
            0,
            true,
            operator,
            run_id,
        );
        let submit_token = self.tokens.sign(scope, &submit_action);
        let mut message_id: Option<String> = None;
        let deadline = tokio::time::Instant::now() + self.approval_timeout;
        let mut answered = false;
        while !answered {
            let card = self.cards.question_card(&QuestionCardInput {
                locale,
                scope,
                operator,
                run_id,
                request_id: &request_id,
                title: &request.title,
                questions: &request.questions,
                selected: &selected,
                option_actions: &option_actions,
                submit_action: &submit_action,
                submit_token: &submit_token,
                timeout_minutes: self.approval_timeout.as_secs().div_ceil(60).max(1),
            });
            let card_id = match message_id.clone() {
                Some(id) => {
                    let _ = self.transport.update_card_message(&id, &card).await;
                    id
                }
                None => match reply::send_card(
                    &*self.transport,
                    scope,
                    chat_id,
                    Some(source_message_id),
                    &card,
                )
                .await
                {
                    Ok(id) => {
                        message_id = Some(id.0.clone());
                        id.0
                    }
                    Err(error) => {
                        tracing::warn!(%error, "cannot deliver question card; declining");
                        let _ = driver.decline_interaction(session, &request_id).await;
                        break;
                    }
                },
            };
            let decision = tokio::select! {
                biased;
                _ = interrupt.wait() => None,
                _ = tokio::time::sleep_until(deadline) => None,
                decision = rx.recv() => decision,
            };
            let Some(InteractionDecision::Question {
                request_id: id,
                question_index,
                option_index,
                submit,
                texts,
                by,
            }) = decision
            else {
                let _ = self.permissions.expire_due().await;
                let _ = driver.decline_interaction(session, &request_id).await;
                let decided = self
                    .cards
                    .question_decided_card(locale, "⌛ 超时/中断", &[]);
                let _ = self.transport.update_card_message(&card_id, &decided).await;
                break;
            };
            if id != request_id {
                continue;
            }
            if !submit {
                if let Some(question) = request.questions.get(question_index)
                    && option_index < question.options.len()
                    && let Some(row) = selected.get_mut(question_index)
                {
                    if question.multi_select {
                        if let Some(pos) = row.iter().position(|value| *value == option_index) {
                            row.remove(pos);
                        } else {
                            row.push(option_index);
                        }
                    } else {
                        *row = vec![option_index];
                    }
                }
                continue;
            }
            let answers: Vec<KernelQuestionAnswer> = request
                .questions
                .iter()
                .enumerate()
                .map(|(index, question)| {
                    let typed = texts.get(index).cloned().unwrap_or_default();
                    let answer = if !typed.trim().is_empty() {
                        typed
                    } else {
                        selected
                            .get(index)
                            .into_iter()
                            .flat_map(|row| row.iter())
                            .filter_map(|option_index| question.options.get(*option_index))
                            .map(|option| option.label.clone())
                            .collect::<Vec<_>>()
                            .join("、")
                    };
                    KernelQuestionAnswer {
                        question_id: question.id.clone(),
                        answers: vec![answer],
                    }
                })
                .collect();
            if answers
                .iter()
                .any(|answer| answer.answers.iter().all(|value| value.trim().is_empty()))
            {
                continue;
            }
            let response = KernelQuestionResponse {
                id: request.id.clone(),
                answers,
            };
            let resolution = self
                .permissions
                .resolve_question(&request.id, &by, response.clone())
                .await;
            if resolution.is_ok_and(|resolution| resolution.applied) {
                let _ = driver.respond_question(session, response.clone()).await;
                let pairs: Vec<(String, String)> = request
                    .questions
                    .iter()
                    .zip(response.answers.iter())
                    .map(|(question, answer)| {
                        (question.question.clone(), answer.answers.join("、"))
                    })
                    .collect();
                let decided = self
                    .cards
                    .question_decided_card(locale, "✅ 已回答", &pairs);
                let _ = self.transport.update_card_message(&card_id, &decided).await;
                answered = true;
            }
        }
        if !answered {
            let _ = self
                .permissions
                .cancel(
                    &request.id,
                    "question interaction finished without an answer",
                    crate::permissions::InteractionSource::Cancellation,
                )
                .await;
        }
        durable_run.set_tracked_status(TurnStatus::Running);
        let _ = view.resolve_interaction(
            &request.id,
            larkline_kernel::domain::InteractionStatus::Responded,
            Utc::now(),
        );
        watchdog.interaction_resolved(&request_id, tokio::time::Instant::now());
        let _ = profile;
        Ok(())
    }
}

fn cwd_display(cwd: &str) -> &str {
    cwd
}

fn permission_kind_label(kind: &larkline_kernel::domain::PermissionKind) -> &'static str {
    use larkline_kernel::domain::PermissionKind;
    match kind {
        PermissionKind::Tool => "tool",
        PermissionKind::FileRead => "read",
        PermissionKind::FileWrite => "write",
        PermissionKind::Command => "command",
        PermissionKind::Network => "network",
        PermissionKind::Mcp => "mcp",
        PermissionKind::Other => "other",
    }
}

fn permission_preview(request: &UnifiedPermissionRequest) -> String {
    let mut parts = Vec::new();
    if let Some(command) = request.command.as_deref() {
        parts.push(format!(
            "$ {}",
            larkline_kernel::domain::redaction::redact_sensitive_text(command)
        ));
    }
    if let Some(resource) = request.resource.as_deref() {
        parts.push(format!(
            "资源: {}",
            larkline_kernel::domain::redaction::redact_sensitive_text(resource)
        ));
    }
    if let Some(description) = request.description.as_deref() {
        parts.push(larkline_kernel::domain::redaction::redact_sensitive_text(
            description,
        ));
    }
    if parts.is_empty() {
        parts.push(larkline_kernel::domain::redaction::redact_sensitive_text(
            &request.title,
        ));
    }
    parts.join("\n")
}
