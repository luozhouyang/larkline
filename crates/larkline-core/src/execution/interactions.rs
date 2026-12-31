use std::time::Duration;

use super::cards::RefreshConversationCard;
use super::*;

/// Immutable run/session context shared by unified permission and question
/// interactions.
pub(super) struct InteractionContext<'a> {
    pub scope: &'a str,
    pub chat_id: &'a str,
    pub source_message_id: &'a str,
    pub operator: &'a str,
    pub run_id: u64,
    pub session: &'a AgentSessionHandle,
    pub driver: &'a dyn larkline_contract::ports::agent_driver::AgentDriver,
    pub interrupt: &'a Arc<RunInterrupt>,
}

/// Mutable run state advanced by an interaction handler.
pub(super) struct InteractionState<'a> {
    pub rx: &'a mut tokio::sync::mpsc::UnboundedReceiver<InteractionDecision>,
    pub watchdog: &'a mut IdleWatchdog,
    pub view: &'a mut ConversationView,
    pub durable_run: &'a mut crate::durable::DurableRun,
}

/// Permission-specific context layered over [`InteractionContext`].
pub(super) struct PermissionInteraction<'a> {
    pub context: InteractionContext<'a>,
    pub profile: &'a ProfileConfig,
    pub cwd: &'a str,
    pub started: Instant,
    pub streaming: &'a mut Option<Box<dyn PlatformStream>>,
    pub conversation_message_id: Option<&'a str>,
    pub stop: Option<(&'a str, &'a str)>,
    pub tracker: Option<&'a mut super::cards::StreamingAnswerTracker>,
}

fn effective_interaction_deadline(
    approval_timeout: Duration,
    provider_expires_at: Option<chrono::DateTime<Utc>>,
) -> tokio::time::Instant {
    let now_mono = tokio::time::Instant::now();
    let local_deadline = now_mono + approval_timeout;
    let Some(expires_at) = provider_expires_at else {
        return local_deadline;
    };
    let remaining = (expires_at - Utc::now()).to_std().unwrap_or(Duration::ZERO);
    now_mono + remaining.min(approval_timeout)
}

impl CoreRuntime {
    pub(super) async fn handle_unified_permission(
        &self,
        interaction: PermissionInteraction<'_>,
        state: InteractionState<'_>,
        request: UnifiedPermissionRequest,
    ) -> anyhow::Result<()> {
        let PermissionInteraction {
            context,
            profile,
            cwd,
            started,
            streaming,
            conversation_message_id,
            stop,
            tracker,
        } = interaction;
        let InteractionContext {
            scope,
            chat_id,
            source_message_id,
            operator,
            run_id,
            session,
            driver,
            interrupt,
        } = context;
        let InteractionState {
            rx,
            watchdog,
            view,
            durable_run,
        } = state;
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
            // Always unblock the driver and clear the watchdog so a DB error
            // never permanently freezes the run.
            let _ = driver
                .respond_permission_request(session, &request, PermissionDecision::DenyOnce)
                .await;
            watchdog.interaction_resolved(&request_id, tokio::time::Instant::now());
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
        let locale = self.localizer_for_scope(scope).await;
        let preview = permission_preview(&request, locale);
        let kind_label = permission_kind_label(&request.kind);
        let context = format!(
            "{} · {}",
            profile.agent_kind.display_name(),
            cwd_display(cwd)
        );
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

        let deadline = effective_interaction_deadline(self.approval_timeout, request.expires_at);
        let (result, outcome_status) = loop {
            // Check `rx.recv()` BEFORE `sleep_until(deadline)` so an
            // already-committed DB approval arriving at the timeout boundary
            // is honored rather than creating DB-vs-agent split-brain.
            tokio::select! {
                biased;
                _ = interrupt.wait() => break (
                    PermissionDecision::DenyOnce,
                    larkline_kernel::domain::InteractionStatus::Cancelled,
                ),
                decision = rx.recv() => {
                    match decision {
                        None => break (
                            PermissionDecision::DenyOnce,
                            larkline_kernel::domain::InteractionStatus::Cancelled,
                        ),
                        Some(InteractionDecision::Permission { request_id: id, decision, .. }) if id == request_id => {
                            break (decision, larkline_kernel::domain::InteractionStatus::Responded);
                        }
                        Some(_) => continue,
                    }
                }
                _ = tokio::time::sleep_until(deadline) => {
                    let _ = self.permissions.expire_due().await;
                    break (
                        PermissionDecision::DenyOnce,
                        larkline_kernel::domain::InteractionStatus::Expired,
                    );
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
            .map(|option| option.label.clone())
            .unwrap_or_else(|| locale.t("execution.permission.deny_label", &[]));
        let card = self.cards.permission_decided_card(
            locale,
            &request.title,
            &larkline_i18n::tr!(locale, "execution.permission.selected", label = label),
        );
        let _ = self.transport.update_card_message(&message_id, &card).await;
        let _ = view.resolve_interaction(&request.id, outcome_status, Utc::now());
        watchdog.interaction_resolved(&request_id, tokio::time::Instant::now());
        if let Some(format) = CardFormat::for_reply_mode(profile.message_reply())
            && !view.status.is_terminal()
        {
            self.refresh_conversation_card(RefreshConversationCard {
                scope,
                streaming,
                message_id: conversation_message_id,
                profile,
                view,
                format,
                started,
                stop,
                content_only: false,
                tracker,
            })
            .await;
        }
        Ok(())
    }

    pub(super) async fn handle_unified_question(
        &self,
        context: InteractionContext<'_>,
        state: InteractionState<'_>,
        request: UnifiedQuestionRequest,
    ) -> anyhow::Result<()> {
        let InteractionContext {
            scope,
            chat_id,
            source_message_id,
            operator,
            run_id,
            session,
            driver,
            interrupt,
        } = context;
        let InteractionState {
            rx,
            watchdog,
            view,
            durable_run,
        } = state;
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
            // Always unblock the driver and clear the watchdog so a DB error
            // never permanently freezes the run.
            let _ = driver.decline_interaction(session, &request_id).await;
            watchdog.interaction_resolved(&request_id, tokio::time::Instant::now());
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
        let deadline = effective_interaction_deadline(self.approval_timeout, request.expires_at);
        let mut answered = false;
        let mut outcome_status = larkline_kernel::domain::InteractionStatus::Cancelled;
        enum QuestionWait {
            Interrupted,
            TimedOut,
            Closed,
            Decision(InteractionDecision),
        }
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
            let wait = tokio::select! {
                biased;
                _ = interrupt.wait() => QuestionWait::Interrupted,
                decision = rx.recv() => match decision {
                    Some(decision) => QuestionWait::Decision(decision),
                    None => QuestionWait::Closed,
                },
                _ = tokio::time::sleep_until(deadline) => QuestionWait::TimedOut,
            };
            let (id, question_index, option_index, submit, texts, by) = match wait {
                QuestionWait::Interrupted | QuestionWait::Closed => {
                    outcome_status = larkline_kernel::domain::InteractionStatus::Cancelled;
                    let _ = driver.decline_interaction(session, &request_id).await;
                    let decided = self.cards.question_decided_card(
                        locale,
                        &locale.t("execution.notice.interrupted", &[]),
                        &[],
                    );
                    let _ = self.transport.update_card_message(&card_id, &decided).await;
                    break;
                }
                QuestionWait::TimedOut => {
                    outcome_status = larkline_kernel::domain::InteractionStatus::Expired;
                    let _ = self.permissions.expire_due().await;
                    let _ = driver.decline_interaction(session, &request_id).await;
                    let decided = self.cards.question_decided_card(
                        locale,
                        &locale.t("execution.question.timed_out", &[]),
                        &[],
                    );
                    let _ = self.transport.update_card_message(&card_id, &decided).await;
                    break;
                }
                QuestionWait::Decision(InteractionDecision::Question {
                    request_id: id,
                    question_index,
                    option_index,
                    submit,
                    texts,
                    by,
                }) => (id, question_index, option_index, submit, texts, by),
                QuestionWait::Decision(InteractionDecision::Permission { .. }) => {
                    // Ignore stale permission events queued before this question.
                    continue;
                }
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
                        let separator = locale.t("execution.question.answer_separator", &[]);
                        selected
                            .get(index)
                            .into_iter()
                            .flat_map(|row| row.iter())
                            .filter_map(|option_index| question.options.get(*option_index))
                            .map(|option| option.label.clone())
                            .collect::<Vec<_>>()
                            .join(&separator)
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
            match resolution {
                Ok(res) if res.applied => {
                    let _ = driver.respond_question(session, response.clone()).await;
                    let separator = locale.t("execution.question.answer_separator", &[]);
                    let pairs: Vec<(String, String)> = request
                        .questions
                        .iter()
                        .zip(response.answers.iter())
                        .map(|(question, answer)| {
                            (question.question.clone(), answer.answers.join(&separator))
                        })
                        .collect();
                    let decided = self.cards.question_decided_card(
                        locale,
                        &locale.t("execution.question.answered", &[]),
                        &pairs,
                    );
                    let _ = self.transport.update_card_message(&card_id, &decided).await;
                    outcome_status = larkline_kernel::domain::InteractionStatus::Responded;
                    answered = true;
                }
                Ok(res) if res.status == larkline_kernel::domain::InteractionStatus::Expired => {
                    outcome_status = larkline_kernel::domain::InteractionStatus::Expired;
                    let _ = driver.decline_interaction(session, &request_id).await;
                    let decided = self.cards.question_decided_card(
                        locale,
                        &locale.t("execution.question.timed_out", &[]),
                        &[],
                    );
                    let _ = self.transport.update_card_message(&card_id, &decided).await;
                    break;
                }
                _ => {}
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
        let _ = view.resolve_interaction(&request.id, outcome_status, Utc::now());
        watchdog.interaction_resolved(&request_id, tokio::time::Instant::now());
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

fn permission_preview(
    request: &UnifiedPermissionRequest,
    locale: larkline_i18n::Localizer,
) -> String {
    let mut parts = Vec::new();
    if let Some(command) = request.command.as_deref() {
        parts.push(format!(
            "$ {}",
            larkline_kernel::domain::redaction::redact_sensitive_text(command)
        ));
    }
    if let Some(resource) = request.resource.as_deref() {
        parts.push(larkline_i18n::tr!(
            locale,
            "execution.permission.resource",
            resource = larkline_kernel::domain::redaction::redact_sensitive_text(resource)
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
