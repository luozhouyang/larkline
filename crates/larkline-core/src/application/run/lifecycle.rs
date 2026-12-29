use super::*;

/// Dependencies injected by the CLI composition root into the core runtime.
pub struct CoreRuntimeDeps {
    pub transport: Arc<dyn PlatformPort>,
    pub cards: Arc<dyn larkline_contract::ports::cards::CardRenderer>,
    pub reaction_transport: Arc<dyn ReactionPort>,
    pub cot_transport: Arc<dyn CotTransportPort>,
    pub profile: ProfileConfig,
    pub profile_repo: Arc<dyn ProfileRepository>,
    pub profile_name: String,
    pub default_workspace_dir: PathBuf,
    pub agent_binary: PathBuf,
    pub bot_open_id: Option<String>,
    pub bot_name: Option<String>,
    pub tokens: Arc<dyn CallbackTokenPort>,
    pub callback_auth: Option<Arc<dyn CallbackAuthPort>>,
    pub run_limit: Arc<RunLimiter>,
    pub owner: OwnerGate,
    pub sessions: Arc<dyn SessionRepository>,
    pub workspaces: Arc<dyn WorkspaceRepository>,
    pub projects: Arc<dyn ProjectRepository>,
    pub scope_settings: Arc<dyn ScopeSettingsRepository>,
    pub agent_registry: Arc<dyn AgentRuntime>,
    pub worktrees: Arc<dyn larkline_contract::ports::workspace::WorktreeManager>,
    pub chat_provisioner: Arc<dyn larkline_contract::ports::chat::ChatProvisioner>,
    pub media: Arc<dyn MediaResolverPort>,
    pub pending_store: Arc<dyn PendingRepository<InboundMessage>>,
    /// SQLite-backed durable runtime repositories.
    pub durable: DurableRuntime,
    /// Transport used by the at-least-once outbox dispatcher.
    pub outbox_transport: Arc<dyn OutboxTransport>,
    /// Persisted chat-created task groups and subagent states.
    pub chat_tasks: Arc<dyn larkline_contract::ports::task::ChatTaskRepository>,
}

impl CoreRuntime {
    pub fn new(deps: CoreRuntimeDeps) -> Self {
        let mut permissions = PermissionManager::new(deps.durable.interactions.clone());
        if let Some(transactions) = deps.durable.transactions() {
            permissions = permissions.with_transactions(transactions);
        }
        let permissions = Arc::new(
            permissions.with_default_timeout_secs(DEFAULT_APPROVAL_TIMEOUT.as_secs() as i64),
        );
        let metrics = Arc::new(crate::application::metrics::RuntimeMetrics::default());
        let outbox_dispatcher = Arc::new(
            OutboxDispatcher::with_system_clock(
                deps.durable.outbox.clone(),
                deps.outbox_transport,
                crate::application::outbox::OutboxDispatcherConfig::default(),
            )
            .with_metrics(Arc::clone(&metrics)),
        );
        let loaded_pending = deps
            .pending_store
            .load(chrono::Utc::now().timestamp_millis());
        let mut pending =
            PendingQueue::with_limits(DEBOUNCE, QueueLimits::per_scope(MAX_PENDING_PER_SCOPE));
        let mut restored_pending = 0usize;
        let mut restored_denied = 0usize;
        for (scope, messages) in loaded_pending.scopes {
            let kept: Vec<InboundMessage> = messages
                .into_iter()
                .filter(|message| {
                    if policy::allowed(&deps.profile, message, deps.bot_open_id.as_deref()) {
                        true
                    } else {
                        restored_denied += 1;
                        false
                    }
                })
                .collect();
            restored_pending += kept.len();
            pending.restore(&scope, kept, Instant::now());
        }
        if restored_pending > 0
            || restored_denied > 0
            || loaded_pending.stats.corrupt
            || loaded_pending.stats.expired > 0
            || loaded_pending.stats.invalid > 0
        {
            tracing::info!(
                restored = restored_pending,
                denied = restored_denied,
                expired = loaded_pending.stats.expired,
                invalid = loaded_pending.stats.invalid,
                corrupt = loaded_pending.stats.corrupt,
                "pending queue restored"
            );
        }
        let task_executor = Arc::new(crate::application::task::DriverTaskExecutor::new(
            Arc::clone(&deps.agent_registry),
            Arc::clone(&deps.worktrees),
            larkline_kernel::domain::ids::ProfileId::new(&deps.profile_name),
        ));
        let live_profile = deps.profile.clone();
        let profile_name = deps.profile_name.clone();
        let persisted_task_groups = deps
            .chat_tasks
            .load_groups()
            .unwrap_or_else(|error| {
                tracing::warn!(%error, "cannot load persisted chat task groups");
                Vec::new()
            })
            .into_iter()
            .filter(|group| {
                group
                    .profile_name
                    .as_deref()
                    .is_none_or(|owner| owner == profile_name)
            })
            .map(|group| (group.id.clone(), group))
            .collect::<HashMap<_, _>>();
        tracing::info!(
            cap = deps.run_limit.cap(),
            "global agent run concurrency cap"
        );
        Self {
            transport: deps.transport,
            cards: deps.cards,
            reaction_transport: deps.reaction_transport,
            profile: deps.profile,
            agent_binary: deps.agent_binary,
            bot_open_id: deps.bot_open_id,
            bot_name: deps.bot_name,
            profile_repo: deps.profile_repo,
            profile_name: deps.profile_name,
            default_workspace_dir: deps.default_workspace_dir,
            tokens: deps.tokens,
            permissions,
            outbox_dispatcher,
            callback_auth: deps.callback_auth,
            live_profile: StdMutex::new(live_profile),
            run_limit: deps.run_limit,
            owner: deps.owner,
            sessions: deps.sessions,
            workspaces: deps.workspaces,
            projects: deps.projects,
            scope_settings: deps.scope_settings,
            agent_registry: deps.agent_registry,
            task_executor,
            task_groups: StdMutex::new(persisted_task_groups),
            chat_tasks: deps.chat_tasks,
            tool_runs: Arc::new(StdMutex::new(std::collections::HashMap::new())),
            chat_provisioner: deps.chat_provisioner,
            new_session_wizards: Arc::new(
                crate::application::new_session::NewSessionBroker::default(),
            ),
            media: deps.media,
            active: StdMutex::new(HashMap::new()),
            pending: StdMutex::new(pending),
            pending_wakeup: Notify::new(),
            pending_driver_started: AtomicBool::new(false),
            next_run_id: AtomicU64::new(1),
            run_generations: StdMutex::new(HashMap::new()),
            cot_transport: deps.cot_transport,
            idle_timeout_unit: Duration::from_secs(60),
            card_safe_age: CARD_SAFE_AGE,
            pending_store: deps.pending_store,
            durable: deps.durable,
            metrics,
            workspace_leases: crate::application::workspace_policy::WorkspaceLeaseManager::default(
            ),
            restored_pending: AtomicUsize::new(restored_pending),
            approval_timeout: DEFAULT_APPROVAL_TIMEOUT,
            scope_stop_hook: StdMutex::new(None),
            connection_control: StdMutex::new(None),
            retention_status: StdMutex::new(
                crate::application::retention::RetentionStatus::default(),
            ),
            scope_usage: StdMutex::new(HashMap::new()),
            plan_modes: StdMutex::new(HashSet::new()),
            init_drafts: StdMutex::new(HashMap::new()),
        }
    }

    /// Remember the last provider-reported usage for a chat scope.
    pub(crate) fn record_scope_usage(
        &self,
        scope: &str,
        usage: &larkline_kernel::domain::UsageInfo,
    ) {
        if usage.input_tokens.is_none()
            && usage.output_tokens.is_none()
            && usage.cached_input_tokens.is_none()
            && usage.reasoning_output_tokens.is_none()
            && usage.cost_usd.is_none()
        {
            return;
        }
        self.scope_usage
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(scope.to_string(), usage.clone());
    }

    /// Latest usage snapshot for `/usage` and `/context`.
    pub(crate) fn scope_usage(&self, scope: &str) -> Option<larkline_kernel::domain::UsageInfo> {
        self.scope_usage
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(scope)
            .cloned()
    }

    /// Whether the scope's runs are currently read-only planning runs.
    pub(crate) fn plan_mode_enabled(&self, scope: &str) -> bool {
        self.plan_modes
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .contains(scope)
    }

    /// Set or clear read-only planning mode for a scope.
    pub(crate) fn set_plan_mode(&self, scope: &str, enabled: bool) -> bool {
        let mut modes = self
            .plan_modes
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if enabled {
            modes.insert(scope.to_string())
        } else {
            modes.remove(scope)
        }
    }

    /// Override how long one configured idle-timeout minute runs (tests).
    #[doc(hidden)]
    pub fn with_idle_timeout_unit(mut self, unit: Duration) -> Self {
        self.idle_timeout_unit = unit;
        self
    }

    /// Override when a progress card rolls over to a fresh message (tests).
    #[doc(hidden)]
    pub fn with_card_safe_age(mut self, safe_age: Duration) -> Self {
        self.card_safe_age = safe_age;
        self
    }

    /// Override how long an agent approval card waits before denying (tests).
    #[doc(hidden)]
    pub fn with_approval_timeout(mut self, timeout: Duration) -> Self {
        self.approval_timeout = timeout;
        let mut permissions = PermissionManager::new(self.durable.interactions.clone());
        if let Some(transactions) = self.durable.transactions() {
            permissions = permissions.with_transactions(transactions);
        }
        self.permissions =
            Arc::new(permissions.with_default_timeout_secs(timeout.as_secs().max(1) as i64));
        self
    }

    /// Install the adapter callback for explicit `/stop <scope>` handling.
    pub fn set_scope_stop_hook(&self, hook: Arc<dyn ScopeStopHook>) {
        *lock(&self.scope_stop_hook) = Some(hook);
    }

    /// Install the host connection-control implementation for `/doctor` and
    /// `/reconnect`.
    pub fn set_connection_control(
        &self,
        control: Arc<dyn larkline_contract::ports::connection::ConnectionControl>,
    ) {
        *lock(&self.connection_control) = Some(control);
    }

    pub fn connection_status(
        &self,
    ) -> Option<larkline_contract::model::keepalive::ConnectionStatus> {
        lock(&self.connection_control)
            .as_ref()
            .and_then(|control| control.connection_status())
    }

    pub fn request_reconnect(&self) -> bool {
        let control = lock(&self.connection_control).clone();
        if let Some(control) = control {
            control.request_reconnect();
            true
        } else {
            false
        }
    }

    pub(super) fn interrupt_external_scope(&self, scope: &str) -> bool {
        let hook = lock(&self.scope_stop_hook).clone();
        hook.is_some_and(|hook| hook.interrupt_scope(scope))
    }

    /// Whether an inbound message passes the live access policy.
    pub fn message_allowed(&self, message: &InboundMessage) -> bool {
        policy::allowed(&self.live_profile(), message, self.bot_open_id.as_deref())
    }

    pub(crate) fn callback_tokens(&self) -> &dyn CallbackTokenPort {
        self.tokens.as_ref()
    }

    pub fn workspace_store(&self) -> Arc<dyn WorkspaceRepository> {
        Arc::clone(&self.workspaces)
    }

    pub fn projects_store(&self) -> Arc<dyn ProjectRepository> {
        Arc::clone(&self.projects)
    }

    pub fn scope_settings_store(&self) -> Arc<dyn ScopeSettingsRepository> {
        Arc::clone(&self.scope_settings)
    }

    pub fn agent_registry(&self) -> Arc<dyn AgentRuntime> {
        Arc::clone(&self.agent_registry)
    }

    pub fn chat_provisioner(&self) -> Arc<dyn larkline_contract::ports::chat::ChatProvisioner> {
        Arc::clone(&self.chat_provisioner)
    }

    pub fn new_session_broker(&self) -> Arc<crate::application::new_session::NewSessionBroker> {
        Arc::clone(&self.new_session_wizards)
    }

    pub fn sessions_path(&self) -> Option<&std::path::Path> {
        self.sessions.path()
    }

    /// Close every instantiated agent adapter. Called by the CLI on shutdown
    /// after the meeting manager has stopped.
    pub async fn shutdown_agents(&self) {
        let _ = self.permissions.cancel_all("bridge shutdown").await;
        self.agent_registry.close_all().await;
    }

    pub fn event_retention_policy(&self) -> crate::application::retention::EventRetentionPolicy {
        crate::application::retention::EventRetentionPolicy::from_profile(&self.live_profile())
    }

    pub fn retention_status(&self) -> crate::application::retention::RetentionStatus {
        lock(&self.retention_status).clone()
    }

    /// Prune non-critical durable events older than the configured window.
    pub async fn prune_expired_events(
        &self,
    ) -> Result<
        crate::application::retention::RetentionReport,
        larkline_contract::ports::repositories::RepositoryError,
    > {
        let policy = self.event_retention_policy();
        let result = crate::application::retention::prune_expired_events(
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

    pub fn durable_cleanup_policy(&self) -> crate::application::retention::DurableCleanupPolicy {
        crate::application::retention::DurableCleanupPolicy::from_profile(&self.live_profile())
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
        use crate::application::retention::CleanupSkipReason;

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
        let lease_owner = format!("runtime-{}", std::process::id());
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
            crate::application::retention::RetentionReport,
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
                    Some(crate::application::retention::CleanupSkipReason::StartupDisabled);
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
            crate::application::retention::RetentionReport,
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
        crate::application::durable_runtime::DurableDiagnostics,
        larkline_contract::ports::repositories::RepositoryError,
    > {
        self.durable.diagnostics().await
    }

    /// Run one explicit, bounded, durable-free echo turn for `/doctor echo`.
    pub async fn probe_agent_echo(
        &self,
        kind: AgentKind,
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

    /// Scopes with a live run, sorted. Used by `/ps` and `/status`.
    pub(crate) fn active_scope_list(&self) -> Vec<String> {
        let mut scopes: Vec<String> = lock(&self.active)
            .iter()
            .filter(|(_, run)| !run.abort.is_finished())
            .map(|(scope, _)| scope.clone())
            .collect();
        scopes.sort();
        scopes
    }

    /// Scopes with a queued (not yet running) batch, sorted, with counts.
    pub(crate) fn queued_scope_list(&self) -> Vec<(String, usize)> {
        lock(&self.pending).queued_scopes()
    }

    /// Interrupt the run registered under `scope`, without touching its pending
    /// queue. `/resume` uses this: the next message should start in the
    /// resumed session, but messages already queued in this scope stay.
    ///
    /// Cooperative for IM runs (they finalize the current card); comment and
    /// meeting runs keep their immediate abort.
    pub(crate) fn interrupt_scope(self: &Arc<Self>, scope: &str) -> bool {
        self.request_stop(scope).0
    }

    /// Last-known runtime-owner cache state, without triggering a lookup.
    pub(crate) async fn owner_state(&self) -> crate::application::owner::OwnerSnapshot {
        self.owner.snapshot().await
    }

    /// Shared global run limiter. Comment and meeting runs use this to take a
    /// slot with [`RunLimiter::acquire_within`].
    pub fn run_limiter(&self) -> &Arc<RunLimiter> {
        &self.run_limit
    }

    /// Current profile snapshot: the startup profile, replaced by
    /// [`CoreRuntime::save_preference`] after `/config set` writes `config.json`.
    pub fn profile_name(&self) -> &str {
        &self.profile_name
    }

    pub fn live_profile(&self) -> ProfileConfig {
        lock(&self.live_profile).clone()
    }

    /// Display language configured as the profile default.
    pub fn profile_display_locale(&self) -> larkline_i18n::DisplayLocale {
        self.live_profile().display_locale()
    }

    /// Effective display language for one scope: the scope override wins over
    /// the profile default, which in turn defaults to Chinese.
    pub async fn display_locale_for_scope(&self, scope: &str) -> larkline_i18n::DisplayLocale {
        match self.scope_settings_store().get(scope).await {
            Ok(Some(settings)) => settings
                .display_locale
                .unwrap_or_else(|| self.profile_display_locale()),
            Ok(None) => self.profile_display_locale(),
            Err(error) => {
                tracing::warn!(%error, scope, "cannot load display locale; using profile default");
                self.profile_display_locale()
            }
        }
    }

    /// Where the effective display language for `scope` came from.
    pub async fn display_locale_source(
        &self,
        scope: &str,
    ) -> (
        larkline_i18n::DisplayLocale,
        larkline_i18n::DisplayLocale,
        &'static str,
    ) {
        let profile_default = self.profile_display_locale();
        match self.scope_settings_store().get(scope).await {
            Ok(Some(settings)) => {
                if let Some(locale) = settings.display_locale {
                    (locale, profile_default, "scope")
                } else {
                    (profile_default, profile_default, "profile")
                }
            }
            Ok(None) => (profile_default, profile_default, "profile"),
            Err(_) => (profile_default, profile_default, "profile"),
        }
    }

    /// Idle watchdog for a run scope, in minutes.
    ///
    /// The per-scope `/timeout` override (persisted in `sessions.json`) wins
    /// over the live profile's `preferences.runIdleTimeoutMinutes`. `0` from
    /// either source disables the watchdog. Resolved once per run, so a
    /// `/timeout` issued while a run is live applies from the next run —
    /// exactly like the TypeScript bridge, which computes `idleTimeoutMs` when
    /// the run starts.
    pub async fn run_idle_timeout_minutes(&self, scope: &str) -> Option<u64> {
        let scope_override = self
            .sessions
            .idle_timeout_minutes(scope)
            .await
            .ok()
            .flatten();
        let preference = self
            .live_profile()
            .preferences
            .as_ref()
            .and_then(|preferences| preferences.run_idle_timeout_minutes);
        resolve_idle_timeout_minutes(scope_override, preference)
    }

    /// Resolve the runtime owner id for the profile's app, with the 30-minute
    /// cache from [`crate::application::owner`].
    ///
    /// Returns `None` when the profile has no app id or the lookup fails; the
    /// caller must treat that as "no owner exemption" (fail closed).
    pub(super) async fn runtime_owner_id(&self, profile: &ProfileConfig) -> Option<String> {
        let app_id = profile
            .app()
            .map(|app| app.id.trim())
            .filter(|id| !id.is_empty());
        let Some(app_id) = app_id else {
            tracing::warn!(
                "admin command denied: profile has no app id for runtime-owner resolution"
            );
            return None;
        };
        self.owner.owner_id(app_id).await
    }

    /// Shared admin gate for `/config set` and `/meeting`.
    ///
    /// Order matters: the configured lists are checked first (no network), and
    /// the runtime owner is only consulted when they deny. An unknown/failed
    /// owner resolution leaves non-admins denied — the fail-closed behaviour
    /// the old static gate had.
    pub async fn can_run_admin_command(&self, sender_id: &str) -> bool {
        let profile = self.live_profile();
        if crate::application::owner::can_run_admin_command(&profile, None, sender_id) {
            return true;
        }
        let owner_id = self.runtime_owner_id(&profile).await;
        if crate::application::owner::can_run_admin_command(
            &profile,
            owner_id.as_deref(),
            sender_id,
        ) {
            tracing::info!(
                sender = sender_id,
                owner = owner_id.as_deref().unwrap_or("-"),
                "admin command allowed for runtime owner"
            );
            return true;
        }
        tracing::info!(sender = sender_id, "admin-deny");
        false
    }

    /// Persist one `/config set` preference to the root config file and reload
    /// the in-memory profile from it.
    ///
    /// The write goes through the shared config lock + atomic replace, so a
    /// concurrently running TypeScript bridge (or another `larkline` process)
    /// cannot interleave with it.
    pub(super) fn save_preference(&self, edit: PreferenceEdit) -> Result<(), String> {
        let profile_name = self.profile_repo.profile_name();
        self.profile_repo
            .with_config_lock(&mut |root| {
                let profile = root.profiles.get_mut(&profile_name).ok_or_else(|| {
                    larkline_contract::ports::repositories::RepositoryError::new(format!(
                        "unknown profile: {profile_name}"
                    ))
                })?;
                let preferences = profile.preferences.get_or_insert_with(Preferences::default);
                match edit {
                    PreferenceEdit::MessageReply(mode) => {
                        preferences.message_reply = Some(mode);
                        // Without this flag `ProfileConfig::message_reply` keeps
                        // coercing `text` back to `markdown` (pre-0.1.27 compat).
                        preferences.message_reply_migrated = Some(true);
                    }
                    PreferenceEdit::ShowToolCalls(show) => preferences.show_tool_calls = Some(show),
                    PreferenceEdit::MaxConcurrentRuns(cap) => {
                        preferences.max_concurrent_runs = Some(cap);
                    }
                    PreferenceEdit::DisplayLocale(locale) => {
                        preferences.display_locale = Some(locale);
                    }
                }
                Ok(())
            })
            .map_err(|err| err.to_string())?;
        self.reload_profile()
    }

    /// Re-read this bridge's profile from the root config into the live
    /// snapshot. Leaves the old snapshot untouched on any failure.
    ///
    /// The live profile and the global run cap move together, so a
    /// `/config set maxConcurrentRuns` update is visible to the next
    /// queue-driver pass; the driver is woken when the cap changes.
    pub(crate) fn reload_profile(&self) -> Result<(), String> {
        let profile_name = self.profile_repo.profile_name();
        let profile = self
            .profile_repo
            .load_profile(&profile_name)
            .map_err(|err| err.to_string())?
            .ok_or_else(|| match self.profile_repo.config_path() {
                Some(path) => format!("{} 中没有 profile {profile_name}", path.display()),
                None => format!("配置中没有 profile {profile_name}"),
            })?;
        let cap = profile.max_concurrent_runs();
        *lock(&self.live_profile) = profile;
        if self.run_limit.set_cap(cap) {
            tracing::info!(cap, "global agent run concurrency cap updated");
            // Wake the driver: a raised cap may make an already-due batch
            // startable, and a lowered cap must re-check before the next run.
            self.pending_wakeup.notify_one();
        }
        Ok(())
    }

    /// Resume the persisted session bound to `agent` and `cwd` for host adapters.
    pub async fn resume_scope_session_for_host(
        &self,
        scope: &str,
        agent: AgentKind,
        cwd: &str,
    ) -> Option<String> {
        self.sessions
            .resume_for_agent(scope, agent, cwd)
            .await
            .ok()
            .flatten()
    }

    /// Persist a session key for host adapters.
    pub async fn save_scope_session_for_host(
        &self,
        scope: &str,
        agent: AgentKind,
        session_key: &str,
        cwd: &str,
    ) {
        if let Err(err) = self
            .sessions
            .set_agent(scope, agent, session_key, cwd)
            .await
        {
            tracing::warn!(error = %err, "cannot persist session");
        }
    }

    /// Send a host-owned text reply, optionally threading through an IM scope.
    pub async fn send_text_reply_with_target(
        &self,
        to: &str,
        scope: Option<&str>,
        parent_message_id: Option<&str>,
        text: &str,
    ) {
        if let (Some(scope), true) = (scope, to.starts_with("oc_")) {
            match reply::send_text(&*self.transport, scope, to, parent_message_id, text).await {
                Ok(_) => tracing::info!(
                    to = %to,
                    chars = text.chars().count(),
                    "host reply sent over IM"
                ),
                Err(err) => tracing::warn!(
                    to = %to,
                    error = %err,
                    "cannot send host reply over IM"
                ),
            }
            return;
        }
        let result = if to.starts_with("ou_") {
            self.transport.send_dm_text(to, text.to_string()).await
        } else {
            self.transport.send_text(to, text.to_string()).await
        };
        if let Err(err) = result {
            tracing::warn!(to = %to, error = %err, "cannot send host text over IM");
        }
    }

    /// Handle an inbound message after the CLI composition root has claimed
    /// cross-context commands (such as `/meeting`) that it routes elsewhere.
    pub async fn handle_message(self: &Arc<Self>, message: InboundMessage) {
        if !self.message_allowed(&message) {
            return;
        }
        if message.text.trim().is_empty() {
            return;
        }
        let text = policy::strip_bot_mentions(&message.text, &message, self.bot_open_id.as_deref());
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

        if let Some(outcome) = self.handle_command(&message, &text).await {
            let locale = self.display_locale_for_scope(&scope).await;
            let localized_reply = larkline_i18n::localize_text(locale, &outcome.reply);
            // Boundary/location commands bypass the debounce queue and drop
            // anything waiting for this scope (TS: `pending.cancel(scope)`).
            // Non-interrupting `/session show|model|effort` keep queued
            // messages because they neither interrupt the run nor reset its
            // context.
            let command = text.split_whitespace().next().unwrap_or_default();
            let args = text.get(command.len()..).unwrap_or_default().trim();
            if crate::application::commands::preserves_pending(command, args) {
                tracing::debug!(
                    command,
                    scope = %scope,
                    "keeping pending queue for non-interrupting command"
                );
            } else {
                self.discard_pending(&scope);
            }
            // A command that already sent its own output (the no-argument
            // `/new` wizard card, or a direct `/new <args>` creation whose
            // success reply was sent by the provisioner) returns an empty
            // reply: do not send an empty text message in its place.
            let card = match outcome.card {
                Some(card) => Some(card),
                // `/new` has its own wizard/result cards; its direct-argument
                // validation errors stay plain text so the caller sees the
                // parser error immediately.
                None if command != "/new" && !localized_reply.trim().is_empty() => {
                    let title = larkline_i18n::localize_text(
                        locale,
                        crate::application::commands::command_card_title(command),
                    );
                    let input = larkline_contract::presentation::cards::CommandCardInput {
                        command,
                        title: &title,
                        body: &localized_reply,
                        locale,
                    };
                    Some(self.cards.command_card(&input))
                }
                None => None,
            };
            if let Some(card) = card {
                if let Err(err) = reply::send_card(
                    &*self.transport,
                    &scope,
                    &message.chat_id.0,
                    Some(message.message_id.0.as_str()),
                    &card,
                )
                .await
                {
                    tracing::warn!(error = %err, "cannot send command card");
                    if !outcome.reply.is_empty() {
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

        self.enqueue(message);
    }

    /// Queue a message for its scope and make sure the debounce driver runs.
    pub(crate) fn enqueue(self: &Arc<Self>, message: InboundMessage) {
        // Topic groups key their queue by `chatId:threadId`, so each thread
        // debounces and runs independently; everything else stays on chat id.
        let scope = scope_key(&message);
        let outcome = {
            let mut pending = lock(&self.pending);
            pending.push(&scope, message, Instant::now())
        };
        if outcome.dropped > 0 {
            tracing::warn!(
                scope = %scope,
                queued = outcome.queued,
                dropped = outcome.dropped,
                "pending queue full; dropped the oldest queued message"
            );
        }
        tracing::debug!(scope = %scope, queued = outcome.queued, "message queued");
        self.persist_pending();
        self.ensure_pending_driver();
        self.pending_wakeup.notify_one();
    }

    /// Start the queue driver when a persisted batch was restored at startup.
    ///
    /// [`CoreRuntime::new`] restores the messages eagerly (so `/ps` and `/status`
    /// see them immediately) but does not spawn a task in a constructor. The
    /// CLI calls this once the bridge is inside its runtime.
    pub fn resume_pending(self: &Arc<Self>) {
        let scopes = lock(&self.pending).queued_scopes();
        if scopes.is_empty() {
            return;
        }
        // Tell each conversation that the bridge is continuing work queued
        // before a restart. This is best effort and must never delay the run.
        if tokio::runtime::Handle::try_current().is_ok() {
            let bridge = Arc::clone(self);
            tokio::spawn(async move {
                for (scope, count) in scopes {
                    let chat_id = scope.split(':').next().unwrap_or(scope.as_str());
                    let text = format!("🔄 已恢复 {count} 条重启前排队的消息，正在继续处理。");
                    if let Err(err) =
                        reply::send_text(&*bridge.transport, &scope, chat_id, None, text).await
                    {
                        tracing::warn!(
                            error = %err,
                            scope,
                            "cannot announce the restored pending queue"
                        );
                    }
                }
            });
        }
        self.ensure_pending_driver();
        self.pending_wakeup.notify_one();
        tracing::info!(
            restored = self.restored_pending.load(Ordering::Relaxed),
            "resuming the persisted pending queue"
        );
    }

    /// Messages restored from the previous process, for diagnostics.
    pub fn restored_pending_count(&self) -> usize {
        self.restored_pending.load(Ordering::Relaxed)
    }

    /// Write the in-memory queue through to disk.
    ///
    /// Best effort: a failed write is logged and must never fail the run or
    /// the inbound message that triggered it.
    pub fn persist_pending(&self) {
        let snapshot = lock(&self.pending).snapshot();
        if let Err(err) = self
            .pending_store
            .save(&snapshot, chrono::Utc::now().timestamp_millis())
        {
            tracing::warn!(error = %err, "cannot persist the pending queue");
        }
    }

    /// Queue a message and block its scope so no run starts.
    ///
    /// Test-only fixture for `/ps`: a blocked batch is exactly the state a
    /// message reaches while another run owns the scope, and unlike a plain
    /// [`CoreRuntime::enqueue`] it cannot race the 600ms driver timer.
    #[cfg(test)]
    pub(crate) fn queue_blocked_for_test(self: &Arc<Self>, message: InboundMessage) {
        let scope = scope_key(&message);
        let mut pending = lock(&self.pending);
        pending.block(&scope);
        pending.push(&scope, message, Instant::now());
    }

    /// Start the one queue driver task on first use.
    pub(super) fn ensure_pending_driver(self: &Arc<Self>) {
        if self.pending_driver_started.swap(true, Ordering::AcqRel) {
            return;
        }
        let bridge = Arc::clone(self);
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => {
                runtime.spawn(bridge.pending_driver());
            }
            Err(_) => {
                self.pending_driver_started.store(false, Ordering::Release);
                tracing::warn!("no tokio runtime available to start the pending queue driver");
            }
        }
    }

    /// Wake for the earliest quiet window, then start every due batch that can
    /// get a global slot.
    ///
    /// When the cap is reached the driver parks on `pending_wakeup` instead of
    /// re-polling a deadline that is already in the past. The wake can come
    /// from a [`RunGuard`] releasing its slot, from `/config` changing the cap,
    /// or from a newly queued message (which is then re-checked harmlessly).
    pub async fn pending_driver(self: Arc<Self>) {
        loop {
            loop {
                match self.start_due_batch(Instant::now()) {
                    BatchStart::Started => continue,
                    BatchStart::NoDueBatch => break,
                    BatchStart::AtCapacity => {
                        // A slot release has its own signal in addition to the
                        // pending wakeup, so a run future aborted before its
                        // RunGuard exists still wakes us.
                        tokio::select! {
                            _ = self.pending_wakeup.notified() => {}
                            _ = self.run_limit.slot_released() => {}
                        }
                        break;
                    }
                }
            }

            let deadline = lock(&self.pending).next_deadline();
            match deadline {
                Some(deadline) => {
                    tokio::select! {
                        _ = tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)) => {}
                        _ = self.pending_wakeup.notified() => {}
                    }
                }
                None => self.pending_wakeup.notified().await,
            }
        }
    }

    /// Claim the next due batch *and* a global run slot, without spawning.
    ///
    /// The caller must hold the pending lock: `take_due` marks the scope
    /// blocked, and the claim has to stay atomic with `/stop` and with the
    /// registration in `active` that `start_due_batch` performs.
    ///
    /// A due batch with no free slot is **not** removed from the queue, so its
    /// messages are never dropped and the scope stays unblocked until a real
    /// run takes it.
    pub(super) fn claim_due_batch_locked(
        &self,
        pending: &mut PendingQueue<InboundMessage>,
        now: Instant,
    ) -> BatchClaim {
        let due = pending
            .next_deadline()
            .is_some_and(|deadline| deadline <= now);
        if !due {
            return BatchClaim::NoDueBatch;
        }

        let Some(permit) = self.run_limit.try_acquire() else {
            tracing::debug!(
                active = self.run_limit.active(),
                cap = self.run_limit.cap(),
                "global run cap reached; leaving due batch queued"
            );
            return BatchClaim::AtCapacity;
        };

        let Some((scope, batch)) = pending.take_due(now) else {
            // The deadline disappeared between the check and take_due (only
            // possible if another caller violates the pending-lock contract).
            drop(permit);
            return BatchClaim::NoDueBatch;
        };

        BatchClaim::Claimed(ClaimedBatch {
            scope,
            batch,
            permit,
        })
    }

    /// Take the next due batch and spawn its run, atomically with respect to
    /// `/stop`.
    ///
    /// The pending lock is held until the run is registered in `active`, so a
    /// concurrent stop either sees no run at all (and the batch stays queued)
    /// or sees the registered run and aborts it. The global slot is moved into
    /// [`RunGuard`], which releases it on normal completion *and* on abort.
    pub(super) fn start_due_batch(self: &Arc<Self>, now: Instant) -> BatchStart {
        let mut pending = lock(&self.pending);
        let ClaimedBatch {
            scope,
            batch,
            permit,
        } = match self.claim_due_batch_locked(&mut pending, now) {
            BatchClaim::Claimed(claimed) => claimed,
            BatchClaim::NoDueBatch => return BatchStart::NoDueBatch,
            BatchClaim::AtCapacity => return BatchStart::AtCapacity,
        };

        let id = self.next_run_id.fetch_add(1, Ordering::Relaxed);
        // The task waits until it is registered before doing any work, so a
        // run that finishes immediately cannot strand its block.
        let (start, ready) = tokio::sync::oneshot::channel();
        let bridge = Arc::clone(self);
        let task_scope = scope.clone();
        let interrupt = RunInterrupt::new();
        let run_interrupt = Arc::clone(&interrupt);
        // Approval decisions are delivered to the run task through this
        // channel; the broker is registered in `active` for card clicks.
        let operator = batch
            .first()
            .map(message_sender_id)
            .unwrap_or_default()
            .to_string();
        let (interaction_tx, interaction_rx) = tokio::sync::mpsc::unbounded_channel();
        let interactions = Arc::new(RunInteractions {
            operator: operator.clone(),
            tx: interaction_tx,
        });
        // Snapshot the session generation while the run is still atomically
        // registered: a `/clear`/`/session` that lands after this point bumps
        // the generation and the finishing run must not re-save its session.
        let generation = self.scope_generation(&scope);
        let handle = tokio::spawn(async move {
            let _ = ready.await;
            let _guard = RunGuard {
                bridge: Arc::clone(&bridge),
                scope: task_scope,
                id,
                permit: Some(permit),
            };
            if let Err(err) = bridge
                .run_batch(
                    batch,
                    run_interrupt,
                    generation,
                    id,
                    operator,
                    interaction_rx,
                )
                .await
            {
                tracing::error!(error = %err, "agent run failed");
            }
        });

        let mut active = lock(&self.active);
        active.retain(|_, run| !run.abort.is_finished());
        active.insert(
            scope,
            ActiveRun {
                id,
                abort: handle.abort_handle(),
                interrupt: Some(interrupt),
                interactions: Some(interactions),
            },
        );
        drop(active);
        drop(pending);
        // The batch is now owned by the run; remove it from the durable queue
        // before the agent starts (at-most-once delivery).
        self.persist_pending();
        let _ = start.send(());
        BatchStart::Started
    }

    /// Spawn and register a run that has no pending queue (comment / meeting).
    ///
    /// The task is gated on a `ready` signal until its entry is visible in
    /// [`CoreRuntime::active`], so `/stop` either sees the run and aborts it or sees
    /// nothing at all. The returned guard inside the task removes the entry on
    /// normal completion *and* on abort; the run future owns its global
    /// [`RunPermit`](crate::application::run::limit::RunPermit), so aborting also releases
    /// the slot and drops the agent child (`kill_on_drop`).
    ///
    /// Returns the task handle so the meeting manager can keep its own
    /// per-meeting abort map in sync (it aborts the same task).
    pub fn spawn_tracked<F>(self: &Arc<Self>, scope: &str, future: F) -> JoinHandle<()>
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        let id = self.next_run_id.fetch_add(1, Ordering::Relaxed);
        let (start, ready) = tokio::sync::oneshot::channel();
        let bridge = Arc::clone(self);
        let task_scope = scope.to_string();
        let handle = tokio::spawn(async move {
            let _ = ready.await;
            let _guard = TrackedRunGuard {
                bridge: Arc::clone(&bridge),
                scope: task_scope,
                id,
            };
            future.await;
        });

        let mut active = lock(&self.active);
        active.retain(|_, run| !run.abort.is_finished());
        if let Some(previous) = active.insert(
            scope.to_string(),
            ActiveRun {
                id,
                abort: handle.abort_handle(),
                // Comment/meeting runs own their agent loop and keep the
                // historic immediate abort; there is no shared loop to signal.
                interrupt: None,
                interactions: None,
            },
        ) {
            // Callers serialize per scope (the comment guard / meeting map),
            // but never leave an old task running unregistered if they race.
            tracing::warn!(scope, "replacing an already active run for this scope");
            previous.abort.abort();
        }
        drop(active);
        let _ = start.send(());
        handle
    }

    /// Run finished (or was aborted): release its scope for the next batch.
    ///
    /// Only the run that still owns the scope may unblock it, so a guard from
    /// a delayed abort can never clear its successor's block. Every guard
    /// still wakes the driver, because it may just have released the global
    /// run slot (the permit is dropped before this call) even when a newer run
    /// already owns the scope.
    pub fn finish_run(&self, scope: &str, id: u64) {
        let mut pending = lock(&self.pending);
        let owns = {
            let mut active = lock(&self.active);
            match active.get(scope) {
                Some(run) if run.id == id => {
                    active.remove(scope);
                    true
                }
                _ => false,
            }
        };
        if owns {
            pending.unblock(scope, Instant::now());
        }
        drop(pending);
        self.pending_wakeup.notify_one();
    }

    /// Abort or cooperatively interrupt a live run.
    ///
    /// Runs driven by [`CoreRuntime::run_batch`] carry a [`RunInterrupt`]: the flag
    /// is set and the run loop finalizes normally. Comment/meeting runs have no
    /// shared loop, so they keep the immediate abort semantics.
    ///
    /// The caller must hold the pending lock (lock order is pending -> active)
    /// when it also wants the queue cleanup to be atomic with registration.
    /// Returns `(stopped, cooperative)`.
    pub(super) fn request_stop(self: &Arc<Self>, scope: &str) -> (bool, bool) {
        let active = lock(&self.active);
        let Some((id, interrupt)) = active
            .get(scope)
            .filter(|run| !run.abort.is_finished())
            .map(|run| (run.id, run.interrupt.clone()))
        else {
            return (false, false);
        };
        drop(active);
        match interrupt {
            Some(signal) => {
                signal.request();
                self.spawn_stop_watchdog(scope.to_string(), id);
                (true, true)
            }
            None => {
                let mut active = lock(&self.active);
                // Re-check the id: a run may have finished and a successor
                // registered between the decision above and this lock.
                if active.get(scope).is_some_and(|run| run.id == id)
                    && let Some(run) = active.remove(scope)
                {
                    run.abort.abort();
                }
                (true, false)
            }
        }
    }

    /// Last-resort abort for a cooperative stop.
    ///
    /// Fires only when the same run is still registered after
    /// [`STOP_WATCHDOG`] — a normal stop has already been removed by its
    /// [`RunGuard`] and must not be touched. This exists for a hung agent kill
    /// or card write during `finalize`, not for the normal path.
    pub(super) fn spawn_stop_watchdog(self: &Arc<Self>, scope: String, id: u64) {
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            tracing::warn!(scope, "no tokio runtime to arm the stop watchdog");
            return;
        };
        let bridge = Arc::clone(self);
        runtime.spawn(async move {
            tokio::time::sleep(STOP_WATCHDOG).await;
            let active = lock(&bridge.active);
            if let Some(run) = active.get(&scope)
                && run.id == id
                && !run.abort.is_finished()
            {
                tracing::warn!(
                    scope,
                    run_id = id,
                    "cooperative stop did not finalize in time; aborting the run"
                );
                run.abort.abort();
            }
        });
    }

    /// Scope-level session generation, bumped by `/clear`, `/cd`,
    /// `/session project|agent` and other session resets. A run captures it at
    /// claim time and only saves a session while the generation is unchanged.
    pub fn scope_generation(&self, scope: &str) -> u64 {
        lock(&self.run_generations).get(scope).copied().unwrap_or(0)
    }

    /// Invalidate session saves from runs that started before a reset.
    pub(crate) fn bump_scope_generation(&self, scope: &str) {
        let mut generations = lock(&self.run_generations);
        let next = generations.get(scope).copied().unwrap_or(0) + 1;
        generations.insert(scope.to_string(), next);
    }

    /// Clear the scope's session and invalidate any in-flight run's save.
    pub(crate) async fn reset_scope_session(&self, scope: &str) -> Result<(), String> {
        self.bump_scope_generation(scope);
        self.scope_usage
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(scope);
        self.init_drafts
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(scope);
        self.sessions
            .clear(scope)
            .await
            .map_err(|err| err.to_string())
    }

    /// `/stop` and the card stop button: abort the run, drop its queued
    /// follow-up batch, and clear the block so the chat can be used again.
    ///
    /// Works for every run kind registered in [`CoreRuntime::active`]: an IM batch
    /// under its chat/topic scope, a comment run under `comment:<hash>`, or a
    /// meeting run under `meeting:<id>`. The pending-queue cleanup is a no-op
    /// for scopes that have no queue.
    pub fn stop_scope(self: &Arc<Self>, scope: &str) -> (bool, usize) {
        // Holding the pending lock makes stop atomic with respect to a driver
        // that is registering a new batch (same lock order as `start_due_batch`).
        let mut pending = lock(&self.pending);
        let (mut stopped, cooperative) = self.request_stop(scope);
        if let Some(handle) = self
            .tool_runs
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(scope)
        {
            handle.abort();
            stopped = true;
        }
        let dropped = pending.cancel(scope).len();
        // A cooperative run keeps the scope blocked until its `finalize` ends
        // (`RunGuard::finish_run` unblocks it). Unblocking here would let a new
        // batch replace the active entry while the stopped run is still
        // finalizing, which would also disarm its last-resort watchdog.
        if !cooperative {
            pending.unblock(scope, Instant::now());
        }
        drop(pending);
        if dropped > 0 {
            self.persist_pending();
        }
        self.pending_wakeup.notify_one();
        (stopped, dropped)
    }

    /// Whether a run is currently registered under `scope`.
    ///
    /// Used by `/status` (through the collected scope list) and by tests that
    /// assert an abort removed the entry. Finished tasks are treated as gone
    /// even if their guard has not run yet.
    pub fn is_scope_active(&self, scope: &str) -> bool {
        lock(&self.active)
            .get(scope)
            .is_some_and(|run| !run.abort.is_finished())
    }

    /// Drop the scope's queued batch (any handled command does this).
    pub fn discard_pending(&self, scope: &str) -> usize {
        let dropped = {
            let mut pending = lock(&self.pending);
            pending.cancel(scope).len()
        };
        if dropped > 0 {
            self.persist_pending();
        }
        self.pending_wakeup.notify_one();
        dropped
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
