//! Unified AgentDriver run loop.
//!
//! A run owns one driver session/turn, consumes `AgentEventEnvelope`s directly
//! from the driver sink, persists/folds them through [`DurableRun`], renders
//! [`ConversationView`] cards, and resolves unified permission/question
//! interactions via [`PermissionManager`].

use super::*;

use crate::ports::agent_driver::{
    AgentEventSink, AgentSessionHandle, DriverContext, SendMessageRequest,
};
use chrono::Utc;
use larkline_kernel::domain::agent_event::{
    AgentEvent, AgentEventEnvelope, ContentBlock, ImageSource,
};
use larkline_kernel::domain::interaction::{
    PermissionRequest as UnifiedPermissionRequest, QuestionAnswer as KernelQuestionAnswer,
    QuestionRequest as UnifiedQuestionRequest,
};
use larkline_kernel::domain::{
    AgentError, AgentErrorKind, AgentSessionStatus, ConversationScopeId, PermissionDecision,
    ProfileId, QuestionResponse as KernelQuestionResponse, TurnStatus, UsageInfo, WorkspaceId,
};

impl CoreRuntime {
    pub(super) async fn run_batch(
        self: Arc<Self>,
        batch: Vec<InboundMessage>,
        interrupt: Arc<RunInterrupt>,
        generation: u64,
        run_id: u64,
        operator: String,
        mut interaction_rx: tokio::sync::mpsc::UnboundedReceiver<InteractionDecision>,
    ) -> anyhow::Result<()> {
        let Some(first) = batch.first() else {
            return Ok(());
        };
        let chat_id = first.chat_id.0.clone();
        let scope = scope_key(first);
        let last_message_id = batch
            .last()
            .map(|message| message.message_id.0.clone())
            .unwrap_or_else(|| first.message_id.0.clone());
        let started = Instant::now();

        let mut profile = self.live_profile();
        let effective = self
            .resolve_effective_settings_with_profile(&profile, &scope, false)
            .await;
        let agent = effective.agent;
        profile.agent_kind = agent;
        let cwd = self.ensure_run_cwd(effective.cwd.clone()).await;
        let cwd_str = cwd.to_string_lossy().into_owned();
        let resume = self
            .sessions
            .resume_for_agent(&scope, agent, &cwd_str)
            .await
            .ok()
            .flatten();

        let attachments = self.resolve_attachments(&batch, &profile).await;
        let prompt = self.build_batch_prompt(&batch, &attachments);
        let reply_mode = profile.message_reply();
        let idle_minutes = self.run_idle_timeout_minutes(&scope).await;
        let images = accepted_image_paths(&attachments);

        // Durable turn/session creation. Duplicate message idempotency keys
        // never execute the prompt again.
        let idempotency_key = format!("message:{last_message_id}");
        let descriptor = self
            .agent_registry
            .driver(agent, Some(&cwd))
            .await
            .map_err(|error| {
                anyhow::anyhow!("{} driver unavailable: {error}", agent.display_name())
            })?;
        let described = descriptor
            .describe()
            .await
            .map_err(|error| anyhow::anyhow!("{error}"))?;
        let origin = crate::domain::durable::TurnOrigin {
            profile_id: ProfileId::new(&self.profile_name),
            scope: scope.clone(),
            chat_id: chat_id.clone(),
            source_message_id: last_message_id.clone(),
            reply_mode: reply_mode_label(reply_mode).to_string(),
        };
        let mut durable_run = match self
            .durable
            .begin_run_with_origin(
                &scope,
                agent,
                described.transport,
                cwd.clone(),
                &idempotency_key,
                self.approval_timeout,
                Some(origin),
            )
            .await?
        {
            BeginRun::Duplicate(turn) => {
                tracing::info!(scope = %scope, turn = %turn.id, "duplicate run idempotency key; skipping");
                return Ok(());
            }
            BeginRun::Active(run) => run,
        };
        self.metrics.run_started();

        let _workspace_lease = self
            .workspace_leases
            .acquire(
                &cwd,
                crate::domain::workspace_policy::WorkspaceAccess::Write,
            )
            .await;

        // COT process bubble (optional).
        let mut cot = CotRun::prepare(
            CotPlan::for_profile(&profile),
            self.cot_transport.clone(),
            CotRunParams {
                chat_id: chat_id.clone(),
                origin_message_id: last_message_id.clone(),
                run_id: format!("run-{}", uuid::Uuid::new_v4()),
                scope: scope.clone(),
                input_preview: batch
                    .last()
                    .map(|message| message.text.clone())
                    .unwrap_or_default(),
            },
        );
        if let Some(run) = cot.as_mut()
            && !run.start().await
        {
            cot = None;
        }
        let cot_path = cot.is_some();
        let card_format = if cot_path {
            None
        } else {
            CardFormat::for_reply_mode(reply_mode)
        };
        let _working_reaction = (!cot_path).then(|| {
            WorkingReaction::start(
                Arc::clone(&self.reaction_transport),
                last_message_id.clone(),
            )
        });

        let mut view = ConversationView::new(
            durable_run.session_id().clone(),
            durable_run.agent_session_id().clone(),
        );
        view.provider_id = Some(durable_run.provider_id().clone());
        view.turn_id = Some(durable_run.turn_id().clone());
        view.status = crate::domain::view_model::ConversationStatus::Running;

        let mut streaming: Option<Box<dyn PlatformStream>> = None;
        let mut message_id: Option<String> = None;
        let mut paused = false;
        let pause_deadline =
            card_format.map(|_| tokio::time::Instant::from_std(started + self.card_safe_age));
        if let Some(format) = card_format {
            let card = self.conversation_card(
                &profile,
                &view,
                format,
                &scope,
                started,
                Some((&scope, &self.tokens.sign(&scope, "stop"))),
                false,
            );
            match reply::start_streaming_card(
                &*self.transport,
                &scope,
                &chat_id,
                Some(&last_message_id),
                card.clone(),
                STREAMING_ELEMENT_ID,
            )
            .await
            {
                Ok(handle) => {
                    message_id = Some(handle.message_id().to_string());
                    streaming = Some(handle);
                }
                Err(error) => {
                    tracing::warn!(%error, "cannot start streaming card; using message card");
                    if let Ok(id) = reply::send_card(
                        &*self.transport,
                        &scope,
                        &chat_id,
                        Some(&last_message_id),
                        &card,
                    )
                    .await
                    {
                        message_id = Some(id.0);
                    }
                }
            }
        }

        let context = DriverContext {
            profile_id: ProfileId::new(self.profile_name.clone()),
            conversation_id: ConversationScopeId::new(scope.clone()),
            session_id: durable_run.session_id().clone(),
            workspace_id: WorkspaceId::new(format!("workspace:{}", cwd.display())),
            cwd: cwd.clone(),
        };
        let (event_tx, mut event_rx) = tokio::sync::mpsc::unbounded_channel::<AgentEventEnvelope>();
        let sink: Arc<dyn crate::ports::agent_driver::AgentEventSink> =
            Arc::new(ChannelEventSink { tx: event_tx });
        let run_permissions = RunPermissions::from_profile(&profile);
        let session: AgentSessionHandle = if let Some(native_session_id) = resume.clone() {
            match descriptor
                .resume_session(crate::ports::agent_driver::ResumeSessionRequest {
                    context: context.clone(),
                    agent_session_id: durable_run.agent_session_id().clone(),
                    native_session_id,
                    cwd: cwd.clone(),
                    model: effective.model.clone(),
                    effort: effective.effort.clone(),
                    permissions: run_permissions,
                    event_sink: Arc::clone(&sink),
                })
                .await
            {
                Ok(session) => session,
                Err(error) if error.kind == Some(AgentErrorKind::Unsupported) => {
                    view.push_notice(format!(
                        "{} 不支持恢复旧会话，已开始新会话",
                        agent.display_name()
                    ));
                    match descriptor
                        .start_session(crate::ports::agent_driver::StartSessionRequest {
                            context: context.clone(),
                            agent_session_id: durable_run.agent_session_id().clone(),
                            cwd: cwd.clone(),
                            model: effective.model.clone(),
                            effort: effective.effort.clone(),
                            permissions: run_permissions,
                            event_sink: Arc::clone(&sink),
                        })
                        .await
                    {
                        Ok(session) => session,
                        Err(error) => {
                            self.finish_failed_run(
                                &mut durable_run,
                                &mut view,
                                error.clone(),
                                agent,
                            )
                            .await;
                            let _ = self
                                .finalize_conversation(
                                    &scope,
                                    &chat_id,
                                    &mut streaming,
                                    message_id.as_deref(),
                                    Some(&last_message_id),
                                    &view,
                                    reply_mode,
                                    started,
                                    paused,
                                    agent,
                                    Some(&mut durable_run),
                                    crate::application::durable_runtime::failure_turn_status(
                                        &error,
                                    ),
                                    Some(&error),
                                )
                                .await;
                            return Err(error.into());
                        }
                    }
                }
                Err(error) => {
                    self.finish_failed_run(&mut durable_run, &mut view, error.clone(), agent)
                        .await;
                    let _ = self
                        .finalize_conversation(
                            &scope,
                            &chat_id,
                            &mut streaming,
                            message_id.as_deref(),
                            Some(&last_message_id),
                            &view,
                            reply_mode,
                            started,
                            paused,
                            agent,
                            Some(&mut durable_run),
                            crate::application::durable_runtime::failure_turn_status(&error),
                            Some(&error),
                        )
                        .await;
                    return Err(error.into());
                }
            }
        } else {
            match descriptor
                .start_session(crate::ports::agent_driver::StartSessionRequest {
                    context: context.clone(),
                    agent_session_id: durable_run.agent_session_id().clone(),
                    cwd: cwd.clone(),
                    model: effective.model.clone(),
                    effort: effective.effort.clone(),
                    permissions: run_permissions,
                    event_sink: Arc::clone(&sink),
                })
                .await
            {
                Ok(session) => session,
                Err(error) => {
                    self.finish_failed_run(&mut durable_run, &mut view, error.clone(), agent)
                        .await;
                    let _ = self
                        .finalize_conversation(
                            &scope,
                            &chat_id,
                            &mut streaming,
                            message_id.as_deref(),
                            Some(&last_message_id),
                            &view,
                            reply_mode,
                            started,
                            paused,
                            agent,
                            Some(&mut durable_run),
                            crate::application::durable_runtime::failure_turn_status(&error),
                            Some(&error),
                        )
                        .await;
                    return Err(error.into());
                }
            }
        };

        let content = {
            let mut blocks = vec![ContentBlock::text(prompt)];
            for path in &images {
                blocks.push(ContentBlock::Image {
                    source: ImageSource::File {
                        path: path.clone(),
                        media_type: None,
                    },
                    alt: None,
                });
            }
            blocks
        };
        if let Err(error) = descriptor
            .send_message(
                &session,
                SendMessageRequest {
                    turn_id: durable_run.turn_id().clone(),
                    message_id: Some(last_message_id.clone()),
                    idempotency_key: idempotency_key.clone(),
                    content,
                },
            )
            .await
        {
            descriptor.end_session(&session).await.ok();
            self.finish_failed_run(&mut durable_run, &mut view, error.clone(), agent)
                .await;
            let _ = self
                .finalize_conversation(
                    &scope,
                    &chat_id,
                    &mut streaming,
                    message_id.as_deref(),
                    Some(&last_message_id),
                    &view,
                    reply_mode,
                    started,
                    paused,
                    agent,
                    Some(&mut durable_run),
                    crate::application::durable_runtime::failure_turn_status(&error),
                    Some(&error),
                )
                .await;
            return Err(error.into());
        }

        let now = tokio::time::Instant::now();
        let deadline = wall_clock_deadline(idle_minutes, now);
        let mut watchdog = IdleWatchdog::new(idle_minutes, self.idle_timeout_unit, now);
        let mut last_update = Instant::now();
        let mut interrupted = false;
        let mut timed_out = false;
        let mut final_status = TurnStatus::Running;
        let mut final_error: Option<AgentError> = None;

        loop {
            let pause_at = if paused { None } else { pause_deadline };
            let idle_deadline = watchdog.deadline();
            let tick = tokio::select! {
                biased;
                _ = interrupt.wait() => RunTick::Interrupted,
                _ = wait_until_optional(idle_deadline) => RunTick::IdleTimeout,
                _ = wait_until_optional(pause_at) => RunTick::PauseElapsed,
                _ = wait_until_optional(deadline) => RunTick::TimedOut,
                event = event_rx.recv() => match event {
                    Some(event) => RunTick::Event(event),
                    None => RunTick::Closed,
                },
            };
            match tick {
                RunTick::Interrupted => {
                    interrupted = true;
                    view.status = crate::domain::view_model::ConversationStatus::Cancelled;
                    view.push_notice("⏹ 已被中断");
                    let _ = descriptor
                        .cancel_turn(
                            &session,
                            &crate::ports::agent_driver::TurnHandle {
                                turn_id: durable_run.turn_id().clone(),
                                session_id: session.session_id.clone(),
                                agent_session_id: session.agent_session_id.clone(),
                            },
                        )
                        .await;
                    final_status = TurnStatus::Cancelled;
                    break;
                }
                RunTick::IdleTimeout => {
                    timed_out = true;
                    let minutes = watchdog.minutes().unwrap_or_default();
                    view.status = crate::domain::view_model::ConversationStatus::Cancelled;
                    view.push_notice(format!("⏱ {minutes} 分钟无响应，已自动终止"));
                    let turn = crate::ports::agent_driver::TurnHandle {
                        turn_id: durable_run.turn_id().clone(),
                        session_id: session.session_id.clone(),
                        agent_session_id: session.agent_session_id.clone(),
                    };
                    let _ = descriptor.cancel_turn(&session, &turn).await;
                    final_status = TurnStatus::Interrupted;
                    final_error = Some(AgentError::with_kind(
                        AgentErrorKind::Timeout,
                        "idle timeout",
                    ));
                    break;
                }
                RunTick::TimedOut => {
                    timed_out = true;
                    view.status = crate::domain::view_model::ConversationStatus::Cancelled;
                    view.push_notice("运行超时（30 分钟），已终止。");
                    let turn = crate::ports::agent_driver::TurnHandle {
                        turn_id: durable_run.turn_id().clone(),
                        session_id: session.session_id.clone(),
                        agent_session_id: session.agent_session_id.clone(),
                    };
                    let _ = descriptor.cancel_turn(&session, &turn).await;
                    final_status = TurnStatus::Interrupted;
                    final_error = Some(AgentError::with_kind(
                        AgentErrorKind::Timeout,
                        "run wall-clock timeout",
                    ));
                    break;
                }
                RunTick::PauseElapsed => {
                    if let Some(format) = card_format {
                        if !view.is_empty() {
                            let stop_token = self.tokens.sign(&scope, "stop");
                            let stop = (!view.status.is_terminal())
                                .then_some((scope.as_str(), stop_token.as_str()));
                            let card = self.conversation_card(
                                &profile, &view, format, &scope, started, stop, false,
                            );
                            let _ = reply::send_card(
                                &*self.transport,
                                &scope,
                                &chat_id,
                                Some(&last_message_id),
                                &card,
                            )
                            .await;
                        }
                        paused = true;
                    }
                }
                RunTick::Closed => {
                    if final_status == TurnStatus::Running {
                        final_status = TurnStatus::Unknown;
                        final_error = Some(AgentError::new(
                            "agent event stream closed before terminal state",
                        ));
                    }
                    break;
                }
                RunTick::Event(envelope) => {
                    if envelope.agent_session_id != session.agent_session_id {
                        continue;
                    }
                    let deferred_terminal = matches!(
                        &envelope.event,
                        AgentEvent::TurnCompleted
                            | AgentEvent::TurnFailed { .. }
                            | AgentEvent::TurnCancelled
                    );
                    let record_result = if deferred_terminal {
                        let _ = view.apply(&envelope);
                        let snapshot = self.build_final_reply_payload(
                            &profile,
                            &scope,
                            &chat_id,
                            &last_message_id,
                            message_id.as_deref(),
                            &view,
                            reply_mode,
                            started,
                            paused,
                        );
                        if let Err(error) = durable_run.save_final_reply(&snapshot).await {
                            tracing::warn!(%error, "cannot persist final reply snapshot");
                        }
                        durable_run.record_deferred_terminal(envelope.clone()).await
                    } else {
                        let result = durable_run.record(envelope.clone()).await;
                        let _ = view.apply(&envelope);
                        result
                    };
                    if let Err(error) = record_result {
                        self.metrics.durable_event_failure();
                        tracing::warn!(%error, "durable event record failed");
                    }
                    watchdog.observe(&envelope.event, tokio::time::Instant::now());
                    if let Some(run) = cot.as_mut() {
                        run.observe(&envelope.event).await;
                    }
                    match &envelope.event {
                        AgentEvent::PermissionRequested { request } => {
                            if let Err(error) = self
                                .handle_unified_permission(
                                    &scope,
                                    &chat_id,
                                    &last_message_id,
                                    &operator,
                                    run_id,
                                    &profile,
                                    &cwd_str,
                                    &session,
                                    descriptor.as_ref(),
                                    request.clone(),
                                    &mut interaction_rx,
                                    &interrupt,
                                    &mut watchdog,
                                    &mut view,
                                    &mut streaming,
                                    message_id.as_deref(),
                                    &mut durable_run,
                                )
                                .await
                            {
                                tracing::warn!(%error, "permission interaction failed");
                            }
                        }
                        AgentEvent::QuestionRequested { request } => {
                            if let Err(error) = self
                                .handle_unified_question(
                                    &scope,
                                    &chat_id,
                                    &last_message_id,
                                    &operator,
                                    run_id,
                                    &profile,
                                    &session,
                                    descriptor.as_ref(),
                                    request.clone(),
                                    &mut interaction_rx,
                                    &interrupt,
                                    &mut watchdog,
                                    &mut view,
                                    &mut durable_run,
                                )
                                .await
                            {
                                tracing::warn!(%error, "question interaction failed");
                            }
                        }
                        AgentEvent::TurnCompleted => {
                            final_status = TurnStatus::Completed;
                            break;
                        }
                        AgentEvent::TurnFailed { error } => {
                            final_status =
                                crate::application::durable_runtime::failure_turn_status(error);
                            final_error = Some(error.clone());
                            break;
                        }
                        AgentEvent::TurnCancelled => {
                            final_status = TurnStatus::Cancelled;
                            break;
                        }
                        _ => {}
                    }
                    if let Some(format) = card_format
                        && !paused
                        && last_update.elapsed() >= CARD_UPDATE_INTERVAL
                        && !view.status.is_terminal()
                    {
                        self.refresh_conversation_card(
                            &scope,
                            &mut streaming,
                            message_id.as_deref(),
                            &profile,
                            &view,
                            format,
                            started,
                            Some((&scope, &self.tokens.sign(&scope, "stop"))),
                        )
                        .await;
                        last_update = Instant::now();
                    }
                }
            }
        }

        // Resolve any pending interactions and persist terminal state.
        let _ = self
            .permissions
            .cancel_for_turn(
                durable_run.turn_id(),
                "turn ended before interaction resolution",
            )
            .await;
        if final_status == TurnStatus::Running {
            if interrupted || timed_out {
                final_status = if timed_out {
                    TurnStatus::Interrupted
                } else {
                    TurnStatus::Cancelled
                };
            } else {
                final_status = TurnStatus::Failed;
                final_error = Some(AgentError::new("agent run ended without a terminal event"));
            }
        }
        if final_status == TurnStatus::Failed && final_error.is_none() {
            final_error = Some(AgentError::new("agent run failed"));
        }
        let native_session = descriptor.session_native_id(&session);
        let session_status = match final_status {
            TurnStatus::Completed => AgentSessionStatus::Idle,
            TurnStatus::Cancelled | TurnStatus::Interrupted => AgentSessionStatus::Closed,
            _ => AgentSessionStatus::Failed,
        };
        durable_run
            .record_native_session(native_session.as_deref(), session_status)
            .await;
        // Terminal turn persistence and the final reply outbox commit
        // together in finalize_conversation below.
        self.metrics.run_finished(final_status);
        descriptor.end_session(&session).await.ok();

        if let Some(native) = native_session.as_deref() {
            self.save_scope_session_if_current(&scope, agent, native, &cwd_str, generation)
                .await;
        }

        if let Some(run) = cot.take() {
            let termination = match final_status {
                TurnStatus::Completed => crate::domain::cot::CotTermination::Completed,
                TurnStatus::Interrupted => crate::domain::cot::CotTermination::TimedOut,
                TurnStatus::Cancelled => crate::domain::cot::CotTermination::Interrupted,
                _ => crate::domain::cot::CotTermination::Failed,
            };
            if let Some(reason) = run
                .finish(
                    termination,
                    final_error.as_ref().map(|error| error.message.as_str()),
                )
                .await
            {
                tracing::warn!(reason = %reason, "COT publishing degraded");
                let _ = reply::send_markdown(
                    &*self.transport,
                    &scope,
                    &chat_id,
                    Some(&last_message_id),
                    COT_DEGRADED_NOTICE,
                )
                .await;
            }
        }

        let mut final_view = view.clone();
        if cot_path {
            final_view = answer_only_view(&final_view);
        }
        self.finalize_conversation(
            &scope,
            &chat_id,
            &mut streaming,
            message_id.as_deref(),
            Some(&last_message_id),
            &final_view,
            reply_mode,
            started,
            paused,
            agent,
            Some(&mut durable_run),
            final_status,
            final_error.as_ref(),
        )
        .await;
        Ok(())
    }

    async fn finish_failed_run(
        &self,
        run: &mut DurableRun,
        view: &mut ConversationView,
        error: AgentError,
        agent: AgentKind,
    ) {
        let status = crate::application::durable_runtime::failure_turn_status(&error);
        let _ = run
            .record_deferred_terminal_event(
                AgentEvent::TurnFailed {
                    error: error.clone(),
                },
                None,
            )
            .await;
        view.status = crate::domain::view_model::ConversationStatus::Failed;
        view.error = Some(error.clone());
        view.push_notice(format!(
            "{} 启动失败：{}",
            agent.display_name(),
            error.message
        ));
        self.metrics.run_finished(status);
        let _ = self
            .permissions
            .cancel_for_turn(run.turn_id(), "run failed before interaction resolution")
            .await;
        // The caller finalizes the turn and final reply outbox atomically.
    }

    #[allow(clippy::too_many_arguments)]
    async fn handle_unified_permission(
        &self,
        scope: &str,
        chat_id: &str,
        source_message_id: &str,
        operator: &str,
        run_id: u64,
        profile: &ProfileConfig,
        cwd: &str,
        session: &AgentSessionHandle,
        driver: &dyn crate::ports::agent_driver::AgentDriver,
        request: UnifiedPermissionRequest,
        rx: &mut tokio::sync::mpsc::UnboundedReceiver<InteractionDecision>,
        interrupt: &Arc<RunInterrupt>,
        watchdog: &mut IdleWatchdog,
        view: &mut ConversationView,
        streaming: &mut Option<Box<dyn PlatformStream>>,
        _message_id: Option<&str>,
        durable_run: &mut crate::application::durable_runtime::DurableRun,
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
        let options: Vec<crate::application::presentation::PermissionCardOption> = request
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
                crate::application::presentation::PermissionCardOption {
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
        let card = self.cards.permission_card(&PermissionCardInput {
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
                crate::application::permissions::InteractionSource::Cancellation,
            )
            .await;
        durable_run.set_tracked_status(TurnStatus::Running);
        let _ = driver
            .respond_permission_request(session, &request, result.clone())
            .await;
        let selected = request
            .options
            .iter()
            .find(|option| crate::application::permissions::decision_for_option(option) == result);
        let label = selected
            .map(|option| option.label.as_str())
            .unwrap_or("拒绝");
        let card = self
            .cards
            .permission_decided_card(&request.title, &format!("已选择：{label}"));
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
                Instant::now(),
                None,
            )
            .await;
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn handle_unified_question(
        &self,
        scope: &str,
        chat_id: &str,
        source_message_id: &str,
        operator: &str,
        run_id: u64,
        profile: &ProfileConfig,
        session: &AgentSessionHandle,
        driver: &dyn crate::ports::agent_driver::AgentDriver,
        request: UnifiedQuestionRequest,
        rx: &mut tokio::sync::mpsc::UnboundedReceiver<InteractionDecision>,
        interrupt: &Arc<RunInterrupt>,
        watchdog: &mut IdleWatchdog,
        view: &mut ConversationView,
        durable_run: &mut crate::application::durable_runtime::DurableRun,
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
                let decided = self.cards.question_decided_card("⌛ 超时/中断", &[]);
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
                let decided = self.cards.question_decided_card("✅ 已回答", &pairs);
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
                    crate::application::permissions::InteractionSource::Cancellation,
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

    #[allow(clippy::too_many_arguments)]
    fn conversation_card(
        &self,
        profile: &ProfileConfig,
        view: &ConversationView,
        format: CardFormat,
        scope: &str,
        started: Instant,
        stop: Option<(&str, &str)>,
        paused: bool,
    ) -> RenderedCard {
        match format {
            CardFormat::Markdown => self.cards.render_markdown_card(view),
            CardFormat::Rich => {
                let note = format!(
                    "{} · 运行中 · {:.1}s",
                    profile.agent_kind.display_name(),
                    started.elapsed().as_secs_f64()
                );
                let options = CardRenderOptions {
                    show_reasoning: card_reasoning(profile),
                    show_tools: profile.show_tool_calls(),
                    metadata_note: Some(note),
                    stop_value: stop.map(|(scope, token)| {
                        serde_json::json!({
                            "__bridge_cb": true,
                            "action": "stop",
                            "scope": scope,
                            "token": token
                        })
                    }),
                    answer_element_id: Some(STREAMING_ELEMENT_ID.to_string()),
                    max_bytes: 0,
                    summary_override: paused.then_some("已暂停更新".to_string()),
                    trailing_note: paused.then(|| STREAM_PAUSED_NOTE.to_string()),
                };
                let _ = scope;
                self.cards.render_conversation_card(view, &options)
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn refresh_conversation_card(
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
        let card = self.conversation_card(profile, view, format, scope, started, stop, false);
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
    fn build_final_reply_payload(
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
        match reply_mode {
            MessageReplyMode::Text => serde_json::json!({
                "kind": "text",
                "scope": scope,
                "chat_id": chat_id,
                "source_message_id": source_message_id,
                "text": text_final_body(profile, view),
            }),
            MessageReplyMode::Markdown => {
                let body = markdown_final_body(profile, view);
                if !paused && message_id.is_some() {
                    serde_json::json!({
                        "kind": "card_update",
                        "scope": scope,
                        "chat_id": chat_id,
                        "source_message_id": source_message_id,
                        "message_id": message_id.unwrap_or_default(),
                        "card": self.cards.render_markdown_card(view),
                    })
                } else {
                    serde_json::json!({
                        "kind": "markdown",
                        "scope": scope,
                        "chat_id": chat_id,
                        "source_message_id": source_message_id,
                        "markdown": body,
                    })
                }
            }
            MessageReplyMode::Card => {
                let card = self.conversation_card(
                    profile,
                    view,
                    CardFormat::Rich,
                    scope,
                    started,
                    None,
                    false,
                );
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
    async fn finalize_conversation(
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
        let mut profile = self.live_profile();
        profile.agent_kind = agent;
        let source_id = source_message_id.unwrap_or_default();
        let payload = self.build_final_reply_payload(
            &profile, scope, chat_id, source_id, message_id, view, reply_mode, started, paused,
        );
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
        match reply_mode {
            MessageReplyMode::Text => reply::send_text(
                &*self.transport,
                scope,
                chat_id,
                source_message_id,
                text_final_body(&profile, view),
            )
            .await
            .is_ok(),
            MessageReplyMode::Markdown => reply::send_markdown(
                &*self.transport,
                scope,
                chat_id,
                source_message_id,
                markdown_final_body(&profile, view),
            )
            .await
            .is_ok(),
            MessageReplyMode::Card => {
                let card = self.conversation_card(
                    &profile,
                    view,
                    CardFormat::Rich,
                    scope,
                    started,
                    None,
                    false,
                );
                reply::send_card(&*self.transport, scope, chat_id, source_message_id, &card)
                    .await
                    .is_ok()
            }
        }
    }

    pub async fn dispatch_outbox_due(
        &self,
    ) -> Result<
        crate::application::outbox::DispatchReport,
        crate::ports::repositories::RepositoryError,
    > {
        self.outbox_dispatcher.dispatch_due().await
    }

    pub(super) async fn resolve_attachments(
        &self,
        batch: &[InboundMessage],
        profile: &ProfileConfig,
    ) -> Vec<NormalizedAttachment> {
        let mut resources = Vec::new();
        for message in batch {
            for resource in &message.resources {
                let mut resource = resource.clone();
                if resource.message_id.is_empty() {
                    resource.message_id = message.message_id.0.clone();
                }
                resources.push(resource);
            }
        }
        if resources.is_empty() {
            return Vec::new();
        }
        let attachments = self.media.resolve(&resources, profile).await;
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

    pub(super) fn build_batch_prompt(
        &self,
        batch: &[InboundMessage],
        attachments: &[NormalizedAttachment],
    ) -> String {
        let context = self.prompt_context(batch);
        build_agent_prompt_with_attachments(
            &context,
            &batch_user_input(batch, !attachments.is_empty()),
            &to_prompt_attachments(attachments),
        )
    }

    pub(super) fn prompt_context(&self, batch: &[InboundMessage]) -> PromptContext {
        let first = &batch[0];
        let chat_type = match first.chat_type {
            ChatType::P2p => "p2p",
            ChatType::Group | ChatType::Topic => "group",
            ChatType::Unknown => "unknown",
        };
        let sender_type = match first.sender.sender_type {
            MessageSenderType::User => "user",
            MessageSenderType::Bot => "bot",
            MessageSenderType::Unknown => "unknown",
        };
        let mentions = merge_mentions(batch);
        PromptContext {
            chat_id: first.chat_id.0.clone(),
            chat_type: chat_type.to_string(),
            sender_id: first.sender_id.0.clone(),
            sender_name: None,
            sender_type: Some(sender_type.to_string()),
            bot_open_id: self.bot_open_id.clone(),
            mentions: (!mentions.is_empty()).then_some(mentions),
            thread_id: first.thread_id.clone(),
            message_ids: Some(
                batch
                    .iter()
                    .map(|message| message.message_id.0.clone())
                    .collect(),
            ),
            source: "im".to_string(),
        }
    }
}

struct ChannelEventSink {
    tx: tokio::sync::mpsc::UnboundedSender<AgentEventEnvelope>,
}

#[async_trait]
impl crate::ports::agent_driver::AgentEventSink for ChannelEventSink {
    async fn publish(&self, event: AgentEventEnvelope) -> Result<(), AgentError> {
        self.tx
            .send(event)
            .map_err(|_| AgentError::new("run driver event channel closed"))
    }
}

#[allow(clippy::large_enum_variant)]
enum RunTick {
    Event(AgentEventEnvelope),
    Closed,
    Interrupted,
    PauseElapsed,
    IdleTimeout,
    TimedOut,
}

async fn wait_until_optional(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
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
            crate::domain::redaction::redact_sensitive_text(command)
        ));
    }
    if let Some(resource) = request.resource.as_deref() {
        parts.push(format!(
            "资源: {}",
            crate::domain::redaction::redact_sensitive_text(resource)
        ));
    }
    if let Some(description) = request.description.as_deref() {
        parts.push(crate::domain::redaction::redact_sensitive_text(description));
    }
    if parts.is_empty() {
        parts.push(crate::domain::redaction::redact_sensitive_text(
            &request.title,
        ));
    }
    parts.join("\n")
}

fn answer_only_view(view: &ConversationView) -> ConversationView {
    let mut answer_only = view.clone();
    answer_only.messages = view
        .messages
        .iter()
        .filter(|message| message.role == larkline_kernel::domain::MessageRole::Assistant)
        .map(|message| {
            let mut message = message.clone();
            message
                .parts
                .retain(|part| matches!(part, crate::domain::view_model::MessagePart::Text { .. }));
            message
        })
        .filter(|message| !message.parts.is_empty())
        .collect();
    answer_only.tools.clear();
    answer_only.plan = None;
    answer_only.diff = None;
    answer_only
}

impl CoreRuntime {
    /// Execute a non-interactive turn (comment / meeting) through the unified
    /// driver, persisting its events/turn and auto-declining interactions.
    pub async fn run_headless(
        &self,
        request: crate::ports::agent::HeadlessAgentRequest,
    ) -> Result<crate::ports::agent::HeadlessAgentOutcome, AgentError> {
        let driver = self
            .agent_registry
            .driver(request.kind, Some(&request.cwd))
            .await?;
        let descriptor = driver.describe().await?;
        let mut durable_run = match self
            .durable
            .begin_run(
                &request.scope,
                request.kind,
                described_transport(&descriptor),
                request.cwd.clone(),
                &request.idempotency_key,
                self.approval_timeout,
            )
            .await
            .map_err(|error| AgentError::new(format!("durable turn creation failed: {error}")))?
        {
            BeginRun::Duplicate(_) => {
                return Err(AgentError::with_kind(
                    AgentErrorKind::InvalidState,
                    "duplicate headless request idempotency key",
                ));
            }
            BeginRun::Active(run) => run,
        };
        let context = DriverContext {
            profile_id: request.profile_id.clone(),
            conversation_id: ConversationScopeId::new(request.scope.clone()),
            session_id: durable_run.session_id().clone(),
            workspace_id: WorkspaceId::new(format!("workspace:{}", request.cwd.display())),
            cwd: request.cwd.clone(),
        };
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<AgentEventEnvelope>();
        let sink: Arc<dyn AgentEventSink> = Arc::new(ChannelEventSink { tx });
        let session = if let Some(native) = request
            .native_session_id
            .clone()
            .filter(|value| !value.trim().is_empty())
        {
            match driver
                .resume_session(crate::ports::agent_driver::ResumeSessionRequest {
                    context: context.clone(),
                    agent_session_id: durable_run.agent_session_id().clone(),
                    native_session_id: native,
                    cwd: request.cwd.clone(),
                    model: request.model.clone(),
                    effort: request.effort.clone(),
                    permissions: request.permissions,
                    event_sink: Arc::clone(&sink),
                })
                .await
            {
                Ok(session) => session,
                Err(error) if error.kind == Some(AgentErrorKind::Unsupported) => {
                    driver
                        .start_session(crate::ports::agent_driver::StartSessionRequest {
                            context,
                            agent_session_id: durable_run.agent_session_id().clone(),
                            cwd: request.cwd.clone(),
                            model: request.model.clone(),
                            effort: request.effort.clone(),
                            permissions: request.permissions,
                            event_sink: Arc::clone(&sink),
                        })
                        .await?
                }
                Err(error) => return Err(error),
            }
        } else {
            driver
                .start_session(crate::ports::agent_driver::StartSessionRequest {
                    context,
                    agent_session_id: durable_run.agent_session_id().clone(),
                    cwd: request.cwd.clone(),
                    model: request.model.clone(),
                    effort: request.effort.clone(),
                    permissions: request.permissions,
                    event_sink: Arc::clone(&sink),
                })
                .await?
        };
        let mut content = vec![ContentBlock::text(request.prompt.clone())];
        for path in &request.images {
            content.push(ContentBlock::Image {
                source: ImageSource::File {
                    path: path.clone(),
                    media_type: None,
                },
                alt: None,
            });
        }
        if let Err(error) = driver
            .send_message(
                &session,
                SendMessageRequest {
                    turn_id: durable_run.turn_id().clone(),
                    message_id: None,
                    idempotency_key: request.idempotency_key.clone(),
                    content,
                },
            )
            .await
        {
            let status = crate::application::durable_runtime::failure_turn_status(&error);
            let _ = durable_run
                .record_event(
                    AgentEvent::TurnFailed {
                        error: error.clone(),
                    },
                    None,
                )
                .await;
            durable_run.finish(status, Some(&error)).await;
            driver.end_session(&session).await.ok();
            return Err(error);
        }
        drop(sink);

        let mut view = ConversationView::new(
            durable_run.session_id().clone(),
            durable_run.agent_session_id().clone(),
        );
        let mut status = TurnStatus::Running;
        let mut error: Option<AgentError> = None;
        while status == TurnStatus::Running {
            let Some(envelope) = rx.recv().await else {
                status = TurnStatus::Unknown;
                error = Some(AgentError::new(
                    "driver event channel closed before terminal event",
                ));
                break;
            };
            if envelope.agent_session_id != session.agent_session_id {
                continue;
            }
            if let Err(record_error) = durable_run.record(envelope.clone()).await {
                tracing::warn!(%record_error, "headless durable event record failed");
            }
            let _ = view.apply(&envelope);
            match &envelope.event {
                AgentEvent::PermissionRequested { request } => {
                    if let Err(failure) = driver
                        .respond_permission_request(&session, request, PermissionDecision::DenyOnce)
                        .await
                    {
                        status = crate::application::durable_runtime::failure_turn_status(&failure);
                        error = Some(failure);
                        break;
                    }
                }
                AgentEvent::QuestionRequested { request } => {
                    if let Err(failure) = driver
                        .respond_question(
                            &session,
                            KernelQuestionResponse {
                                id: request.id.clone(),
                                answers: Vec::new(),
                            },
                        )
                        .await
                    {
                        status = crate::application::durable_runtime::failure_turn_status(&failure);
                        error = Some(failure);
                        break;
                    }
                }
                AgentEvent::TurnCompleted => status = TurnStatus::Completed,
                AgentEvent::TurnFailed { error: failure } => {
                    status = crate::application::durable_runtime::failure_turn_status(failure);
                    error = Some(failure.clone());
                }
                AgentEvent::TurnCancelled => status = TurnStatus::Cancelled,
                _ => {}
            }
        }
        let native_session_id = driver.session_native_id(&session);
        durable_run
            .record_native_session(
                native_session_id.as_deref(),
                match status {
                    TurnStatus::Completed => AgentSessionStatus::Idle,
                    TurnStatus::Failed | TurnStatus::Unknown => AgentSessionStatus::Failed,
                    _ => AgentSessionStatus::Closed,
                },
            )
            .await;
        durable_run.finish(status, error.as_ref()).await;
        driver.end_session(&session).await.ok();
        Ok(crate::ports::agent::HeadlessAgentOutcome {
            answer: view.best_answer(),
            native_session_id,
            usage: UsageInfo {
                input_tokens: view.usage.input_tokens,
                output_tokens: view.usage.output_tokens,
                cached_input_tokens: view.usage.cached_input_tokens,
                reasoning_output_tokens: view.usage.reasoning_output_tokens,
                cost_usd: view.usage.cost_usd,
            },
        })
    }
}

fn described_transport(
    descriptor: &larkline_kernel::domain::ProviderDescriptor,
) -> larkline_kernel::domain::AgentTransport {
    descriptor.transport
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ports::agent_driver::{
        AgentSessionHandle, ConfigSnapshot, SetConfigRequest, StartSessionRequest,
    };
    use crate::test_support::{TestAgentAdapter, TestBridge};
    use larkline_kernel::config::{AgentKind, Preferences, ProfileConfig};
    use larkline_kernel::domain::agent_event::{AgentEvent as Event, MessageRole};
    use larkline_kernel::domain::interaction::{PermissionOption, QuestionOption, UserQuestion};
    use larkline_kernel::domain::{
        AgentAvailability, AgentCapabilities, AgentSessionRecordId, AgentTransport,
        ProviderDescriptor, ProviderId, SessionId, TurnId,
    };
    use serde_json::json;
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;

    struct EchoDriver {
        sinks: Mutex<HashMap<SessionId, Arc<dyn AgentEventSink>>>,
        ended_sessions: std::sync::atomic::AtomicUsize,
        failure: Option<AgentError>,
    }

    impl EchoDriver {
        fn new() -> Self {
            Self {
                sinks: Mutex::new(HashMap::new()),
                ended_sessions: std::sync::atomic::AtomicUsize::new(0),
                failure: None,
            }
        }

        fn crashing(failure: AgentError) -> Self {
            Self {
                failure: Some(failure),
                ..Self::new()
            }
        }

        fn ended_sessions(&self) -> usize {
            self.ended_sessions
                .load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    #[async_trait]
    impl crate::ports::agent_driver::AgentDriver for EchoDriver {
        async fn describe(&self) -> Result<ProviderDescriptor, AgentError> {
            Ok(ProviderDescriptor {
                id: ProviderId::new(ProviderId::CLAUDE),
                display_name: "Claude Code".into(),
                version: Some("test-1".into()),
                transport: AgentTransport::NativeStdio,
                binary: PathBuf::from("/bin/true"),
            })
        }
        async fn capabilities(
            &self,
            _context: &DriverContext,
        ) -> Result<AgentCapabilities, AgentError> {
            Ok(AgentCapabilities::from_availability(
                AgentKind::Claude,
                &AgentAvailability::available(PathBuf::from("/bin/true")),
            ))
        }
        async fn start_session(
            &self,
            request: StartSessionRequest,
        ) -> Result<AgentSessionHandle, AgentError> {
            self.sinks.lock().unwrap().insert(
                request.context.session_id.clone(),
                Arc::clone(&request.event_sink),
            );
            Ok(AgentSessionHandle {
                session_id: request.context.session_id.clone(),
                agent_session_id: request.agent_session_id.clone(),
                provider_id: ProviderId::new(ProviderId::CLAUDE),
                transport: AgentTransport::NativeStdio,
                native_session_id: Some("native-test-1".into()),
            })
        }
        async fn resume_session(
            &self,
            _request: crate::ports::agent_driver::ResumeSessionRequest,
        ) -> Result<AgentSessionHandle, AgentError> {
            Err(AgentError::unsupported(
                "resume not implemented by test driver",
            ))
        }
        async fn end_session(&self, session: &AgentSessionHandle) -> Result<(), AgentError> {
            self.sinks.lock().unwrap().remove(&session.session_id);
            self.ended_sessions
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        }
        async fn send_message(
            &self,
            session: &AgentSessionHandle,
            request: SendMessageRequest,
        ) -> Result<crate::ports::agent_driver::TurnHandle, AgentError> {
            // Emit synchronously into the unbounded sink; the run loop reads
            // them after send_message returns.
            let sink = self
                .sinks
                .lock()
                .unwrap()
                .get(&session.session_id)
                .cloned()
                .unwrap();
            if let Some(error) = &self.failure {
                let mut sequence = 0u64;
                for event in [
                    Event::TurnStarted,
                    Event::TurnFailed {
                        error: error.clone(),
                    },
                ] {
                    sequence += 1;
                    sink.publish(AgentEventEnvelope {
                        event_id: larkline_kernel::domain::EventId::new(format!(
                            "evt-crash-{sequence}"
                        )),
                        session_id: session.session_id.clone(),
                        agent_session_id: session.agent_session_id.clone(),
                        turn_id: Some(request.turn_id.clone()),
                        provider_id: session.provider_id.clone(),
                        sequence,
                        occurred_at: Utc::now(),
                        event,
                        native: None,
                    })
                    .await?;
                }
                return Ok(crate::ports::agent_driver::TurnHandle {
                    turn_id: request.turn_id,
                    session_id: session.session_id.clone(),
                    agent_session_id: session.agent_session_id.clone(),
                });
            }
            let mut sequence = 0u64;
            for event in [
                Event::TurnStarted,
                Event::MessageStarted {
                    message_id: Some("m1".into()),
                    role: MessageRole::Assistant,
                },
                Event::TextDelta {
                    message_id: Some("m1".into()),
                    text: "hello unified".into(),
                },
                Event::MessageCompleted {
                    message_id: Some("m1".into()),
                },
                Event::TurnCompleted,
            ] {
                sequence += 1;
                sink.publish(AgentEventEnvelope {
                    event_id: larkline_kernel::domain::EventId::new(format!("evt-{sequence}")),
                    session_id: session.session_id.clone(),
                    agent_session_id: session.agent_session_id.clone(),
                    turn_id: Some(request.turn_id.clone()),
                    provider_id: session.provider_id.clone(),
                    sequence,
                    occurred_at: Utc::now(),
                    event,
                    native: None,
                })
                .await?;
            }
            Ok(crate::ports::agent_driver::TurnHandle {
                turn_id: request.turn_id,
                session_id: session.session_id.clone(),
                agent_session_id: session.agent_session_id.clone(),
            })
        }
        async fn cancel_turn(
            &self,
            _session: &AgentSessionHandle,
            _turn: &crate::ports::agent_driver::TurnHandle,
        ) -> Result<(), AgentError> {
            Ok(())
        }
        async fn set_config(
            &self,
            _session: &AgentSessionHandle,
            _request: SetConfigRequest,
        ) -> Result<ConfigSnapshot, AgentError> {
            Ok(ConfigSnapshot {
                options: Vec::new(),
            })
        }
        async fn shutdown(&self) -> Result<(), AgentError> {
            Ok(())
        }
    }

    struct EchoAdapter(Arc<EchoDriver>);

    #[async_trait]
    impl TestAgentAdapter for EchoAdapter {
        fn kind(&self) -> AgentKind {
            AgentKind::Claude
        }
        async fn availability(&self) -> AgentAvailability {
            AgentAvailability::available(PathBuf::from("/bin/true"))
        }
        async fn capabilities(&self, _project: Option<&Path>) -> AgentCapabilities {
            AgentCapabilities::from_availability(
                AgentKind::Claude,
                &AgentAvailability::available(PathBuf::from("/bin/true")),
            )
        }
        async fn list_sessions(
            &self,
            _cwd: &Path,
        ) -> Result<Vec<crate::ports::agent::AgentSessionSummary>, AgentError> {
            Ok(Vec::new())
        }
        fn runtime_snapshot(
            &self,
            _project: Option<&Path>,
            _session_id: Option<&str>,
        ) -> crate::ports::agent::AgentRuntimeSnapshot {
            crate::ports::agent::AgentRuntimeSnapshot::default()
        }
        fn driver(&self) -> Option<Arc<dyn crate::ports::agent_driver::AgentDriver>> {
            Some(self.0.clone())
        }
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum InteractionMode {
        Permission,
        Question,
        Blocking,
    }

    struct InteractionDriver {
        mode: InteractionMode,
        sinks: Mutex<HashMap<SessionId, Arc<dyn AgentEventSink>>>,
        turns: Mutex<HashMap<SessionId, TurnId>>,
        sequence: std::sync::atomic::AtomicU64,
        permission_decision: Mutex<Option<(String, PermissionDecision, Option<String>)>>,
        question_response: Mutex<Option<KernelQuestionResponse>>,
        canceled: std::sync::atomic::AtomicBool,
        started: tokio::sync::Notify,
    }

    impl InteractionDriver {
        fn new(mode: InteractionMode) -> Self {
            Self {
                mode,
                sinks: Mutex::new(HashMap::new()),
                turns: Mutex::new(HashMap::new()),
                sequence: std::sync::atomic::AtomicU64::new(0),
                permission_decision: Mutex::new(None),
                question_response: Mutex::new(None),
                canceled: std::sync::atomic::AtomicBool::new(false),
                started: tokio::sync::Notify::new(),
            }
        }

        async fn emit(
            &self,
            sink: &Arc<dyn AgentEventSink>,
            session: &AgentSessionHandle,
            turn_id: &TurnId,
            event: Event,
        ) -> Result<(), AgentError> {
            let sequence = self
                .sequence
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                + 1;
            let envelope = AgentEventEnvelope {
                event_id: larkline_kernel::domain::EventId::new(format!(
                    "interaction-evt-{sequence}"
                )),
                session_id: session.session_id.clone(),
                agent_session_id: session.agent_session_id.clone(),
                turn_id: Some(turn_id.clone()),
                provider_id: session.provider_id.clone(),
                sequence,
                occurred_at: Utc::now(),
                event,
                native: None,
            };
            sink.publish(envelope).await
        }

        fn sink_for(&self, session: &AgentSessionHandle) -> Arc<dyn AgentEventSink> {
            self.sinks
                .lock()
                .unwrap()
                .get(&session.session_id)
                .cloned()
                .expect("session sink")
        }

        fn turn_for(&self, session: &AgentSessionHandle) -> TurnId {
            self.turns
                .lock()
                .unwrap()
                .get(&session.session_id)
                .cloned()
                .expect("active turn")
        }

        fn permission_request(
            &self,
            session: &AgentSessionHandle,
            turn_id: &TurnId,
        ) -> UnifiedPermissionRequest {
            UnifiedPermissionRequest {
                id: larkline_kernel::domain::InteractionId::new("perm-core-1"),
                session_id: session.session_id.clone(),
                agent_session_id: session.agent_session_id.clone(),
                turn_id: turn_id.clone(),
                provider_id: session.provider_id.clone(),
                kind: larkline_kernel::domain::PermissionKind::Command,
                title: "Run shell".into(),
                description: Some("run a command".into()),
                resource: None,
                command: Some("echo hi".into()),
                options: vec![
                    PermissionOption {
                        id: "allow_once".into(),
                        label: "Allow once".into(),
                        kind: larkline_kernel::domain::PermissionOptionKind::AllowOnce,
                        provider_option_id: Some("allow_once".into()),
                        description: None,
                    },
                    PermissionOption {
                        id: "reject_once".into(),
                        label: "Deny".into(),
                        kind: larkline_kernel::domain::PermissionOptionKind::RejectOnce,
                        provider_option_id: Some("reject_once".into()),
                        description: None,
                    },
                ],
                expires_at: None,
            }
        }

        fn question_request(
            &self,
            session: &AgentSessionHandle,
            turn_id: &TurnId,
        ) -> UnifiedQuestionRequest {
            UnifiedQuestionRequest {
                id: larkline_kernel::domain::InteractionId::new("q-core-1"),
                session_id: session.session_id.clone(),
                agent_session_id: session.agent_session_id.clone(),
                turn_id: turn_id.clone(),
                provider_id: session.provider_id.clone(),
                title: "Pick a fruit".into(),
                questions: vec![UserQuestion {
                    id: "fruit".into(),
                    header: Some("Fruit".into()),
                    question: "Which fruit?".into(),
                    options: vec![
                        QuestionOption {
                            label: "Apple".into(),
                            description: None,
                        },
                        QuestionOption {
                            label: "Banana".into(),
                            description: None,
                        },
                    ],
                    multi_select: false,
                    is_other: false,
                    is_secret: false,
                }],
                expires_at: None,
            }
        }
    }

    #[async_trait]
    impl crate::ports::agent_driver::AgentDriver for InteractionDriver {
        async fn describe(&self) -> Result<ProviderDescriptor, AgentError> {
            Ok(ProviderDescriptor {
                id: ProviderId::new(ProviderId::CLAUDE),
                display_name: "Claude Code".into(),
                version: Some("test-interaction".into()),
                transport: AgentTransport::NativeStdio,
                binary: PathBuf::from("/bin/true"),
            })
        }
        async fn capabilities(
            &self,
            _context: &DriverContext,
        ) -> Result<AgentCapabilities, AgentError> {
            Ok(AgentCapabilities::from_availability(
                AgentKind::Claude,
                &AgentAvailability::available(PathBuf::from("/bin/true")),
            ))
        }
        async fn start_session(
            &self,
            request: StartSessionRequest,
        ) -> Result<AgentSessionHandle, AgentError> {
            self.sinks.lock().unwrap().insert(
                request.context.session_id.clone(),
                Arc::clone(&request.event_sink),
            );
            Ok(AgentSessionHandle {
                session_id: request.context.session_id.clone(),
                agent_session_id: request.agent_session_id.clone(),
                provider_id: ProviderId::new(ProviderId::CLAUDE),
                transport: AgentTransport::NativeStdio,
                native_session_id: Some("native-interaction-1".into()),
            })
        }
        async fn resume_session(
            &self,
            _request: crate::ports::agent_driver::ResumeSessionRequest,
        ) -> Result<AgentSessionHandle, AgentError> {
            Err(AgentError::unsupported(
                "resume not implemented by test driver",
            ))
        }
        async fn send_message(
            &self,
            session: &AgentSessionHandle,
            request: SendMessageRequest,
        ) -> Result<crate::ports::agent_driver::TurnHandle, AgentError> {
            self.turns
                .lock()
                .unwrap()
                .insert(session.session_id.clone(), request.turn_id.clone());
            let sink = self.sink_for(session);
            self.emit(&sink, session, &request.turn_id, Event::TurnStarted)
                .await?;
            match self.mode {
                InteractionMode::Permission => {
                    let request = self.permission_request(session, &request.turn_id);
                    self.emit(
                        &sink,
                        session,
                        &request.turn_id.clone(),
                        Event::PermissionRequested { request },
                    )
                    .await?;
                }
                InteractionMode::Question => {
                    let request = self.question_request(session, &request.turn_id);
                    self.emit(
                        &sink,
                        session,
                        &request.turn_id.clone(),
                        Event::QuestionRequested { request },
                    )
                    .await?;
                }
                InteractionMode::Blocking => {
                    self.emit(
                        &sink,
                        session,
                        &request.turn_id,
                        Event::TextDelta {
                            message_id: Some("partial".into()),
                            text: "partial answer".into(),
                        },
                    )
                    .await?;
                    self.started.notify_one();
                }
            }
            Ok(crate::ports::agent_driver::TurnHandle {
                turn_id: request.turn_id,
                session_id: session.session_id.clone(),
                agent_session_id: session.agent_session_id.clone(),
            })
        }
        async fn cancel_turn(
            &self,
            _session: &AgentSessionHandle,
            _turn: &crate::ports::agent_driver::TurnHandle,
        ) -> Result<(), AgentError> {
            self.canceled
                .store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        }
        async fn respond_permission(
            &self,
            session: &AgentSessionHandle,
            request_id: &str,
            decision: PermissionDecision,
            provider_option_id: Option<String>,
        ) -> Result<(), AgentError> {
            *self.permission_decision.lock().unwrap() =
                Some((request_id.to_string(), decision.clone(), provider_option_id));
            let turn_id = self.turn_for(session);
            let sink = self.sink_for(session);
            self.emit(
                &sink,
                session,
                &turn_id,
                Event::TextDelta {
                    message_id: Some("permission-answer".into()),
                    text: "permission allowed".into(),
                },
            )
            .await?;
            self.emit(&sink, session, &turn_id, Event::TurnCompleted)
                .await
        }
        async fn respond_question(
            &self,
            session: &AgentSessionHandle,
            response: KernelQuestionResponse,
        ) -> Result<(), AgentError> {
            *self.question_response.lock().unwrap() = Some(response);
            let turn_id = self.turn_for(session);
            let sink = self.sink_for(session);
            self.emit(
                &sink,
                session,
                &turn_id,
                Event::TextDelta {
                    message_id: Some("question-answer".into()),
                    text: "question answered".into(),
                },
            )
            .await?;
            self.emit(&sink, session, &turn_id, Event::TurnCompleted)
                .await
        }
        async fn set_config(
            &self,
            _session: &AgentSessionHandle,
            _request: SetConfigRequest,
        ) -> Result<ConfigSnapshot, AgentError> {
            Ok(ConfigSnapshot {
                options: Vec::new(),
            })
        }
        async fn shutdown(&self) -> Result<(), AgentError> {
            Ok(())
        }
    }

    struct InteractionAdapter(Arc<InteractionDriver>);

    #[async_trait]
    impl TestAgentAdapter for InteractionAdapter {
        fn kind(&self) -> AgentKind {
            AgentKind::Claude
        }
        async fn availability(&self) -> AgentAvailability {
            AgentAvailability::available(PathBuf::from("/bin/true"))
        }
        async fn capabilities(&self, _project: Option<&Path>) -> AgentCapabilities {
            AgentCapabilities::from_availability(
                AgentKind::Claude,
                &AgentAvailability::available(PathBuf::from("/bin/true")),
            )
        }
        async fn list_sessions(
            &self,
            _cwd: &Path,
        ) -> Result<Vec<crate::ports::agent::AgentSessionSummary>, AgentError> {
            Ok(Vec::new())
        }
        fn runtime_snapshot(
            &self,
            _project: Option<&Path>,
            _session_id: Option<&str>,
        ) -> crate::ports::agent::AgentRuntimeSnapshot {
            crate::ports::agent::AgentRuntimeSnapshot::default()
        }
        fn driver(&self) -> Option<Arc<dyn crate::ports::agent_driver::AgentDriver>> {
            Some(self.0.clone())
        }
    }

    fn interaction_bridge(
        root: &Path,
        mode: InteractionMode,
    ) -> (Arc<TestBridge>, Arc<InteractionDriver>) {
        let mut profile = ProfileConfig::new(
            AgentKind::Claude,
            "cli_test_app",
            larkline_kernel::config::SecretInput::Plain("secret".into()),
            larkline_kernel::config::TenantBrand::Feishu,
        );
        profile.preferences = Some(Preferences {
            message_reply: Some(larkline_kernel::config::MessageReplyMode::Text),
            message_reply_migrated: Some(true),
            ..Default::default()
        });
        let bridge = TestBridge::new(root, profile);
        let driver = Arc::new(InteractionDriver::new(mode));
        bridge
            .agent_registry()
            .register(Arc::new(InteractionAdapter(driver.clone())));
        (bridge, driver)
    }

    fn test_message(id: &str, chat: &str) -> InboundMessage {
        serde_json::from_value(json!({
            "message_id": id,
            "chat_id": chat,
            "chat_type": "p2p",
            "sender_id": "ou_user",
            "sender": { "open_id": "ou_user", "sender_type": "user" },
            "text": "hi",
        }))
        .unwrap()
    }

    #[tokio::test]
    async fn unified_run_roundtrips_permission_and_question_and_persists_status() {
        use crate::ports::durable::InteractionRepository;

        let root = tempfile::tempdir().unwrap();
        let (bridge, driver) = interaction_bridge(root.path(), InteractionMode::Permission);
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let interrupt = Arc::new(super::super::RunInterrupt::default());
        let run = tokio::spawn(bridge.core.clone().run_batch(
            vec![test_message("om_perm", "oc_perm")],
            interrupt,
            bridge.core.scope_generation("oc_perm"),
            1,
            "ou_user".into(),
            rx,
        ));
        // The production card callback resolves the persisted interaction
        // before forwarding the decision to the live run. Wait for the
        // handler to persist it, then perform the same resolution.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(interaction) = InteractionRepository::get(
                bridge.durable.as_ref(),
                &larkline_kernel::domain::InteractionId::new("perm-core-1"),
            )
            .await
            .unwrap()
                && interaction.status == larkline_kernel::domain::InteractionStatus::Pending
            {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "permission was not persisted"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let resolution = bridge
            .core
            .permissions
            .resolve_permission(
                &larkline_kernel::domain::InteractionId::new("perm-core-1"),
                "ou_user",
                PermissionDecision::AllowOnce,
                Some("allow_once"),
            )
            .await
            .unwrap();
        assert!(resolution.applied);
        tx.send(InteractionDecision::Permission {
            request_id: "perm-core-1".into(),
            decision: resolution.decision,
            provider_option_id: resolution.provider_option_id,
            by: "ou_user".into(),
        })
        .unwrap();
        tokio::time::timeout(Duration::from_secs(5), run)
            .await
            .expect("permission run timed out")
            .expect("run task")
            .expect("permission run");
        let recorded = driver.permission_decision.lock().unwrap().clone().unwrap();
        assert_eq!(recorded.0, "perm-core-1");
        assert_eq!(recorded.1, PermissionDecision::AllowOnce);
        assert_eq!(recorded.2.as_deref(), Some("allow_once"));
        let interaction = InteractionRepository::get(
            bridge.durable.as_ref(),
            &larkline_kernel::domain::InteractionId::new("perm-core-1"),
        )
        .await
        .unwrap()
        .expect("permission interaction persisted");
        assert_eq!(
            interaction.status,
            larkline_kernel::domain::InteractionStatus::Responded
        );
        assert_eq!(bridge.durable.turn_statuses(), vec![TurnStatus::Completed]);
        let deliveries = bridge.delivered_outbox();
        assert_eq!(deliveries.len(), 1);
        assert!(
            deliveries[0].payload["text"]
                .as_str()
                .is_some_and(|text| text.contains("permission allowed"))
        );

        let root = tempfile::tempdir().unwrap();
        let (bridge, driver) = interaction_bridge(root.path(), InteractionMode::Question);
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let interrupt = Arc::new(super::super::RunInterrupt::default());
        let run = tokio::spawn(bridge.core.clone().run_batch(
            vec![test_message("om_question", "oc_question")],
            interrupt,
            bridge.core.scope_generation("oc_question"),
            2,
            "ou_user".into(),
            rx,
        ));
        tx.send(InteractionDecision::Question {
            request_id: "q-core-1".into(),
            question_index: 0,
            option_index: 1,
            submit: false,
            texts: Vec::new(),
            by: "ou_user".into(),
        })
        .unwrap();
        tx.send(InteractionDecision::Question {
            request_id: "q-core-1".into(),
            question_index: 0,
            option_index: 1,
            submit: true,
            texts: Vec::new(),
            by: "ou_user".into(),
        })
        .unwrap();
        tokio::time::timeout(Duration::from_secs(5), run)
            .await
            .expect("question run timed out")
            .expect("run task")
            .expect("question run");
        let response = driver.question_response.lock().unwrap().clone().unwrap();
        assert_eq!(response.answers[0].question_id, "fruit");
        assert_eq!(response.answers[0].answers, vec!["Banana"]);
        let interaction = InteractionRepository::get(
            bridge.durable.as_ref(),
            &larkline_kernel::domain::InteractionId::new("q-core-1"),
        )
        .await
        .unwrap()
        .expect("question interaction persisted");
        assert_eq!(
            interaction.status,
            larkline_kernel::domain::InteractionStatus::Responded
        );
        assert_eq!(bridge.durable.turn_statuses(), vec![TurnStatus::Completed]);
        assert!(
            bridge.delivered_outbox()[0].payload["text"]
                .as_str()
                .is_some_and(|text| text.contains("question answered"))
        );
    }

    #[tokio::test]
    async fn unified_run_cancellation_preserves_partial_answer_and_cancels_turn() {
        let root = tempfile::tempdir().unwrap();
        let (bridge, driver) = interaction_bridge(root.path(), InteractionMode::Blocking);
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        drop(tx);
        let interrupt = Arc::new(super::super::RunInterrupt::default());
        let run = tokio::spawn(bridge.core.clone().run_batch(
            vec![test_message("om_cancel", "oc_cancel")],
            Arc::clone(&interrupt),
            bridge.core.scope_generation("oc_cancel"),
            3,
            "ou_user".into(),
            rx,
        ));
        tokio::time::timeout(Duration::from_secs(5), driver.started.notified())
            .await
            .expect("driver did not start");
        interrupt.request();
        tokio::time::timeout(Duration::from_secs(5), run)
            .await
            .expect("cancel run timed out")
            .expect("run task")
            .expect("cancel run");
        assert!(driver.canceled.load(std::sync::atomic::Ordering::SeqCst));
        assert_eq!(bridge.durable.turn_statuses(), vec![TurnStatus::Cancelled]);
        let deliveries = bridge.delivered_outbox();
        assert_eq!(deliveries.len(), 1);
        let text = deliveries[0].payload["text"].as_str().unwrap_or_default();
        assert!(text.contains("partial answer"), "{text}");
    }

    #[tokio::test]
    async fn unified_run_persists_events_turn_outbox_and_native_session() {
        let root = tempfile::tempdir().unwrap();
        let mut profile = ProfileConfig::new(
            AgentKind::Claude,
            "cli_test_app",
            larkline_kernel::config::SecretInput::Plain("secret".into()),
            larkline_kernel::config::TenantBrand::Feishu,
        );
        profile.preferences = Some(Preferences {
            message_reply: Some(larkline_kernel::config::MessageReplyMode::Text),
            message_reply_migrated: Some(true),
            ..Default::default()
        });
        let bridge = TestBridge::new(root.path(), profile);
        let driver = Arc::new(EchoDriver::new());
        bridge
            .agent_registry()
            .register(Arc::new(EchoAdapter(driver.clone())));
        let message: InboundMessage = serde_json::from_value(json!({
            "message_id": "om_live_1",
            "chat_id": "oc_live",
            "chat_type": "p2p",
            "sender_id": "ou_user",
            "sender": { "open_id": "ou_user", "sender_type": "user" },
            "text": "hi",
        }))
        .unwrap();
        let (_tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let interrupt = Arc::new(super::super::RunInterrupt::default());
        bridge
            .core
            .clone()
            .run_batch(
                vec![message],
                interrupt,
                bridge.core.scope_generation("oc_live"),
                7,
                "ou_user".into(),
                rx,
            )
            .await
            .unwrap();

        assert_eq!(bridge.durable.turn_count(), 1);
        assert_eq!(bridge.durable.turn_statuses(), vec![TurnStatus::Completed]);
        assert!(bridge.durable.event_count() >= 5);
        let deliveries = bridge.delivered_outbox();
        assert_eq!(deliveries.len(), 1);
        assert!(
            deliveries[0].payload["text"]
                .as_str()
                .is_some_and(|text| text.contains("hello unified")),
            "{:?}",
            deliveries[0].payload
        );
        let snapshots = bridge.durable.final_replies();
        assert_eq!(snapshots.len(), 1, "final reply snapshot must be persisted");
        assert!(
            snapshots[0].1["text"]
                .as_str()
                .is_some_and(|text| text.contains("hello unified")),
            "{:?}",
            snapshots[0].1
        );
        let session = bridge
            .durable
            .agent_session(&AgentSessionRecordId::new("agent-session:oc_live:claude"))
            .expect("agent session persisted");
        assert_eq!(session.native_session_id.as_deref(), Some("native-test-1"));
        assert_eq!(driver.ended_sessions(), 1, "core run must end its session");
    }

    #[tokio::test]
    async fn duplicate_idempotency_turn_is_rejected() {
        let root = tempfile::tempdir().unwrap();
        let mut profile = ProfileConfig::new(
            AgentKind::Claude,
            "cli_test_app",
            larkline_kernel::config::SecretInput::Plain("secret".into()),
            larkline_kernel::config::TenantBrand::Feishu,
        );
        profile.preferences = Some(Preferences {
            message_reply: Some(larkline_kernel::config::MessageReplyMode::Text),
            message_reply_migrated: Some(true),
            ..Default::default()
        });
        let bridge = TestBridge::new(root.path(), profile);
        let driver = Arc::new(EchoDriver::new());
        bridge
            .agent_registry()
            .register(Arc::new(EchoAdapter(driver)));
        let message: InboundMessage = serde_json::from_value(json!({
            "message_id": "om_dup",
            "chat_id": "oc_dup",
            "chat_type": "p2p",
            "sender_id": "ou_user",
            "sender": { "open_id": "ou_user", "sender_type": "user" },
            "text": "hi",
        }))
        .unwrap();
        let (_tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let interrupt = Arc::new(super::super::RunInterrupt::default());
        bridge
            .core
            .clone()
            .run_batch(
                vec![message.clone()],
                Arc::clone(&interrupt),
                bridge.core.scope_generation("oc_dup"),
                1,
                "ou_user".into(),
                rx,
            )
            .await
            .unwrap();
        let (_tx2, rx2) = tokio::sync::mpsc::unbounded_channel();
        bridge
            .core
            .clone()
            .run_batch(
                vec![message],
                interrupt,
                bridge.core.scope_generation("oc_dup"),
                2,
                "ou_user".into(),
                rx2,
            )
            .await
            .unwrap();
        assert_eq!(
            bridge.durable.turn_count(),
            1,
            "duplicate run idempotency key must not create or execute another turn"
        );
        assert_eq!(bridge.delivered_outbox().len(), 1);
    }
    #[tokio::test]
    async fn unified_run_retries_transient_outbox_failure_without_losing_reply() {
        use crate::ports::durable::OutboxRepository;

        let root = tempfile::tempdir().unwrap();
        let mut profile = ProfileConfig::new(
            AgentKind::Claude,
            "cli_test_app",
            larkline_kernel::config::SecretInput::Plain("secret".into()),
            larkline_kernel::config::TenantBrand::Feishu,
        );
        profile.preferences = Some(Preferences {
            message_reply: Some(larkline_kernel::config::MessageReplyMode::Text),
            message_reply_migrated: Some(true),
            ..Default::default()
        });
        let bridge = TestBridge::new(root.path(), profile);
        let driver = Arc::new(EchoDriver::new());
        bridge
            .agent_registry()
            .register(Arc::new(EchoAdapter(driver)));
        bridge.outbox_transport.fail_next(1);
        let (_tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let interrupt = Arc::new(super::super::RunInterrupt::default());
        bridge
            .core
            .clone()
            .run_batch(
                vec![test_message("om_outbox", "oc_outbox")],
                interrupt,
                bridge.core.scope_generation("oc_outbox"),
                4,
                "ou_user".into(),
                rx,
            )
            .await
            .unwrap();
        assert_eq!(bridge.durable.turn_statuses(), vec![TurnStatus::Completed]);
        assert!(bridge.delivered_outbox().is_empty());
        assert_eq!(
            OutboxRepository::pending_count(bridge.durable.as_ref())
                .await
                .unwrap(),
            1,
            "failed delivery must remain durable for retry"
        );

        let due = OutboxRepository::due(
            bridge.durable.as_ref(),
            Utc::now() + chrono::Duration::seconds(10),
            10,
        )
        .await
        .unwrap();
        assert_eq!(due.len(), 1);
        OutboxRepository::mark_retry(
            bridge.durable.as_ref(),
            &due[0].id,
            1,
            Utc::now() - chrono::Duration::seconds(1),
            "made due for test",
        )
        .await
        .unwrap();
        let report = bridge.core.dispatch_outbox_due().await.unwrap();
        assert_eq!(report.sent, 1);
        let deliveries = bridge.delivered_outbox();
        assert_eq!(deliveries.len(), 1);
        assert!(
            deliveries[0].payload["text"]
                .as_str()
                .is_some_and(|text| text.contains("hello unified"))
        );
        assert_eq!(
            OutboxRepository::pending_count(bridge.durable.as_ref())
                .await
                .unwrap(),
            0
        );
    }

    #[tokio::test]
    async fn unified_runtime_store_recovery_marks_inflight_unknown_without_replay() {
        use crate::application::durable_runtime::{BeginRun, DurableRuntime};
        use crate::application::recovery::{RecoveryManager, UnknownProviderInspector};
        use crate::ports::durable::{
            AgentSessionRepository, EventRepository, InboundMessageRepository,
            InteractionRepository, OutboxRepository, TurnRepository,
        };
        use larkline_kernel::domain::agent_event::AgentEvent as Event;
        use larkline_kernel::domain::{AgentTransport, EventId};

        let root = tempfile::tempdir().unwrap();
        let (bridge, _) = interaction_bridge(root.path(), InteractionMode::Blocking);
        let turns: Arc<dyn TurnRepository> = bridge.durable.clone();
        let events: Arc<dyn EventRepository> = bridge.durable.clone();
        let interactions: Arc<dyn InteractionRepository> = bridge.durable.clone();
        let outbox: Arc<dyn OutboxRepository> = bridge.durable.clone();
        let agent_sessions: Arc<dyn AgentSessionRepository> = bridge.durable.clone();
        let inbound: Arc<dyn InboundMessageRepository> = bridge.durable.clone();
        let durable = DurableRuntime::new(
            Arc::clone(&turns),
            events,
            Arc::clone(&interactions),
            Arc::clone(&outbox),
            Arc::clone(&agent_sessions),
            inbound,
        );
        let BeginRun::Active(mut run) = durable
            .begin_run(
                "oc_recovery",
                AgentKind::Claude,
                AgentTransport::NativeStdio,
                root.path().to_path_buf(),
                "message:om_recovery",
                Duration::from_secs(60),
            )
            .await
            .unwrap()
        else {
            panic!("fresh idempotency key must create an active run");
        };
        run.record(AgentEventEnvelope {
            event_id: EventId::new("recovery-evt-1"),
            session_id: run.session_id().clone(),
            agent_session_id: run.agent_session_id().clone(),
            turn_id: Some(run.turn_id().clone()),
            provider_id: run.provider_id().clone(),
            sequence: 0,
            occurred_at: Utc::now(),
            event: Event::TurnStarted,
            native: None,
        })
        .await
        .unwrap();
        let recovery = RecoveryManager::new(
            turns,
            interactions,
            outbox,
            agent_sessions,
            Arc::new(UnknownProviderInspector),
            Arc::new(larkline_kernel::ports::SystemClock),
        );
        let report = recovery.recover().await.unwrap();
        assert_eq!(report.unknown_turns, 1);
        assert_eq!(report.due_outbox, 0);
        assert_eq!(bridge.durable.turn_statuses(), vec![TurnStatus::Unknown]);
        let session = bridge
            .durable
            .agent_session(&AgentSessionRecordId::new(
                "agent-session:oc_recovery:claude",
            ))
            .unwrap();
        assert_eq!(session.status, AgentSessionStatus::Failed);
        assert!(
            bridge.delivered_outbox().is_empty(),
            "recovery must not replay a prompt or deliver a fabricated reply"
        );
    }

    #[tokio::test]
    async fn unified_run_records_process_exit_as_unknown_durable_turn() {
        let root = tempfile::tempdir().unwrap();
        let mut profile = ProfileConfig::new(
            AgentKind::Claude,
            "cli_test_app",
            larkline_kernel::config::SecretInput::Plain("secret".into()),
            larkline_kernel::config::TenantBrand::Feishu,
        );
        profile.preferences = Some(Preferences {
            message_reply: Some(larkline_kernel::config::MessageReplyMode::Text),
            message_reply_migrated: Some(true),
            ..Default::default()
        });
        let bridge = TestBridge::new(root.path(), profile);
        let driver = Arc::new(EchoDriver::crashing(AgentError::with_kind(
            larkline_kernel::domain::error::AgentErrorKind::ProcessExited,
            "fake provider crashed",
        )));
        bridge
            .agent_registry()
            .register(Arc::new(EchoAdapter(driver.clone())));
        let message: InboundMessage = serde_json::from_value(json!({
            "message_id": "om_crash_1",
            "chat_id": "oc_crash",
            "chat_type": "p2p",
            "sender_id": "ou_user",
            "sender": { "open_id": "ou_user", "sender_type": "user" },
            "text": "hi",
        }))
        .unwrap();
        let (_tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let interrupt = Arc::new(super::super::RunInterrupt::default());
        bridge
            .core
            .clone()
            .run_batch(
                vec![message],
                interrupt,
                bridge.core.scope_generation("oc_crash"),
                9,
                "ou_user".into(),
                rx,
            )
            .await
            .unwrap();
        assert_eq!(
            bridge.durable.turn_statuses(),
            vec![TurnStatus::Unknown],
            "process exit must be recorded as Unknown, not Failed"
        );
        assert_eq!(driver.ended_sessions(), 1);
    }

    #[tokio::test]
    async fn doctor_echo_runs_opt_in_probe_without_durable_side_effects() {
        let root = tempfile::tempdir().unwrap();
        let mut profile = ProfileConfig::new(
            AgentKind::Claude,
            "cli_test_app",
            larkline_kernel::config::SecretInput::Plain("secret".into()),
            larkline_kernel::config::TenantBrand::Feishu,
        );
        profile.access = Some(crate::config::Access {
            admins: vec!["ou_user".into()],
            ..crate::config::Access::default()
        });
        let bridge = TestBridge::new(root.path(), profile);
        let driver = Arc::new(EchoDriver::new());
        bridge
            .agent_registry()
            .register(Arc::new(EchoAdapter(driver.clone())));
        let message: InboundMessage = serde_json::from_value(json!({
            "message_id": "om_doctor_echo",
            "chat_id": "oc_doctor",
            "chat_type": "group",
            "sender_id": "ou_user",
            "sender": { "open_id": "ou_user", "sender_type": "user" },
            "text": "/doctor echo",
        }))
        .unwrap();
        let before_turns = bridge.durable.turn_count();
        let outcome =
            crate::application::commands::handle(&bridge.core, &message, "/doctor", "echo")
                .await
                .expect("doctor command handled");
        assert!(
            outcome
                .reply
                .contains("agent echo check: ok (hello unified)"),
            "{}",
            outcome.reply
        );
        assert_eq!(driver.ended_sessions(), 1);
        assert_eq!(
            bridge.durable.turn_count(),
            before_turns,
            "opt-in echo probe must not write a durable turn"
        );
    }
}

#[cfg(test)]
mod card_click_auth_tests {
    use super::*;
    use crate::config::{Access, AgentKind, ProfileConfig, ProfileMode, SecretInput, TenantBrand};
    use crate::domain::action::{
        CardActionContext, CardActionEvent, CardActionOperator, CardActionPayload,
    };
    use crate::ports::callback::{
        AGENT_CALLBACK_ACTION, CallbackAuthPort, CallbackExpected, CallbackPayload,
        CallbackRejection,
    };
    use crate::ports::owner::{OwnerDirectory, OwnerInfo};
    use crate::test_support::{FailingOwnerDirectory, TestBridge};
    use async_trait::async_trait;
    use serde_json::json;

    struct FixedOwner(Option<String>);

    #[async_trait]
    impl OwnerDirectory for FixedOwner {
        async fn fetch_owner(&self, _app_id: &str) -> Result<Option<OwnerInfo>, String> {
            Ok(self.0.clone().map(|open_id| OwnerInfo { open_id }))
        }
    }

    struct AcceptValidToken;

    impl CallbackAuthPort for AcceptValidToken {
        fn verify(
            &self,
            token: &str,
            expected: &CallbackExpected,
        ) -> Result<CallbackPayload, CallbackRejection> {
            if token != "valid" || expected.action != AGENT_CALLBACK_ACTION {
                return Err(CallbackRejection::BadSignature);
            }
            Ok(CallbackPayload {
                r: "run-1".into(),
                s: expected.scope.clone(),
                c: expected.chat_id.clone(),
                o: expected.operator_open_id.clone(),
                a: expected.action.clone(),
                exp: i64::MAX,
                fp: "fp".into(),
                n: "nonce".into(),
                kv: 1,
            })
        }
    }

    fn profile_with(access: Option<Access>, mode: ProfileMode) -> ProfileConfig {
        let mut profile = ProfileConfig::new(
            AgentKind::Claude,
            "app_owner",
            SecretInput::Plain("secret".into()),
            TenantBrand::Feishu,
        );
        profile.mode = mode;
        profile.access = access;
        profile
    }

    fn click_action(operator: &str, chat_id: &str, token: &str) -> CardActionEvent {
        CardActionEvent {
            operator: CardActionOperator {
                open_id: Some(operator.into()),
                ..Default::default()
            },
            action: CardActionPayload {
                value: json!({
                    "__bridge_cb": true,
                    "bridge_token": token,
                    "choice": "yes",
                }),
                form_value: None,
                raw: json!({}),
            },
            card_context: Some(CardActionContext {
                open_chat_id: Some(chat_id.into()),
                open_message_id: Some("om_card".into()),
                ..Default::default()
            }),
            raw: json!({}),
        }
    }

    async fn click_queued(
        owner_source: Arc<dyn OwnerDirectory>,
        profile: ProfileConfig,
        operator: &str,
        chat_id: &str,
        token: &str,
    ) -> bool {
        let root = tempfile::tempdir().unwrap();
        let bridge = TestBridge::with_owner_and_callback_auth(
            root.path(),
            profile,
            owner_source,
            Arc::new(AcceptValidToken),
        );
        let result = bridge
            .core
            .handle_card_action(&click_action(operator, chat_id, token))
            .await;
        assert!(
            result.is_none(),
            "agent callbacks are forwarded, not text-replied"
        );
        let queued = !bridge.core.queued_scope_list().is_empty();
        bridge.core.pending.lock().unwrap().cancel(chat_id);
        queued
    }

    #[tokio::test]
    async fn card_click_allows_runtime_owner_without_static_lists() {
        assert!(
            click_queued(
                Arc::new(FixedOwner(Some("ou_owner".into()))),
                profile_with(None, ProfileMode::Personal),
                "ou_owner",
                "oc_click",
                "valid",
            )
            .await
        );
    }

    #[tokio::test]
    async fn card_click_denies_non_owner_and_owner_lookup_failures_fail_closed() {
        assert!(
            !click_queued(
                Arc::new(FixedOwner(Some("ou_owner".into()))),
                profile_with(None, ProfileMode::Personal),
                "ou_other",
                "oc_click",
                "valid",
            )
            .await
        );
        assert!(
            !click_queued(
                Arc::new(FailingOwnerDirectory::failure("offline")),
                profile_with(None, ProfileMode::Personal),
                "ou_owner",
                "oc_click",
                "valid",
            )
            .await
        );
        assert!(
            !click_queued(
                Arc::new(FailingOwnerDirectory::failure("offline")),
                profile_with(None, ProfileMode::Personal),
                "ou_other",
                "oc_click",
                "bad-token",
            )
            .await
        );
    }

    #[tokio::test]
    async fn card_click_keeps_static_access_and_team_mode_and_can_use_owner_when_static_absent() {
        let allowed_user = profile_with(
            Some(Access {
                allowed_users: vec!["ou_static".into()],
                ..Access::default()
            }),
            ProfileMode::Personal,
        );
        assert!(
            click_queued(
                Arc::new(FailingOwnerDirectory::failure("offline")),
                allowed_user,
                "ou_static",
                "oc_other",
                "valid",
            )
            .await
        );

        let allowed_chat = profile_with(
            Some(Access {
                allowed_chats: vec!["oc_allowed".into()],
                ..Access::default()
            }),
            ProfileMode::Personal,
        );
        assert!(
            click_queued(
                Arc::new(FailingOwnerDirectory::failure("offline")),
                allowed_chat,
                "ou_other",
                "oc_allowed",
                "valid",
            )
            .await
        );

        assert!(
            click_queued(
                Arc::new(FailingOwnerDirectory::failure("offline")),
                profile_with(None, ProfileMode::Team),
                "ou_anyone",
                "oc_any",
                "valid",
            )
            .await
        );
    }
}
