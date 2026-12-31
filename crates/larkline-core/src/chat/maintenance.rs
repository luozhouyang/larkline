use super::*;

impl CoreRuntime {
    pub fn event_retention_policy(&self) -> crate::durable::retention::EventRetentionPolicy {
        crate::durable::retention::EventRetentionPolicy::from_profile(&self.live_profile())
    }

    pub fn retention_status(&self) -> crate::durable::retention::RetentionStatus {
        lock(&self.retention_status).clone()
    }

    /// Prune non-critical durable events older than the configured window.
    pub async fn prune_expired_events(
        &self,
    ) -> Result<
        crate::durable::retention::RetentionReport,
        larkline_contract::ports::repositories::RepositoryError,
    > {
        let policy = self.event_retention_policy();
        let result = crate::durable::retention::prune_expired_events(
            self.durable.events.as_ref(),
            policy,
            chrono::Utc::now(),
        )
        .await;
        let mut status = lock(&self.retention_status);
        status.last_run_at = Some(chrono::Utc::now());
        match &result {
            Ok(report) => {
                status.last_pruned_events = Some(report.pruned_events);
                status.last_error = None;
                self.metrics.retention_pruned(report.pruned_events);
            }
            Err(error) => {
                status.last_error = Some(error.to_string());
            }
        }
        result
    }

    pub fn durable_cleanup_policy(&self) -> crate::durable::retention::DurableCleanupPolicy {
        crate::durable::retention::DurableCleanupPolicy::from_profile(&self.live_profile())
    }

    /// Run one configured durable session/outbox/inbound cleanup pass.
    /// Returns `Ok(None)` when cleanup is disabled, no maintenance port is
    /// configured, or the projected batch exceeds the configured safety limit.
    /// Automatic runtime passes retain audit rows unless the caller explicitly
    /// requests `delete_audit`.
    pub async fn cleanup_durable(
        &self,
        delete_audit: bool,
        dry_run: bool,
    ) -> Result<
        Option<larkline_contract::ports::durable::CleanupReport>,
        larkline_contract::ports::repositories::RepositoryError,
    > {
        use crate::durable::retention::CleanupSkipReason;

        let policy = self.durable_cleanup_policy();
        if !policy.is_enabled() {
            if !dry_run {
                lock(&self.retention_status).last_cleanup_skip = Some(CleanupSkipReason::Disabled);
            }
            return Ok(None);
        }
        let Some(maintenance) = self.durable.maintenance() else {
            if !dry_run {
                lock(&self.retention_status).last_cleanup_skip =
                    Some(CleanupSkipReason::NoMaintenancePort);
            }
            return Ok(None);
        };
        let started = std::time::Instant::now();
        let lease_owner = format!("runtime-{}-{}", std::process::id(), uuid::Uuid::new_v4());
        if !dry_run
            && !maintenance
                .acquire_maintenance_lease(&lease_owner, 300)
                .await?
        {
            lock(&self.retention_status).last_cleanup_skip = Some(CleanupSkipReason::LeaseHeld);
            self.metrics.cleanup_skipped_lease();
            return Ok(None);
        }
        let (session_cutoff, outbox_cutoff, inbound_cutoff, operations_cutoff) =
            policy.cutoffs(chrono::Utc::now());
        if !dry_run && policy.max_batch > 0 {
            let preview = match maintenance
                .cleanup_before(
                    session_cutoff,
                    outbox_cutoff,
                    inbound_cutoff,
                    operations_cutoff,
                    delete_audit,
                    true,
                )
                .await
            {
                Ok(preview) => preview,
                Err(error) => {
                    let _ = maintenance.release_maintenance_lease(&lease_owner).await;
                    return Err(error);
                }
            };
            let projected = cleanup_report_total(&preview);
            if projected > policy.max_batch {
                {
                    let mut status = lock(&self.retention_status);
                    status.last_cleanup_skip = Some(CleanupSkipReason::BatchLimitExceeded {
                        projected,
                        max: policy.max_batch,
                    });
                    status.last_cleanup_error = None;
                }
                self.metrics.cleanup_skipped_large_batch();
                let _ = maintenance.release_maintenance_lease(&lease_owner).await;
                let duration_ms = started.elapsed().as_millis().min(u64::MAX as u128) as u64;
                let _ = maintenance
                    .record_maintenance_task(
                        "cleanup",
                        true,
                        &format!("skipped: projected {projected} rows exceeds max batch"),
                        Some(duration_ms),
                    )
                    .await;
                return Ok(None);
            }
        }
        if !dry_run {
            let _ = maintenance.renew_maintenance_lease(&lease_owner, 300).await;
        }
        let result = maintenance
            .cleanup_before(
                session_cutoff,
                outbox_cutoff,
                inbound_cutoff,
                operations_cutoff,
                delete_audit,
                dry_run,
            )
            .await;
        if !dry_run {
            let _ = maintenance.release_maintenance_lease(&lease_owner).await;
            let summary = match &result {
                Ok(report) => format!(
                    "deleted={} sessions={} turns={} events={} messages={} outbox={} ops={}",
                    cleanup_report_total(report),
                    report.sessions,
                    report.turns,
                    report.events,
                    report.messages,
                    report.outbox,
                    report.outbox_operations + report.interaction_operations
                ),
                Err(error) => format!("failed: {error}"),
            };
            let duration_ms = started.elapsed().as_millis().min(u64::MAX as u128) as u64;
            let _ = maintenance
                .record_maintenance_task("cleanup", result.is_ok(), &summary, Some(duration_ms))
                .await;
            let mut status = lock(&self.retention_status);
            match &result {
                Ok(report) => {
                    status.last_cleanup_at = Some(chrono::Utc::now());
                    status.last_cleanup = Some(*report);
                    status.last_cleanup_error = None;
                    status.last_cleanup_skip = None;
                    self.metrics.cleanup_completed(cleanup_report_total(report));
                }
                Err(error) => {
                    status.last_cleanup_error = Some(error.to_string());
                    status.last_cleanup_skip = None;
                    self.metrics.cleanup_failed();
                }
            }
        }
        result.map(Some)
    }

    /// Run one non-blocking WAL checkpoint through the maintenance port.
    pub async fn checkpoint_wal_passive(
        &self,
    ) -> Result<Option<()>, larkline_contract::ports::repositories::RepositoryError> {
        let Some(maintenance) = self.durable.maintenance() else {
            return Ok(None);
        };
        let started = std::time::Instant::now();
        let result = maintenance.checkpoint_wal_passive().await;
        let duration_ms = started.elapsed().as_millis().min(u64::MAX as u128) as u64;
        let summary = match &result {
            Ok(()) => "passive checkpoint ok".to_string(),
            Err(error) => format!("failed: {error}"),
        };
        match &result {
            Ok(()) => self.metrics.wal_checkpoint_success(),
            Err(_) => self.metrics.wal_checkpoint_failure(),
        }
        let _ = maintenance
            .record_maintenance_task("checkpoint", result.is_ok(), &summary, Some(duration_ms))
            .await;
        result.map(Some)
    }

    /// Verify durable storage integrity through the maintenance port.
    pub async fn verify_durable_integrity(
        &self,
    ) -> Result<
        Option<larkline_contract::ports::durable::IntegrityReport>,
        larkline_contract::ports::repositories::RepositoryError,
    > {
        let Some(maintenance) = self.durable.maintenance() else {
            return Ok(None);
        };
        maintenance.verify_integrity().await.map(Some)
    }

    /// Record startup recovery outcome in process metrics.
    pub fn record_recovery(&self, report: &larkline_contract::model::durable::RecoveryReport) {
        self.metrics.recovery_outcome(
            report.recovered_turns,
            report.terminal_event_turns,
            report.reconstructed_turns,
            report.unknown_turns,
        );
    }

    /// Run event retention plus configured startup durable cleanup.
    pub async fn run_startup_maintenance_once(
        &self,
    ) -> (
        Result<
            crate::durable::retention::RetentionReport,
            larkline_contract::ports::repositories::RepositoryError,
        >,
        Result<
            Option<larkline_contract::ports::durable::CleanupReport>,
            larkline_contract::ports::repositories::RepositoryError,
        >,
    ) {
        let events = self.prune_expired_events().await;
        let cleanup = if self.durable_cleanup_policy().on_startup {
            self.cleanup_durable(false, false).await
        } else {
            if self.durable_cleanup_policy().is_enabled() {
                lock(&self.retention_status).last_cleanup_skip =
                    Some(crate::durable::retention::CleanupSkipReason::StartupDisabled);
            }
            Ok(None)
        };
        let _ = self.checkpoint_wal_passive().await;
        (events, cleanup)
    }

    /// Run event retention and durable cleanup together for one maintenance tick.
    pub async fn run_maintenance_once(
        &self,
    ) -> (
        Result<
            crate::durable::retention::RetentionReport,
            larkline_contract::ports::repositories::RepositoryError,
        >,
        Result<
            Option<larkline_contract::ports::durable::CleanupReport>,
            larkline_contract::ports::repositories::RepositoryError,
        >,
    ) {
        let events = self.prune_expired_events().await;
        let cleanup = self.cleanup_durable(false, false).await;
        let _ = self.checkpoint_wal_passive().await;
        (events, cleanup)
    }

    /// Durable runtime counters for in-chat `/doctor`.
    pub async fn durable_diagnostics(
        &self,
    ) -> Result<
        crate::durable::DurableDiagnostics,
        larkline_contract::ports::repositories::RepositoryError,
    > {
        self.durable.diagnostics().await
    }

    /// Run one explicit, bounded, durable-free echo turn for `/doctor echo`.
    pub async fn probe_agent_echo(
        &self,
        kind: ProviderId,
        cwd: &std::path::Path,
        profile: &ProfileConfig,
    ) -> Result<String, larkline_kernel::domain::AgentError> {
        use larkline_contract::ports::agent_driver::{
            AgentEventSink, DriverContext, SendMessageRequest, StartSessionRequest,
        };
        use larkline_kernel::domain::agent_event::{AgentEvent, AgentEventEnvelope};
        use larkline_kernel::domain::interaction::{PermissionDecision, QuestionResponse};
        type AgentError = larkline_kernel::domain::AgentError;

        struct ProbeSink {
            tx: tokio::sync::mpsc::UnboundedSender<AgentEventEnvelope>,
        }
        #[async_trait]
        impl AgentEventSink for ProbeSink {
            async fn publish(&self, event: AgentEventEnvelope) -> Result<(), AgentError> {
                self.tx
                    .send(event)
                    .map_err(|_| AgentError::new("doctor echo event channel closed"))
            }
        }
        let driver = self.agent_registry.driver(kind, Some(cwd)).await?;
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<AgentEventEnvelope>();
        let sink: Arc<dyn AgentEventSink> = Arc::new(ProbeSink { tx });
        let suffix = uuid::Uuid::new_v4();
        let session_id = larkline_kernel::domain::SessionId::new(format!("doctor-echo:{suffix}"));
        let agent_session_id = larkline_kernel::domain::AgentSessionRecordId::new(format!(
            "doctor-echo-agent:{suffix}"
        ));
        let context = DriverContext {
            profile_id: larkline_kernel::domain::ProfileId::new(self.profile_name.clone()),
            conversation_id: larkline_kernel::domain::ConversationScopeId::new(format!(
                "doctor:echo:{suffix}"
            )),
            session_id,
            workspace_id: larkline_kernel::domain::WorkspaceId::new(cwd.display().to_string()),
            cwd: cwd.to_path_buf(),
            display_locale: profile.display_locale(),
        };
        let session = driver
            .start_session(StartSessionRequest {
                context,
                agent_session_id,
                cwd: cwd.to_path_buf(),
                model: None,
                effort: None,
                permissions: larkline_kernel::domain::RunPermissions::from_profile(profile),
                event_sink: Arc::clone(&sink),
            })
            .await?;
        drop(sink);
        let turn_id = larkline_kernel::domain::TurnId::new(format!("doctor-echo-turn:{suffix}"));
        let probe = async {
            driver
                .send_message(
                    &session,
                    SendMessageRequest {
                        turn_id,
                        message_id: None,
                        idempotency_key: format!("doctor-echo:{suffix}"),
                        content: vec![larkline_kernel::domain::agent_event::ContentBlock::text(
                            "Reply with OK.",
                        )],
                    },
                )
                .await?;
            let mut answer = String::new();
            loop {
                let Some(envelope) = rx.recv().await else {
                    return Err(AgentError::new(
                        "doctor echo event stream closed before terminal state",
                    ));
                };
                if envelope.agent_session_id != session.agent_session_id {
                    continue;
                }
                match &envelope.event {
                    AgentEvent::TextDelta { text, .. } => answer.push_str(text),
                    AgentEvent::PermissionRequested { request } => {
                        driver
                            .respond_permission_request(
                                &session,
                                request,
                                PermissionDecision::DenyOnce,
                            )
                            .await?;
                    }
                    AgentEvent::QuestionRequested { request } => {
                        driver
                            .respond_question(
                                &session,
                                QuestionResponse {
                                    id: request.id.clone(),
                                    answers: Vec::new(),
                                },
                            )
                            .await?;
                    }
                    AgentEvent::TurnCompleted => return Ok(answer),
                    AgentEvent::TurnFailed { error } => return Err(error.clone()),
                    AgentEvent::TurnCancelled => {
                        return Err(AgentError::with_kind(
                            larkline_kernel::domain::AgentErrorKind::Cancelled,
                            "doctor echo turn cancelled",
                        ));
                    }
                    _ => {}
                }
            }
        }
        .await;
        let _ = driver.end_session(&session).await;
        probe
    }
}

fn cleanup_report_total(report: &larkline_contract::ports::durable::CleanupReport) -> usize {
    report.sessions
        + report.top_level_sessions
        + report.turns
        + report.events
        + report.messages
        + report.interactions
        + report.inbound_messages
        + report.outbox
        + report.outbox_operations
        + report.turn_origins
        + report.turn_reconciliations
        + report.turn_final_replies
        + report.orphan_rows_removed
}
