//! Unified AgentDriver run loop.
//!
//! A run owns one driver session/turn, consumes `AgentEventEnvelope`s directly
//! from the driver sink, persists/folds them through [`DurableRun`], renders
//! [`ConversationView`] cards, and resolves unified permission/question
//! interactions via [`PermissionManager`].

use crate::chat::*;

use std::sync::Arc;
use std::time::Instant;

use async_trait::async_trait;
use chrono::Utc;

use crate::chat::{CARD_UPDATE_INTERVAL, STREAMING_ELEMENT_ID};
use crate::durable::{BeginRun, DurableRun};
use crate::execution::cot::{COT_DEGRADED_NOTICE_KEY, CotPlan, CotRun, CotRunParams};
use crate::execution::prompt::*;
use crate::execution::reaction::*;
use crate::execution::render::*;
use crate::execution::state::*;
use crate::execution::watchdog::*;
use crate::presentation::build_agent_prompt_with_attachments;
use crate::presentation::reply;
use larkline_contract::model::prompt::PromptContext;
use larkline_contract::model::view_model::ConversationView;
use larkline_contract::ports::agent_driver::{
    AgentEventSink, AgentSessionHandle, DriverContext, SendMessageRequest,
};
use larkline_contract::ports::media::{NormalizedAttachment, to_prompt_attachments};
use larkline_contract::ports::platform::PlatformStream;
use larkline_contract::presentation::{CardRenderOptions, PermissionCardInput, QuestionCardInput};
use larkline_kernel::config::{MessageReplyMode, ProfileConfig, ProviderId};
use larkline_kernel::domain::PermissionDecision;
use larkline_kernel::domain::agent_event::{
    AgentEvent, AgentEventEnvelope, ContentBlock, ImageSource,
};
use larkline_kernel::domain::card::RenderedCard;
use larkline_kernel::domain::interaction::{
    PermissionRequest as UnifiedPermissionRequest, QuestionAnswer as KernelQuestionAnswer,
    QuestionRequest as UnifiedQuestionRequest,
};
use larkline_kernel::domain::message::{ChatType, InboundMessage, MessageSenderType};
use larkline_kernel::domain::permission::RunPermissions;
use larkline_kernel::domain::{
    AgentError, AgentErrorKind, AgentSessionStatus, ConversationScopeId, ProfileId,
    QuestionResponse as KernelQuestionResponse, TurnStatus, UsageInfo, WorkspaceId,
};

mod cards;

use cards::{
    ConversationCardContext, FinalReplyPayload, FinalizeConversation, RefreshConversationCard,
    StreamingAnswerTracker,
};
pub mod cot;
mod headless;
mod interactions;
pub(crate) mod prompt;
pub mod reaction;
pub(crate) mod render;
pub(crate) mod state;
pub mod task;
pub(crate) mod watchdog;
pub mod workspace_policy;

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
        let locale = self.localizer_for_scope(&scope).await;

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

        let attachments = tokio::select! {
            biased;
            _ = interrupt.wait() => return Ok(()),
            attachments = self.resolve_attachments(&batch, &profile) => attachments,
        };
        if interrupt.is_requested() {
            return Ok(());
        }
        let plan_mode = effective.plan_mode || self.plan_mode_enabled(&scope);
        let escaped_literal = batch[0].raw_content == "__larkline_escaped_literal__";
        let raw_provider_command = batch.len() == 1
            && !escaped_literal
            && batch[0].text.trim().starts_with('/')
            && !batch[0].text.trim().starts_with("//");
        let mut prompt = if raw_provider_command {
            batch[0].text.trim().to_string()
        } else {
            self.build_batch_prompt(&batch, &attachments)
        };
        if plan_mode && !raw_provider_command {
            prompt = format!(
                "[Plan mode is enabled: analyze the request and produce a concrete implementation plan. Do not modify files or run mutating commands.]\n\n{prompt}"
            );
        }
        let reply_mode = profile.message_reply();
        let idle_minutes = self.run_idle_timeout_minutes(&scope).await;
        let images = accepted_image_paths(&attachments);

        // Durable turn/session creation. Duplicate message idempotency keys
        // never execute the prompt again.
        let idempotency_key = format!("message:{last_message_id}");
        let descriptor = match self.agent_registry.driver(agent, Some(&cwd)).await {
            Ok(descriptor) => descriptor,
            Err(error) => {
                let message = format!("{} driver unavailable: {error}", agent.display_name());
                let _ = reply::send_text(
                    &*self.transport,
                    &scope,
                    &chat_id,
                    Some(&last_message_id),
                    message.clone(),
                )
                .await;
                return Err(anyhow::anyhow!(message));
            }
        };
        let described = match descriptor.describe().await {
            Ok(described) => described,
            Err(error) => {
                let message = format!("{error}");
                let _ = reply::send_text(
                    &*self.transport,
                    &scope,
                    &chat_id,
                    Some(&last_message_id),
                    message.clone(),
                )
                .await;
                return Err(anyhow::anyhow!(message));
            }
        };
        if interrupt.is_requested() {
            return Ok(());
        }
        let origin = larkline_contract::model::durable::TurnOrigin {
            profile_id: ProfileId::new(&self.profile_name),
            scope: scope.clone(),
            chat_id: chat_id.clone(),
            source_message_id: last_message_id.clone(),
            reply_mode: reply_mode_label(reply_mode).to_string(),
        };
        let mut durable_run = match self
            .durable
            .begin_run_with_origin(crate::durable::BeginRunRequest {
                scope: &scope,
                provider: agent,
                transport: described.transport,
                cwd: cwd.clone(),
                idempotency_key: &idempotency_key,
                interaction_timeout: self.approval_timeout,
                origin: Some(origin),
            })
            .await
        {
            Ok(BeginRun::Duplicate(turn)) => {
                tracing::info!(scope = %scope, turn = %turn.id, "duplicate run idempotency key; skipping");
                return Ok(());
            }
            Ok(BeginRun::Active(run)) => run,
            Err(error) => {
                let message = format!("failed to start durable turn: {error}");
                let _ = reply::send_text(
                    &*self.transport,
                    &scope,
                    &chat_id,
                    Some(&last_message_id),
                    message.clone(),
                )
                .await;
                return Err(anyhow::anyhow!(message));
            }
        };
        self.metrics.run_started();

        let lease_access = if plan_mode {
            crate::execution::workspace_policy::WorkspaceAccess::Read
        } else {
            crate::execution::workspace_policy::WorkspaceAccess::Write
        };
        let _workspace_lease = tokio::select! {
            biased;
            _ = interrupt.wait() => {
                durable_run.finish(TurnStatus::Cancelled, None).await;
                return Ok(());
            }
            lease = self.workspace_leases.acquire(&cwd, lease_access) => lease,
        };
        if interrupt.is_requested() {
            durable_run.finish(TurnStatus::Cancelled, None).await;
            return Ok(());
        }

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
                locale,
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
        view.provider_id = Some(*durable_run.provider_id());
        view.turn_id = Some(durable_run.turn_id().clone());
        view.status = larkline_contract::model::view_model::ConversationStatus::Running;
        view.model = effective.model.clone();
        view.effort = effective.effort.clone();

        let mut streaming: Option<Box<dyn PlatformStream>> = None;
        let mut message_id: Option<String> = None;
        let mut paused = false;
        let mut stream_tracker = StreamingAnswerTracker::new();
        let pause_deadline =
            card_format.map(|_| tokio::time::Instant::from_std(started + self.card_safe_age));
        if let Some(format) = card_format {
            let card = self
                .conversation_card(ConversationCardContext {
                    profile: &profile,
                    view: &view,
                    format,
                    scope: &scope,
                    started,
                    stop: Some((&scope, &self.tokens.sign(&scope, "stop"))),
                    paused: false,
                })
                .await;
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
            display_locale: locale.locale(),
        };
        let (event_tx, mut event_rx) = tokio::sync::mpsc::unbounded_channel::<AgentEventEnvelope>();
        let sink: Arc<dyn larkline_contract::ports::agent_driver::AgentEventSink> =
            Arc::new(ChannelEventSink { tx: event_tx });
        let mut run_permissions =
            crate::commands::run_permissions_for_scope(&self, &scope, &profile).await;
        if plan_mode {
            run_permissions = RunPermissions {
                default_access: larkline_kernel::domain::permission::AccessMode::ReadOnly,
                max_access: larkline_kernel::domain::permission::AccessMode::ReadOnly,
                claude_permission_mode: Some(
                    larkline_kernel::domain::permission::ClaudePermissionMode::Plan,
                ),
            };
        }
        let session: AgentSessionHandle = if let Some(native_session_id) = resume.clone() {
            match descriptor
                .resume_session(
                    larkline_contract::ports::agent_driver::ResumeSessionRequest {
                        context: context.clone(),
                        agent_session_id: durable_run.agent_session_id().clone(),
                        native_session_id: native_session_id.clone(),
                        cwd: cwd.clone(),
                        model: effective.model.clone(),
                        effort: effective.effort.clone(),
                        permissions: run_permissions,
                        event_sink: Arc::clone(&sink),
                    },
                )
                .await
            {
                Ok(session) => session,
                Err(resume_error) => {
                    let unsupported = resume_error.kind == Some(AgentErrorKind::Unsupported);
                    if unsupported {
                        view.push_notice(larkline_i18n::tr!(
                            locale,
                            "execution.notice.resume_unsupported",
                            agent = agent.display_name()
                        ));
                    }
                    let session = match descriptor
                        .start_session(
                            larkline_contract::ports::agent_driver::StartSessionRequest {
                                context: context.clone(),
                                agent_session_id: durable_run.agent_session_id().clone(),
                                cwd: cwd.clone(),
                                model: effective.model.clone(),
                                effort: effective.effort.clone(),
                                permissions: run_permissions,
                                event_sink: Arc::clone(&sink),
                            },
                        )
                        .await
                    {
                        Ok(session) => session,
                        Err(error) => {
                            if let Some(run) = cot.take() {
                                let _ = run
                                    .finish(
                                        crate::execution::cot::CotTermination::Failed,
                                        Some(error.message.as_str()),
                                    )
                                    .await;
                            }
                            self.finish_failed_run(
                                &mut durable_run,
                                &mut view,
                                error.clone(),
                                agent,
                                locale,
                            )
                            .await;
                            let _ = self
                                .finalize_conversation(FinalizeConversation {
                                    scope: &scope,
                                    chat_id: &chat_id,
                                    streaming: &mut streaming,
                                    message_id: message_id.as_deref(),
                                    source_message_id: Some(&last_message_id),
                                    view: &view,
                                    reply_mode,
                                    started,
                                    paused,
                                    agent,
                                    durable_run: Some(&mut durable_run),
                                    terminal_status: crate::durable::failure_turn_status(&error),
                                    terminal_error: Some(&error),
                                })
                                .await;
                            return Err(error.into());
                        }
                    };
                    if !unsupported {
                        tracing::warn!(
                            scope = %scope,
                            native_session_id = %native_session_id,
                            error = %resume_error,
                            "session resume failed; cleared stale binding and started a new session"
                        );
                        if let Err(error) = self.sessions.clear_agent(&scope, agent).await {
                            tracing::warn!(
                                scope = %scope,
                                error = %error,
                                "failed to clear stale session binding"
                            );
                        }
                        view.push_notice(larkline_i18n::tr!(
                            locale,
                            "execution.notice.resume_failed",
                            agent = agent.display_name()
                        ));
                    }
                    session
                }
            }
        } else {
            match descriptor
                .start_session(
                    larkline_contract::ports::agent_driver::StartSessionRequest {
                        context: context.clone(),
                        agent_session_id: durable_run.agent_session_id().clone(),
                        cwd: cwd.clone(),
                        model: effective.model.clone(),
                        effort: effective.effort.clone(),
                        permissions: run_permissions,
                        event_sink: Arc::clone(&sink),
                    },
                )
                .await
            {
                Ok(session) => session,
                Err(error) => {
                    if let Some(run) = cot.take() {
                        let _ = run
                            .finish(
                                crate::execution::cot::CotTermination::Failed,
                                Some(error.message.as_str()),
                            )
                            .await;
                    }
                    self.finish_failed_run(
                        &mut durable_run,
                        &mut view,
                        error.clone(),
                        agent,
                        locale,
                    )
                    .await;
                    let _ = self
                        .finalize_conversation(FinalizeConversation {
                            scope: &scope,
                            chat_id: &chat_id,
                            streaming: &mut streaming,
                            message_id: message_id.as_deref(),
                            source_message_id: Some(&last_message_id),
                            view: &view,
                            reply_mode,
                            started,
                            paused,
                            agent,
                            durable_run: Some(&mut durable_run),
                            terminal_status: crate::durable::failure_turn_status(&error),
                            terminal_error: Some(&error),
                        })
                        .await;
                    return Err(error.into());
                }
            }
        };

        // Release the local sink handle immediately so that if the driver
        // crashes and drops its clone, `event_rx.recv()` returns `None` and
        // `RunTick::Closed` fires instead of hanging indefinitely.
        drop(sink);

        if interrupt.is_requested() {
            descriptor.end_session(&session).await.ok();
            if let Some(run) = cot.take() {
                let _ = run
                    .finish(crate::execution::cot::CotTermination::Interrupted, None)
                    .await;
            }
            view.status = larkline_contract::model::view_model::ConversationStatus::Cancelled;
            view.push_notice(locale.t("execution.notice.interrupted", &[]));
            let _ = self
                .finalize_conversation(FinalizeConversation {
                    scope: &scope,
                    chat_id: &chat_id,
                    streaming: &mut streaming,
                    message_id: message_id.as_deref(),
                    source_message_id: Some(&last_message_id),
                    view: &view,
                    reply_mode,
                    started,
                    paused,
                    agent,
                    durable_run: Some(&mut durable_run),
                    terminal_status: TurnStatus::Cancelled,
                    terminal_error: None,
                })
                .await;
            return Ok(());
        }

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
            if let Some(run) = cot.take() {
                let _ = run
                    .finish(
                        crate::execution::cot::CotTermination::Failed,
                        Some(error.message.as_str()),
                    )
                    .await;
            }
            self.finish_failed_run(&mut durable_run, &mut view, error.clone(), agent, locale)
                .await;
            let _ = self
                .finalize_conversation(FinalizeConversation {
                    scope: &scope,
                    chat_id: &chat_id,
                    streaming: &mut streaming,
                    message_id: message_id.as_deref(),
                    source_message_id: Some(&last_message_id),
                    view: &view,
                    reply_mode,
                    started,
                    paused,
                    agent,
                    durable_run: Some(&mut durable_run),
                    terminal_status: crate::durable::failure_turn_status(&error),
                    terminal_error: Some(&error),
                })
                .await;
            return Err(error.into());
        }

        let now = tokio::time::Instant::now();
        let deadline = wall_clock_deadline(idle_minutes, now);
        let mut watchdog = IdleWatchdog::new(idle_minutes, self.idle_timeout_unit, now);
        let mut last_update = Instant::now();
        let mut pending_flush: Option<tokio::time::Instant> = None;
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
                _ = wait_until_optional(pending_flush) => RunTick::FlushCard,
                event = event_rx.recv() => match event {
                    Some(event) => RunTick::Event(Box::new(event)),
                    None => RunTick::Closed,
                },
            };
            match tick {
                RunTick::Interrupted => {
                    interrupted = true;
                    view.status =
                        larkline_contract::model::view_model::ConversationStatus::Cancelled;
                    view.push_notice(locale.t("execution.notice.interrupted", &[]));
                    let _ = descriptor
                        .cancel_turn(
                            &session,
                            &larkline_contract::ports::agent_driver::TurnHandle {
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
                    view.status =
                        larkline_contract::model::view_model::ConversationStatus::Cancelled;
                    view.push_notice(larkline_i18n::tr!(
                        locale,
                        "execution.notice.idle_timeout",
                        minutes = minutes
                    ));
                    let turn = larkline_contract::ports::agent_driver::TurnHandle {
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
                    view.status =
                        larkline_contract::model::view_model::ConversationStatus::Cancelled;
                    view.push_notice(locale.t("execution.notice.run_timeout", &[]));
                    let turn = larkline_contract::ports::agent_driver::TurnHandle {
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
                RunTick::FlushCard => {
                    pending_flush = None;
                    if let Some(format) = card_format
                        && !paused
                        && !view.status.is_terminal()
                    {
                        self.refresh_conversation_card(RefreshConversationCard {
                            scope: &scope,
                            streaming: &mut streaming,
                            message_id: message_id.as_deref(),
                            profile: &profile,
                            view: &view,
                            format,
                            started,
                            stop: Some((&scope, &self.tokens.sign(&scope, "stop"))),
                            content_only: !stream_tracker.full_refresh_needed(),
                            tracker: Some(&mut stream_tracker),
                        })
                        .await;
                        last_update = Instant::now();
                    }
                }
                RunTick::PauseElapsed => {
                    pending_flush = None;
                    if let Some(format) = card_format {
                        if !view.is_empty() {
                            let stop_token = self.tokens.sign(&scope, "stop");
                            let stop = (!view.status.is_terminal())
                                .then_some((scope.as_str(), stop_token.as_str()));
                            let card = self
                                .conversation_card(ConversationCardContext {
                                    profile: &profile,
                                    view: &view,
                                    format,
                                    scope: &scope,
                                    started,
                                    stop,
                                    paused: true,
                                })
                                .await;
                            // Update and close the existing progress card in
                            // place rather than posting a duplicate card while
                            // leaving the original streaming card open.
                            let mut updated = false;
                            if let Some(handle) = streaming.as_mut()
                                && handle.is_live()
                            {
                                if handle.set_card(&card).await.is_ok_and(|ok| ok) {
                                    updated = true;
                                }
                                let _ = handle.finish("").await;
                            }
                            if !updated
                                && let Some(id) = message_id.as_deref()
                                && self.transport.update_card_message(id, &card).await.is_ok()
                            {
                                updated = true;
                            }
                            if !updated {
                                let _ = reply::send_card(
                                    &*self.transport,
                                    &scope,
                                    &chat_id,
                                    Some(&last_message_id),
                                    &card,
                                )
                                .await;
                            }
                        } else if let Some(handle) = streaming.as_mut() {
                            let _ = handle.finish("").await;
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
                    let envelope = *envelope;
                    if envelope.agent_session_id != session.agent_session_id {
                        continue;
                    }
                    stream_tracker.observe_event(&view, &envelope.event);
                    let deferred_terminal = matches!(
                        &envelope.event,
                        AgentEvent::TurnCompleted
                            | AgentEvent::TurnFailed { .. }
                            | AgentEvent::TurnCancelled
                    );
                    let record_result = if deferred_terminal {
                        let _ = view.apply(&envelope);
                        let snapshot_view = if cot_path {
                            answer_only_view(&view)
                        } else {
                            view.clone()
                        };
                        let snapshot = self
                            .build_final_reply_payload(FinalReplyPayload {
                                profile: &profile,
                                scope: &scope,
                                chat_id: &chat_id,
                                source_message_id: &last_message_id,
                                message_id: message_id.as_deref(),
                                view: &snapshot_view,
                                reply_mode,
                                started,
                                paused,
                            })
                            .await;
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
                            let stop_token = self.tokens.sign(&scope, "stop");
                            if let Err(error) = self
                                .handle_unified_permission(
                                    interactions::PermissionInteraction {
                                        context: interactions::InteractionContext {
                                            scope: &scope,
                                            chat_id: &chat_id,
                                            source_message_id: &last_message_id,
                                            operator: &operator,
                                            run_id,
                                            session: &session,
                                            driver: descriptor.as_ref(),
                                            interrupt: &interrupt,
                                        },
                                        profile: &profile,
                                        cwd: &cwd_str,
                                        started,
                                        streaming: &mut streaming,
                                        conversation_message_id: message_id.as_deref(),
                                        stop: Some((scope.as_str(), stop_token.as_str())),
                                        tracker: Some(&mut stream_tracker),
                                    },
                                    interactions::InteractionState {
                                        rx: &mut interaction_rx,
                                        watchdog: &mut watchdog,
                                        view: &mut view,
                                        durable_run: &mut durable_run,
                                    },
                                    request.clone(),
                                )
                                .await
                            {
                                tracing::warn!(%error, "permission interaction failed");
                            }
                        }
                        AgentEvent::QuestionRequested { request } => {
                            if let Err(error) = self
                                .handle_unified_question(
                                    interactions::InteractionContext {
                                        scope: &scope,
                                        chat_id: &chat_id,
                                        source_message_id: &last_message_id,
                                        operator: &operator,
                                        run_id,
                                        session: &session,
                                        driver: descriptor.as_ref(),
                                        interrupt: &interrupt,
                                    },
                                    interactions::InteractionState {
                                        rx: &mut interaction_rx,
                                        watchdog: &mut watchdog,
                                        view: &mut view,
                                        durable_run: &mut durable_run,
                                    },
                                    request.clone(),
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
                            final_status = crate::durable::failure_turn_status(error);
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
                        && !view.status.is_terminal()
                    {
                        if last_update.elapsed() >= CARD_UPDATE_INTERVAL {
                            self.refresh_conversation_card(RefreshConversationCard {
                                scope: &scope,
                                streaming: &mut streaming,
                                message_id: message_id.as_deref(),
                                profile: &profile,
                                view: &view,
                                format,
                                started,
                                stop: Some((&scope, &self.tokens.sign(&scope, "stop"))),
                                content_only: !stream_tracker.full_refresh_needed(),
                                tracker: Some(&mut stream_tracker),
                            })
                            .await;
                            last_update = Instant::now();
                            pending_flush = None;
                        } else if pending_flush.is_none() {
                            // Schedule a trailing flush so streaming bursts
                            // followed by a tool/thinking pause still appear
                            // promptly on the card.
                            let remaining =
                                CARD_UPDATE_INTERVAL.saturating_sub(last_update.elapsed());
                            pending_flush = Some(tokio::time::Instant::now() + remaining);
                        }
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
                TurnStatus::Completed => crate::execution::cot::CotTermination::Completed,
                TurnStatus::Interrupted => crate::execution::cot::CotTermination::TimedOut,
                TurnStatus::Cancelled => crate::execution::cot::CotTermination::Interrupted,
                _ => crate::execution::cot::CotTermination::Failed,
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
                    locale.t(COT_DEGRADED_NOTICE_KEY, &[]),
                )
                .await;
            }
        }

        let mut final_view = view.clone();
        if cot_path {
            final_view = answer_only_view(&final_view);
        }
        self.finalize_conversation(FinalizeConversation {
            scope: &scope,
            chat_id: &chat_id,
            streaming: &mut streaming,
            message_id: message_id.as_deref(),
            source_message_id: Some(&last_message_id),
            view: &final_view,
            reply_mode,
            started,
            paused,
            agent,
            durable_run: Some(&mut durable_run),
            terminal_status: final_status,
            terminal_error: final_error.as_ref(),
        })
        .await;
        Ok(())
    }

    async fn finish_failed_run(
        &self,
        run: &mut DurableRun,
        view: &mut ConversationView,
        error: AgentError,
        agent: ProviderId,
        locale: larkline_i18n::Localizer,
    ) {
        let status = crate::durable::failure_turn_status(&error);
        let _ = run
            .record_deferred_terminal_event(
                AgentEvent::TurnFailed {
                    error: error.clone(),
                },
                None,
            )
            .await;
        view.status = larkline_contract::model::view_model::ConversationStatus::Failed;
        view.error = Some(error.clone());
        view.push_notice(larkline_i18n::tr!(
            locale,
            "execution.notice.start_failed",
            agent = agent.display_name(),
            error = error.message.as_str()
        ));
        self.metrics.run_finished(status);
        let _ = self
            .permissions
            .cancel_for_turn(run.turn_id(), "run failed before interaction resolution")
            .await;
        // The caller finalizes the turn and final reply outbox atomically.
    }
}

impl CoreRuntime {
    pub async fn dispatch_outbox_due(
        &self,
    ) -> Result<
        crate::durable::outbox::DispatchReport,
        larkline_contract::ports::repositories::RepositoryError,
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
            bot_open_id: self.bot_open_id(),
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
impl larkline_contract::ports::agent_driver::AgentEventSink for ChannelEventSink {
    async fn publish(&self, event: AgentEventEnvelope) -> Result<(), AgentError> {
        self.tx
            .send(event)
            .map_err(|_| AgentError::new("run driver event channel closed"))
    }
}

enum RunTick {
    Event(Box<AgentEventEnvelope>),
    Closed,
    Interrupted,
    PauseElapsed,
    FlushCard,
    IdleTimeout,
    TimedOut,
}

async fn wait_until_optional(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

fn answer_only_view(view: &ConversationView) -> ConversationView {
    use larkline_contract::model::view_model::{MessagePart, TimelineEntry};

    struct MessageRemap {
        message_index: usize,
        part_map: Vec<(usize, usize)>,
    }

    let mut answer_only = view.clone();
    let mut messages = Vec::new();
    let mut message_map: Vec<Option<MessageRemap>> =
        (0..view.messages.len()).map(|_| None).collect();
    for (old_message_index, message) in view.messages.iter().enumerate() {
        if message.role != larkline_kernel::domain::MessageRole::Assistant {
            continue;
        }
        let mut retained = message.clone();
        retained.parts.clear();
        let mut part_map = Vec::new();
        for (old_part_index, part) in message.parts.iter().enumerate() {
            if matches!(part, MessagePart::Text { .. }) {
                let new_part_index = retained.parts.len();
                retained.parts.push(part.clone());
                part_map.push((old_part_index, new_part_index));
            }
        }
        if !retained.parts.is_empty() {
            let new_message_index = messages.len();
            messages.push(retained);
            message_map[old_message_index] = Some(MessageRemap {
                message_index: new_message_index,
                part_map,
            });
        }
    }
    let mut timeline = Vec::new();
    for entry in &view.timeline {
        match entry {
            TimelineEntry::MessagePart {
                message_index,
                part_index,
            } => {
                let Some(remap) = &message_map[*message_index] else {
                    continue;
                };
                if let Some((_, new_part_index)) =
                    remap.part_map.iter().find(|(old, _)| old == part_index)
                {
                    timeline.push(TimelineEntry::MessagePart {
                        message_index: remap.message_index,
                        part_index: *new_part_index,
                    });
                }
            }
            TimelineEntry::Notice { notice_index } => timeline.push(TimelineEntry::Notice {
                notice_index: *notice_index,
            }),
            TimelineEntry::Tool { .. } => {}
        }
    }
    answer_only.messages = messages;
    answer_only.timeline = timeline;
    answer_only.tools.clear();
    answer_only.plan = None;
    answer_only.diff = None;
    answer_only
}

#[cfg(test)]
mod tests;
