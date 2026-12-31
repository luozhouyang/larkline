use super::*;

impl CoreRuntime {
    /// Execute a non-interactive turn (comment / meeting) through the unified
    /// driver, persisting its events/turn and auto-declining interactions.
    pub async fn run_headless(
        &self,
        request: larkline_contract::ports::agent::HeadlessAgentRequest,
    ) -> Result<larkline_contract::ports::agent::HeadlessAgentOutcome, AgentError> {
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
        let access = if request.permissions.default_access
            == larkline_kernel::domain::permission::AccessMode::ReadOnly
            && request.permissions.max_access
                == larkline_kernel::domain::permission::AccessMode::ReadOnly
        {
            crate::execution::workspace_policy::WorkspaceAccess::Read
        } else {
            crate::execution::workspace_policy::WorkspaceAccess::Write
        };
        let _workspace_lease = self.workspace_leases.acquire(&request.cwd, access).await;

        let context = DriverContext {
            profile_id: request.profile_id.clone(),
            conversation_id: ConversationScopeId::new(request.scope.clone()),
            session_id: durable_run.session_id().clone(),
            workspace_id: WorkspaceId::new(format!("workspace:{}", request.cwd.display())),
            cwd: request.cwd.clone(),
            display_locale: request.display_locale,
        };
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<AgentEventEnvelope>();
        let sink: Arc<dyn AgentEventSink> = Arc::new(ChannelEventSink { tx });
        let session = if let Some(native) = request
            .native_session_id
            .clone()
            .filter(|value| !value.trim().is_empty())
        {
            match driver
                .resume_session(
                    larkline_contract::ports::agent_driver::ResumeSessionRequest {
                        context: context.clone(),
                        agent_session_id: durable_run.agent_session_id().clone(),
                        native_session_id: native,
                        cwd: request.cwd.clone(),
                        model: request.model.clone(),
                        effort: request.effort.clone(),
                        permissions: request.permissions,
                        event_sink: Arc::clone(&sink),
                    },
                )
                .await
            {
                Ok(session) => session,
                Err(resume_error) => {
                    let unsupported = resume_error.kind == Some(AgentErrorKind::Unsupported);
                    let session = match driver
                        .start_session(
                            larkline_contract::ports::agent_driver::StartSessionRequest {
                                context,
                                agent_session_id: durable_run.agent_session_id().clone(),
                                cwd: request.cwd.clone(),
                                model: request.model.clone(),
                                effort: request.effort.clone(),
                                permissions: request.permissions,
                                event_sink: Arc::clone(&sink),
                            },
                        )
                        .await
                    {
                        Ok(session) => session,
                        Err(error) => {
                            let status = crate::durable::failure_turn_status(&error);
                            durable_run.finish(status, Some(&error)).await;
                            return Err(error);
                        }
                    };
                    if !unsupported {
                        tracing::warn!(
                            scope = %request.scope,
                            error = %resume_error,
                            "session resume failed; cleared stale binding and started a new session"
                        );
                        if let Err(error) = self
                            .sessions
                            .clear_agent(&request.scope, request.kind)
                            .await
                        {
                            tracing::warn!(
                                scope = %request.scope,
                                error = %error,
                                "failed to clear stale session binding"
                            );
                        }
                    }
                    session
                }
            }
        } else {
            match driver
                .start_session(
                    larkline_contract::ports::agent_driver::StartSessionRequest {
                        context,
                        agent_session_id: durable_run.agent_session_id().clone(),
                        cwd: request.cwd.clone(),
                        model: request.model.clone(),
                        effort: request.effort.clone(),
                        permissions: request.permissions,
                        event_sink: Arc::clone(&sink),
                    },
                )
                .await
            {
                Ok(session) => session,
                Err(error) => {
                    let status = crate::durable::failure_turn_status(&error);
                    durable_run.finish(status, Some(&error)).await;
                    return Err(error);
                }
            }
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
            let status = crate::durable::failure_turn_status(&error);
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
                        status = crate::durable::failure_turn_status(&failure);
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
                        status = crate::durable::failure_turn_status(&failure);
                        error = Some(failure);
                        break;
                    }
                }
                AgentEvent::TurnCompleted => status = TurnStatus::Completed,
                AgentEvent::TurnFailed { error: failure } => {
                    status = crate::durable::failure_turn_status(failure);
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
        if status != TurnStatus::Completed {
            return Err(error.unwrap_or_else(|| {
                if status == TurnStatus::Cancelled {
                    AgentError::with_kind(AgentErrorKind::Cancelled, "headless run cancelled")
                } else {
                    AgentError::new(format!("headless run ended with status {status:?}"))
                }
            }));
        }
        Ok(larkline_contract::ports::agent::HeadlessAgentOutcome {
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
