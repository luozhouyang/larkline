//! CLI composition root: wire core runtime, persistence, lark and agent adapters.

use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex as StdMutex};

use anyhow::Context as _;
use async_trait::async_trait;
use larkline_agent::AgentRegistry;
use larkline_comments::CommentService;
use larkline_comments::ports::{CommentGateway, CommentHost};
use larkline_core::application::owner::OwnerGate;
use larkline_core::application::run::{CoreRuntime, CoreRuntimeDeps, RunLimiter, ScopeStopHook};
use larkline_core::domain::message::InboundMessage;
use larkline_core::domain::permission::RunPermissions;
use larkline_core::domain::settings::EffectiveSessionSettings;
use larkline_core::ports::agent::{AgentError, AgentRun, AgentRuntime};
use larkline_core::ports::callback::{CallbackAuthPort, CallbackTokenPort};
use larkline_core::ports::cards::CardRenderer;
use larkline_core::ports::chat::ChatProvisioner;
use larkline_core::ports::cot::CotTransportPort;
use larkline_core::ports::media::MediaResolverPort;
use larkline_core::ports::owner::OwnerDirectory;
use larkline_core::ports::platform::{PlatformPort, ReactionPort};
use larkline_core::ports::repositories::{
    PendingRepository, ProfileRepository, ProjectRepository, ScopeSettingsRepository,
    SessionRepository, WorkspaceRepository,
};
use larkline_kernel::config::{AgentKind, ProfileConfig};
use larkline_kernel::domain::acp::AgentRunRequest;
use larkline_lark::RestClient;
use larkline_lark::callback::{CallbackAuth, CallbackTokens};
use larkline_lark::chat_provisioner::RestChatProvisioner;
use larkline_lark::cot::CotClient;
use larkline_lark::media::MediaCache;
use larkline_lark::owner::RestOwnerSource;
use larkline_lark::{Channel, LarkCardRenderer, LarkCommentGateway, LarkMeetingGateway};
use larkline_meeting::domain::config_from_profile;
use larkline_meeting::ports::{ImReplyTarget, MeetingGateway, MeetingHost};
use larkline_meeting::{AgentSettings, MeetingHandle, MeetingService};
use larkline_persistence::{
    FilePendingRepository, FileProfileRepository, FileProjectRepository,
    FileScopeSettingsRepository, FileSessionRepository, FileWorkspaceRepository, ProjectStore,
    ScopeSettingsStore, SessionStore, WorkspaceStore, migrate_legacy_state,
};

use crate::context::AppContext;

pub struct Runtime {
    pub core: Arc<CoreRuntime>,
    pub comments: Arc<CommentService>,
    pub meeting: Arc<MeetingService>,
    pub meeting_enabled: bool,
    meeting_handle: StdMutex<Option<MeetingHandle>>,
}

impl Runtime {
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

    pub async fn shutdown(&self) {
        self.stop_meeting_handle();
        self.meeting.interrupt_all();
        if tokio::time::timeout(std::time::Duration::from_secs(5), self.meeting.leave_all())
            .await
            .is_err()
        {
            tracing::warn!("timed out leaving meetings on shutdown");
        }
        self.core.shutdown_agents().await;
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
    async fn headless_settings(&self, scope: &str) -> EffectiveSessionSettings {
        self.runtime.resolve_headless_settings(scope).await
    }

    async fn start_headless_run(
        &self,
        request: AgentRunRequest,
    ) -> Result<Box<dyn AgentRun>, AgentError> {
        self.runtime.agent_registry().start_run(request).await
    }

    async fn resume_session(&self, scope: &str, agent: AgentKind, cwd: &str) -> Option<String> {
        self.runtime
            .resume_scope_session_for_host(scope, agent, cwd)
            .await
    }

    async fn save_session(&self, scope: &str, agent: AgentKind, session_key: &str, cwd: &str) {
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
    bot_open_id: Option<String>,
    bot_name: Option<String>,
}

#[async_trait]
impl CommentHost for CoreCommentHost {
    fn live_profile(&self) -> ProfileConfig {
        self.runtime.live_profile()
    }

    fn bot_open_id(&self) -> Option<String> {
        self.bot_open_id.clone()
    }

    fn bot_name(&self) -> Option<String> {
        self.bot_name.clone()
    }

    async fn headless_settings(&self, scope: &str) -> EffectiveSessionSettings {
        self.runtime.resolve_headless_settings(scope).await
    }

    async fn resume_session(&self, scope: &str, agent: AgentKind, cwd: &str) -> Option<String> {
        self.runtime
            .resume_scope_session_for_host(scope, agent, cwd)
            .await
    }

    async fn save_session(&self, scope: &str, agent: AgentKind, session_key: &str, cwd: &str) {
        self.runtime
            .save_scope_session_for_host(scope, agent, session_key, cwd)
            .await;
    }

    async fn start_run(&self, request: AgentRunRequest) -> Result<Box<dyn AgentRun>, AgentError> {
        self.runtime.agent_registry().start_run(request).await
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
    persisted_default_agent: Option<AgentKind>,
) -> anyhow::Result<Runtime> {
    let app = profile
        .app()
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("profile {} has no app credentials", ctx.profile_name()))?;

    let default_dir = larkline_core::domain::settings::profile_default_workspace(&profile)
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
    let rest = RestClient::new(app.tenant, app.id.clone(), secret.to_string());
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

    let registry = AgentRegistry::new();
    registry.set_enabled_agents(profile.enabled_agents());
    if let Some(agents) = profile.agents.as_ref()
        && let Some(binaries) = agents.binaries.as_ref()
    {
        registry.set_binary_overrides(
            binaries
                .iter()
                .map(|(kind, path)| (*kind, PathBuf::from(path))),
        );
    }
    let default_agent = profile.default_agent();
    if registry.binary_override(default_agent).is_none() && !agent_binary.as_os_str().is_empty() {
        registry.set_binary_override(default_agent, agent_binary.clone());
    }
    let agent_registry: Arc<dyn AgentRuntime> = Arc::new(registry);

    let run_limit = Arc::new(RunLimiter::new(profile.max_concurrent_runs()));
    tracing::info!(cap = run_limit.cap(), "global agent run concurrency cap");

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
        chat_provisioner,
        media,
        pending_store,
        acp_interaction_timeout: None,
    }));

    let comment_host: Arc<dyn CommentHost> = Arc::new(CoreCommentHost {
        runtime: Arc::clone(&core),
        run_limit: Arc::clone(&run_limit),
        bot_open_id: None,
        bot_name: None,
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
        comments,
        meeting,
        meeting_enabled,
        meeting_handle: StdMutex::new(None),
    })
}
