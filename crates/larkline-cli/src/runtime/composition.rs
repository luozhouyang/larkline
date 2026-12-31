//! CLI composition root: wire core runtime, persistence, lark and agent adapters.

use std::collections::HashMap;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use anyhow::Context as _;
use async_trait::async_trait;
use larkline_agent::{DriverAgentRuntime, DriverRegistry, default_driver_registry};
use larkline_comments::CommentService;
use larkline_comments::ports::{CommentGateway, CommentHost};
use larkline_contract::model::settings::EffectiveSessionSettings;
use larkline_contract::ports::agent::{AgentError, AgentRuntime};
use larkline_contract::ports::callback::{CallbackAuthPort, CallbackTokenPort};
use larkline_contract::ports::cards::CardRenderer;
use larkline_contract::ports::chat::ChatProvisioner;
use larkline_contract::ports::cot::CotTransportPort;
use larkline_contract::ports::media::MediaResolverPort;
use larkline_contract::ports::owner::OwnerDirectory;
use larkline_contract::ports::platform::{PlatformPort, ReactionPort};
use larkline_contract::ports::repositories::{
    PendingRepository, ProfileRepository, ProjectRepository, ScopeSettingsRepository,
    SessionRepository, WorkspaceRepository,
};
use larkline_core::agent_runtime::AgentRuntimeManager;
use larkline_core::agent_runtime::ManagedAgentRuntime;
use larkline_core::chat::owner::OwnerGate;
use larkline_core::chat::{CoreRuntime, CoreRuntimeDeps, RunLimiter, ScopeStopHook};
use larkline_core::durable::outbox::OutboxTransport;
use larkline_kernel::config::{ProfileConfig, ProviderId};
use larkline_kernel::domain::message::InboundMessage;
use larkline_kernel::domain::permission::RunPermissions;
use larkline_lark::callback::{CallbackAuth, CallbackTokens};
use larkline_lark::chat_provisioner::RestChatProvisioner;
use larkline_lark::cot::CotClient;
use larkline_lark::media::MediaCache;
use larkline_lark::owner::RestOwnerSource;
use larkline_lark::{Channel, LarkCardRenderer, LarkCommentGateway, LarkMeetingGateway};
use larkline_meeting::domain::config_from_profile;
use larkline_meeting::ports::{ImReplyTarget, MeetingGateway, MeetingHost};
use larkline_meeting::{AgentSettings, MeetingHandle, MeetingService};
use larkline_persistence::sqlite::SqliteStore;
use larkline_persistence::{
    FilePendingRepository, FileProfileRepository, FileProjectRepository,
    FileScopeSettingsRepository, FileSessionRepository, FileWorkspaceRepository, ProjectStore,
    ScopeSettingsStore, SessionStore, WorkspaceStore, migrate_legacy_state,
};

use crate::context::AppContext;

pub struct Runtime {
    pub core: Arc<CoreRuntime>,
    pub channel: Channel,
    pub comments: Arc<CommentService>,
    pub meeting: Arc<MeetingService>,
    pub meeting_enabled: bool,
    /// Durable runtime store (turns/events/interactions/outbox).
    pub durable: Arc<SqliteStore>,
    /// Provider/transport factory registry for the unified AgentDriver path.
    pub drivers: Arc<DriverRegistry>,
    /// Runtime process/session manager shared by new driver integrations.
    pub runtime_manager: AgentRuntimeManager,
    outbox_task: StdMutex<Option<tokio::task::JoinHandle<()>>>,
    outbox_stop: StdMutex<Option<tokio::sync::watch::Sender<bool>>>,
    maintenance_handle: StdMutex<Option<tokio::task::AbortHandle>>,
    meeting_handle: StdMutex<Option<MeetingHandle>>,
    detached_tasks: StdMutex<Vec<tokio::task::AbortHandle>>,
    scope_workers: StdMutex<HashMap<String, tokio::sync::mpsc::UnboundedSender<InboundMessage>>>,
}

impl Runtime {
    /// Snapshot of runtime identities, health and active session/turn counts
    /// tracked by the shared `AgentRuntimeManager`.
    pub fn runtime_health(&self) -> Vec<larkline_kernel::domain::RuntimeHealth> {
        self.runtime_manager.health_snapshots()
    }

    /// Start the meeting poller on first use, matching the legacy lazy-start
    /// contract. Returns false when meetings are disabled or no Tokio runtime
    /// is available to host the poll task.
    pub fn start_meeting(&self) -> bool {
        let config = config_from_profile(&self.core.live_profile());
        if !config.enabled {
            return false;
        }
        let mut slot = self
            .meeting_handle
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if slot.is_some() {
            return true;
        }
        if tokio::runtime::Handle::try_current().is_err() {
            tracing::warn!("no tokio runtime available to start the meeting manager");
            return false;
        }
        let handle = self.meeting.start();
        tracing::info!(
            trigger = %self.meeting.config().trigger,
            poll_interval_ms = self.meeting.config().poll_interval_ms,
            "meeting agent started"
        );
        *slot = Some(handle);
        true
    }

    pub fn meeting_is_started(&self) -> bool {
        self.meeting_handle
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .is_some()
    }

    pub fn stop_meeting_handle(&self) {
        if let Some(handle) = self
            .meeting_handle
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            handle.stop();
        }
    }

    /// Track a background task spawned by the runtime so `shutdown()` aborts
    /// any remaining tasks cleanly and finished handles are pruned eagerly.
    pub(crate) fn track_detached_task(&self, handle: tokio::task::AbortHandle) {
        let mut tasks = self
            .detached_tasks
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        tasks.retain(|existing| !existing.is_finished());
        tasks.push(handle);
    }

    /// Dispatch an inbound message onto a per-scope FIFO worker task so slow
    /// commands or outbound HTTP calls never head-of-line block the WebSocket
    /// event loop while preserving strict message order within each scope.
    pub fn dispatch_inbound_message(self: &Arc<Self>, message: InboundMessage) {
        let scope = larkline_core::chat::scope_key(&message);
        let mut workers = self
            .scope_workers
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if let Some(tx) = workers.get(&scope)
            && tx.send(message.clone()).is_ok()
        {
            return;
        }
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let _ = tx.send(message);
        workers.insert(scope.clone(), tx);
        drop(workers);

        let runtime = Arc::clone(self);
        let worker_scope = scope;
        let handle = tokio::spawn(async move {
            const IDLE_TTL: Duration = Duration::from_secs(60);
            loop {
                match tokio::time::timeout(IDLE_TTL, rx.recv()).await {
                    Ok(Some(msg)) => {
                        runtime.handle_inbound_message(msg).await;
                    }
                    Ok(None) => {
                        let mut workers = runtime
                            .scope_workers
                            .lock()
                            .unwrap_or_else(|error| error.into_inner());
                        workers.remove(&worker_scope);
                        break;
                    }
                    Err(_) => {
                        let mut workers = runtime
                            .scope_workers
                            .lock()
                            .unwrap_or_else(|error| error.into_inner());
                        match rx.try_recv() {
                            Ok(msg) => {
                                drop(workers);
                                runtime.handle_inbound_message(msg).await;
                            }
                            Err(_) => {
                                workers.remove(&worker_scope);
                                break;
                            }
                        }
                    }
                }
            }
        });
        self.track_detached_task(handle.abort_handle());
    }

    fn abort_detached_tasks(&self) {
        {
            let mut workers = self
                .scope_workers
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            workers.clear();
        }
        let handles = {
            let mut tasks = self
                .detached_tasks
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            std::mem::take(&mut *tasks)
        };
        for handle in handles {
            handle.abort();
        }
    }

    /// Start the durable outbox drain loop (idempotent).
    pub fn start_outbox_dispatcher(&self) -> bool {
        let mut slot = self
            .outbox_task
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if slot.as_ref().is_some_and(|handle| !handle.is_finished()) {
            return true;
        }
        if tokio::runtime::Handle::try_current().is_err() {
            return false;
        }
        let (stop_tx, mut stop_rx) = tokio::sync::watch::channel(false);
        let core = Arc::clone(&self.core);
        let handle = tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_millis(500));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    changed = stop_rx.changed() => {
                        if changed.is_err() || *stop_rx.borrow() {
                            break;
                        }
                    }
                    _ = interval.tick() => {
                        match core.dispatch_outbox_due().await {
                            Ok(report) if report.due > 0 => tracing::info!(
                                due = report.due,
                                sent = report.sent,
                                retried = report.retried,
                                dead_lettered = report.dead_lettered,
                                skipped = report.skipped,
                                "durable outbox dispatch pass"
                            ),
                            Ok(_) => {}
                            Err(error) => tracing::warn!(%error, "durable outbox dispatch failed"),
                        }
                    }
                }
            }
        });
        *self
            .outbox_stop
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(stop_tx);
        *slot = Some(handle);
        true
    }

    pub fn stop_outbox_dispatcher(&self) {
        if let Some(stop_tx) = self
            .outbox_stop
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take()
        {
            let _ = stop_tx.send(true);
        }
        if let Some(handle) = self
            .outbox_task
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take()
        {
            handle.abort();
        }
    }

    async fn drain_outbox_dispatcher(&self) {
        if let Some(stop_tx) = self
            .outbox_stop
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take()
        {
            let _ = stop_tx.send(true);
        }
        let handle = self
            .outbox_task
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take();
        if let Some(mut handle) = handle
            && tokio::time::timeout(Duration::from_secs(5), &mut handle)
                .await
                .is_err()
        {
            tracing::warn!("timed out waiting for outbox dispatcher to stop; aborting");
            handle.abort();
        }
        match tokio::time::timeout(Duration::from_secs(5), self.core.dispatch_outbox_due()).await {
            Ok(Ok(report)) if report.due > 0 => tracing::info!(
                due = report.due,
                sent = report.sent,
                retried = report.retried,
                dead_lettered = report.dead_lettered,
                skipped = report.skipped,
                "final durable outbox flush on shutdown"
            ),
            Ok(Ok(_)) => {}
            Ok(Err(error)) => tracing::warn!(%error, "final durable outbox flush failed"),
            Err(_) => tracing::warn!("timed out flushing durable outbox on shutdown"),
        }
    }

    /// Prune durable events outside the configured retention window.
    pub async fn prune_expired_events(
        &self,
    ) -> Result<
        larkline_core::durable::retention::RetentionReport,
        larkline_contract::ports::repositories::RepositoryError,
    > {
        self.core.prune_expired_events().await
    }

    pub async fn cleanup_durable(
        &self,
        delete_audit: bool,
        dry_run: bool,
    ) -> Result<
        Option<larkline_contract::ports::durable::CleanupReport>,
        larkline_contract::ports::repositories::RepositoryError,
    > {
        self.core.cleanup_durable(delete_audit, dry_run).await
    }

    /// Start the periodic event-retention maintenance loop (idempotent).
    pub fn start_maintenance(&self) -> bool {
        let mut slot = self
            .maintenance_handle
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if slot.as_ref().is_some_and(|handle| !handle.is_finished()) {
            return true;
        }
        if tokio::runtime::Handle::try_current().is_err() {
            return false;
        }
        let core = Arc::clone(&self.core);
        let interval = larkline_core::durable::retention::DEFAULT_PRUNE_INTERVAL;
        let handle = tokio::spawn(async move {
            let mut ticker =
                tokio::time::interval_at(tokio::time::Instant::now() + interval, interval);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                ticker.tick().await;
                let (event_result, cleanup_result) = core.run_maintenance_once().await;
                match event_result {
                    Ok(report) if report.pruned_events > 0 => tracing::info!(
                        pruned_events = report.pruned_events,
                        retention_days = report.retention_days,
                        "pruned expired durable events"
                    ),
                    Ok(_) => {}
                    Err(error) => tracing::warn!(%error, "durable event retention failed"),
                }
                match cleanup_result {
                    Ok(Some(report)) => tracing::info!(
                        sessions = report.sessions,
                        top_level_sessions = report.top_level_sessions,
                        messages = report.messages,
                        inbound = report.inbound_messages,
                        outbox = report.outbox,
                        "durable audit cleanup completed"
                    ),
                    Ok(None) => {}
                    Err(error) => tracing::warn!(%error, "durable audit cleanup failed"),
                }
            }
        });
        *slot = Some(handle.abort_handle());
        true
    }

    pub fn stop_maintenance_handle(&self) {
        if let Some(handle) = self
            .maintenance_handle
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take()
        {
            handle.abort();
        }
    }

    /// Run startup recovery over the durable store when SQLite is available.
    /// Unknown turns are never replayed; pending interactions are closed.
    pub async fn recover_durable(&self) -> Option<larkline_contract::model::RecoveryReport> {
        use larkline_contract::ports::durable::{
            AgentSessionRepository, DurableTransactionPort, EventRepository, InteractionRepository,
            OutboxRepository, TurnRepository,
        };
        use larkline_core::durable::recovery::{
            ProviderTurnInspector, RecoveryManager, UnknownProviderInspector,
        };
        let store = self.durable.clone();
        let turns: Arc<dyn TurnRepository> = store.clone();
        let events: Arc<dyn EventRepository> = store.clone();
        let interactions: Arc<dyn InteractionRepository> = store.clone();
        let outbox: Arc<dyn OutboxRepository> = store.clone();
        let agent_sessions: Arc<dyn AgentSessionRepository> = store.clone();
        let transactions: Arc<dyn DurableTransactionPort> = store;
        let inspector: Arc<dyn ProviderTurnInspector> = Arc::new(UnknownProviderInspector);
        let policy =
            larkline_kernel::config::RecoveryPolicy::from_profile(&self.core.live_profile());
        let manager = RecoveryManager::new(
            turns,
            interactions,
            outbox,
            agent_sessions,
            inspector,
            Arc::new(larkline_contract::ports::time::SystemClock),
        )
        .with_events(events)
        .with_policy(policy)
        .with_transactions(transactions)
        .with_reconstructor(Arc::new(
            larkline_core::durable::recovery::DefaultFinalReplyReconstructor,
        ));
        match manager.recover().await {
            Ok(report) => {
                self.core.record_recovery(&report);
                tracing::info!(
                    recovered_turns = report.recovered_turns,
                    interrupted_turns = report.interrupted_turns,
                    unknown_turns = report.unknown_turns,
                    terminal_event_turns = report.terminal_event_turns,
                    reconstructed_turns = report.reconstructed_turns,
                    closed_interactions = report.closed_interactions,
                    due_outbox = report.due_outbox,
                    "durable runtime recovery complete"
                );
                Some(report)
            }
            Err(error) => {
                tracing::warn!(%error, "durable runtime recovery failed");
                None
            }
        }
    }

    pub async fn shutdown(&self) {
        self.stop_maintenance_handle();
        self.stop_meeting_handle();
        self.abort_detached_tasks();
        self.meeting.interrupt_all();
        if tokio::time::timeout(Duration::from_secs(5), self.meeting.leave_all())
            .await
            .is_err()
        {
            tracing::warn!("timed out leaving meetings on shutdown");
        }
        self.core.shutdown_agents().await;
        let _ = self.runtime_manager.shutdown_all().await;
        // Stop the periodic outbox loop cleanly and perform one bounded final
        // flush so replies enqueued while shutting down agents are not dropped
        // mid-flight.
        self.drain_outbox_dispatcher().await;
    }
}

struct MeetingStopHook {
    meeting: std::sync::Weak<MeetingService>,
}

impl ScopeStopHook for MeetingStopHook {
    fn interrupt_scope(&self, scope: &str) -> bool {
        let Some(meeting_id) = scope.strip_prefix("meeting:") else {
            return false;
        };
        self.meeting
            .upgrade()
            .is_some_and(|meeting| meeting.interrupt(meeting_id))
    }
}

struct CoreMeetingHost {
    runtime: Arc<CoreRuntime>,
    run_limit: Arc<RunLimiter>,
}

#[async_trait]
impl MeetingHost for CoreMeetingHost {
    async fn localizer(&self, scope: &str) -> larkline_i18n::Localizer {
        self.runtime.localizer_for_scope(scope).await
    }

    async fn headless_settings(&self, scope: &str) -> EffectiveSessionSettings {
        self.runtime.resolve_headless_settings(scope).await
    }

    fn profile_name(&self) -> String {
        self.runtime.profile_name().to_string()
    }

    async fn run_headless(
        &self,
        request: larkline_contract::ports::agent::HeadlessAgentRequest,
    ) -> Result<larkline_contract::ports::agent::HeadlessAgentOutcome, AgentError> {
        self.runtime.run_headless(request).await
    }

    async fn resume_session(&self, scope: &str, agent: ProviderId, cwd: &str) -> Option<String> {
        self.runtime
            .resume_scope_session_for_host(scope, agent, cwd)
            .await
    }

    async fn save_session(&self, scope: &str, agent: ProviderId, session_key: &str, cwd: &str) {
        self.runtime
            .save_scope_session_for_host(scope, agent, session_key, cwd)
            .await;
    }

    async fn send_im_text(&self, to: &str, text: &str) {
        self.runtime
            .send_text_reply_with_target(to, None, None, text)
            .await;
    }

    async fn send_im_text_reply(&self, to: &str, target: ImReplyTarget<'_>, text: &str) {
        self.runtime
            .send_text_reply_with_target(to, target.scope, target.parent_message_id, text)
            .await;
    }

    fn spawn_tracked_run(
        &self,
        scope: &str,
        future: Pin<Box<dyn Future<Output = ()> + Send>>,
    ) -> tokio::task::JoinHandle<()> {
        self.runtime.spawn_tracked(scope, future)
    }

    fn run_limiter(&self) -> Option<Arc<RunLimiter>> {
        Some(Arc::clone(&self.run_limit))
    }
}

struct CoreCommentHost {
    runtime: Arc<CoreRuntime>,
    run_limit: Arc<RunLimiter>,
}

#[async_trait]
impl CommentHost for CoreCommentHost {
    async fn localizer(&self, scope: &str) -> larkline_i18n::Localizer {
        self.runtime.localizer_for_scope(scope).await
    }

    fn live_profile(&self) -> ProfileConfig {
        self.runtime.live_profile()
    }

    fn profile_name(&self) -> String {
        self.runtime.profile_name().to_string()
    }

    fn bot_open_id(&self) -> Option<String> {
        self.runtime.bot_open_id()
    }

    fn bot_name(&self) -> Option<String> {
        self.runtime.bot_name()
    }

    async fn headless_settings(&self, scope: &str) -> EffectiveSessionSettings {
        self.runtime.resolve_headless_settings(scope).await
    }

    async fn resume_session(&self, scope: &str, agent: ProviderId, cwd: &str) -> Option<String> {
        self.runtime
            .resume_scope_session_for_host(scope, agent, cwd)
            .await
    }

    async fn save_session(&self, scope: &str, agent: ProviderId, session_key: &str, cwd: &str) {
        self.runtime
            .save_scope_session_for_host(scope, agent, session_key, cwd)
            .await;
    }

    async fn run_headless(
        &self,
        request: larkline_contract::ports::agent::HeadlessAgentRequest,
    ) -> Result<larkline_contract::ports::agent::HeadlessAgentOutcome, AgentError> {
        self.runtime.run_headless(request).await
    }

    fn run_limiter(&self) -> Arc<RunLimiter> {
        Arc::clone(&self.run_limit)
    }

    fn spawn_tracked(
        &self,
        scope: &str,
        future: Pin<Box<dyn Future<Output = ()> + Send>>,
    ) -> tokio::task::JoinHandle<()> {
        self.runtime.spawn_tracked(scope, future)
    }
}

pub fn build_runtime(
    ctx: &AppContext,
    profile: ProfileConfig,
    agent_binary: PathBuf,
    cwd: PathBuf,
    secret: &str,
    persisted_default_agent: Option<ProviderId>,
) -> anyhow::Result<Runtime> {
    let app = profile
        .app()
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("profile {} has no app credentials", ctx.profile_name()))?;

    let default_dir = larkline_contract::model::settings::profile_default_workspace(&profile)
        .unwrap_or_else(|| {
            if !cwd.as_os_str().is_empty() {
                cwd.clone()
            } else {
                ctx.paths.default_workspace_dir.clone()
            }
        });
    let workspaces_store =
        WorkspaceStore::load_with_default(&ctx.paths.workspaces_file, &default_dir)
            .with_context(|| format!("cannot load {}", ctx.paths.workspaces_file.display()))?;
    let mut projects_store = ProjectStore::load(&ctx.paths.projects_file)
        .with_context(|| format!("cannot load {}", ctx.paths.projects_file.display()))?;
    let mut scope_settings_store = ScopeSettingsStore::load(&ctx.paths.scope_settings_file)
        .with_context(|| format!("cannot load {}", ctx.paths.scope_settings_file.display()))?;
    let mut sessions_store = SessionStore::load(&ctx.paths.sessions_file)
        .with_context(|| format!("cannot load {}", ctx.paths.sessions_file.display()))?;

    let mut migration_profile = profile.clone();
    if let Some(agent) = persisted_default_agent {
        migration_profile.agent_kind = agent;
        if let Some(defaults) = migration_profile.defaults.as_mut() {
            defaults.agent = None;
        }
    }
    let migration = migrate_legacy_state(
        &migration_profile,
        &workspaces_store,
        &mut projects_store,
        &mut scope_settings_store,
        &mut sessions_store,
    );
    if migration.changed() {
        projects_store
            .save()
            .with_context(|| format!("cannot save {}", ctx.paths.projects_file.display()))?;
        scope_settings_store
            .save()
            .with_context(|| format!("cannot save {}", ctx.paths.scope_settings_file.display()))?;
        sessions_store
            .save()
            .with_context(|| format!("cannot save {}", ctx.paths.sessions_file.display()))?;
    }

    let sessions: Arc<dyn SessionRepository> =
        Arc::new(FileSessionRepository::from_store(sessions_store));
    let workspaces: Arc<dyn WorkspaceRepository> =
        Arc::new(FileWorkspaceRepository::from_store(workspaces_store));
    let projects: Arc<dyn ProjectRepository> =
        Arc::new(FileProjectRepository::from_store(projects_store));
    let scope_settings: Arc<dyn ScopeSettingsRepository> = Arc::new(
        FileScopeSettingsRepository::from_store(scope_settings_store),
    );
    let profile_repo: Arc<dyn ProfileRepository> = Arc::new(FileProfileRepository::new(
        ctx.paths.config_file.clone(),
        ctx.profile_name().to_string(),
        ctx.paths.default_workspace_dir.clone(),
        ctx.paths.secrets_file.clone(),
        ctx.paths.keystore_salt_file.clone(),
    ));
    let pending_store: Arc<dyn PendingRepository<InboundMessage>> = Arc::new(
        FilePendingRepository::<InboundMessage>::new(ctx.paths.pending_file.clone()),
    );

    let channel = Channel::new(app.id.clone(), secret.to_string(), app.tenant);
    let rest = channel.rest().clone();
    let transport: Arc<dyn PlatformPort> = Arc::new(channel.clone());
    let cards: Arc<dyn CardRenderer> = Arc::new(LarkCardRenderer);
    let reaction_transport: Arc<dyn ReactionPort> = Arc::new(rest.clone());
    let cot_transport: Arc<dyn CotTransportPort> = Arc::new(CotClient::new(rest.clone()));
    let media: Arc<dyn MediaResolverPort> = Arc::new(MediaCache::for_channel(
        ctx.paths.media_dir.clone(),
        &channel,
    ));
    let chat_provisioner: Arc<dyn ChatProvisioner> =
        Arc::new(RestChatProvisioner::new(rest.clone()));
    let owner_source: Arc<dyn OwnerDirectory> = Arc::new(RestOwnerSource::new(rest.clone()));
    let owner = OwnerGate::new(owner_source);

    let tokens: Arc<dyn CallbackTokenPort> = Arc::new(CallbackTokens::new());
    let mut callback_auth = CallbackAuth::from_profile_and_app_secret(&profile, Some(secret));
    if let Some(auth) = callback_auth.as_mut() {
        let loaded = auth.load_nonce_store(ctx.paths.callback_nonces_file.clone());
        tracing::info!(
            path = %ctx.paths.callback_nonces_file.display(),
            loaded,
            "callback nonce store ready"
        );
    }
    let callback_auth: Option<Arc<dyn CallbackAuthPort>> =
        callback_auth.map(|auth| Arc::new(auth) as Arc<dyn CallbackAuthPort>);

    let drivers = Arc::new(default_driver_registry());
    let runtime_manager = AgentRuntimeManager::new();

    let durable_store = Arc::new(SqliteStore::open(&ctx.paths.runtime_db_file).with_context(
        || {
            format!(
                "open durable runtime DB {}",
                ctx.paths.runtime_db_file.display()
            )
        },
    )?);
    durable_store
        .require_valid_schema()
        .context("validate durable runtime schema")?;
    tracing::info!(
        path = %ctx.paths.runtime_db_file.display(),
        schema_version = durable_store.schema_version()?,
        "durable runtime sqlite store ready"
    );
    let outbox_transport: Arc<dyn OutboxTransport> = Arc::new(
        crate::runtime::outbox::PlatformOutboxTransport::new(Arc::clone(&transport)),
    );

    let default_agent = profile.default_agent();
    let mut binary_overrides: std::collections::BTreeMap<ProviderId, PathBuf> = profile
        .agents
        .as_ref()
        .and_then(|agents| agents.binaries.as_ref())
        .map(|binaries| {
            binaries
                .iter()
                .map(|(kind, path)| (*kind, PathBuf::from(path)))
                .collect()
        })
        .unwrap_or_default();
    if !binary_overrides.contains_key(&default_agent) && !agent_binary.as_os_str().is_empty() {
        binary_overrides.insert(default_agent, agent_binary.clone());
    }
    let raw_agent_runtime = Arc::new(
        DriverAgentRuntime::new(profile.clone(), binary_overrides, Arc::clone(&drivers))
            .with_profile_id(ctx.profile_name().to_string()),
    );
    let agent_registry: Arc<dyn AgentRuntime> = Arc::new(ManagedAgentRuntime::new(
        raw_agent_runtime,
        runtime_manager.clone(),
    ));

    let durable = {
        use larkline_contract::ports::durable::{
            AgentSessionRepository, EventRepository, InboundMessageRepository,
            InteractionRepository, OutboxRepository, TurnRepository,
        };
        let store = durable_store.clone();
        let turns: Arc<dyn TurnRepository> = store.clone();
        let events: Arc<dyn EventRepository> = store.clone();
        let interactions: Arc<dyn InteractionRepository> = store.clone();
        let outbox: Arc<dyn OutboxRepository> = store.clone();
        let agent_sessions: Arc<dyn AgentSessionRepository> = store.clone();
        let inbound: Arc<dyn InboundMessageRepository> = store.clone();
        larkline_core::durable::DurableRuntime::with_transactions(
            turns,
            events,
            interactions,
            outbox,
            agent_sessions,
            inbound,
            store.clone(),
        )
        .with_maintenance(store.clone())
    };

    let run_limit = Arc::new(RunLimiter::new(profile.max_concurrent_runs()));
    tracing::info!(cap = run_limit.cap(), "global agent run concurrency cap");

    let worktrees: Arc<dyn larkline_contract::ports::workspace::WorktreeManager> =
        Arc::new(crate::runtime::worktree::GitWorktreeManager::new());
    let core = Arc::new(CoreRuntime::new(CoreRuntimeDeps {
        transport,
        cards,
        reaction_transport,
        cot_transport,
        profile: profile.clone(),
        profile_repo,
        profile_name: ctx.profile_name().to_string(),
        default_workspace_dir: ctx.paths.default_workspace_dir.clone(),
        agent_binary,
        bot_open_id: None,
        bot_name: None,
        tokens,
        callback_auth,
        run_limit: Arc::clone(&run_limit),
        owner,
        sessions,
        workspaces,
        projects,
        scope_settings,
        agent_registry,
        worktrees,
        chat_provisioner,
        media,
        pending_store,
        durable,
        outbox_transport,
        chat_tasks: durable_store.clone(),
    }));

    let comment_host: Arc<dyn CommentHost> = Arc::new(CoreCommentHost {
        runtime: Arc::clone(&core),
        run_limit: Arc::clone(&run_limit),
    });
    let comment_gateway: Arc<dyn CommentGateway> = Arc::new(LarkCommentGateway::new(rest.clone()));
    let comments = Arc::new(CommentService::new(comment_gateway, comment_host));

    let meeting_config = config_from_profile(&profile);
    let meeting_enabled = meeting_config.enabled;
    let meeting_gateway: Arc<dyn MeetingGateway> = Arc::new(LarkMeetingGateway::new(rest));
    let meeting_host: Arc<dyn MeetingHost> = Arc::new(CoreMeetingHost {
        runtime: Arc::clone(&core),
        run_limit: Arc::clone(&run_limit),
    });
    let meeting_agent = AgentSettings {
        permissions: RunPermissions::from_profile(&profile),
        bot_open_id: meeting_config.bot_open_id.clone(),
        bot_name: meeting_config.bot_name.clone(),
    };
    let meeting = Arc::new(
        MeetingService::new(meeting_config, meeting_agent, meeting_gateway, meeting_host)
            .with_run_limit(Arc::clone(&run_limit)),
    );
    meeting.set_push_hooked(true, None);
    core.set_scope_stop_hook(Arc::new(MeetingStopHook {
        meeting: Arc::downgrade(&meeting),
    }));

    Ok(Runtime {
        core,
        channel,
        comments,
        meeting,
        meeting_enabled,
        durable: durable_store,
        drivers,
        runtime_manager,
        outbox_task: StdMutex::new(None),
        outbox_stop: StdMutex::new(None),
        maintenance_handle: StdMutex::new(None),
        meeting_handle: StdMutex::new(None),
        detached_tasks: StdMutex::new(Vec::new()),
        scope_workers: StdMutex::new(HashMap::new()),
    })
}
