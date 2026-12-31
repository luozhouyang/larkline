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
        let metrics = Arc::new(crate::metrics::RuntimeMetrics::default());
        let outbox_dispatcher = Arc::new(
            OutboxDispatcher::with_system_clock(
                deps.durable.outbox.clone(),
                deps.outbox_transport,
                crate::durable::outbox::OutboxDispatcherConfig::default(),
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
        let workspace_leases = crate::execution::workspace_policy::WorkspaceLeaseManager::default();
        let task_executor = Arc::new(
            crate::execution::task::DriverTaskExecutor::new(
                Arc::clone(&deps.agent_registry),
                Arc::clone(&deps.worktrees),
                larkline_kernel::domain::ids::ProfileId::new(&deps.profile_name),
            )
            .with_workspace_leases(workspace_leases.clone()),
        );
        let locale_service =
            crate::chat::locale::LocaleService::new(Arc::clone(&deps.scope_settings));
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
            bot_open_id: deps.bot_open_id.clone(),
            bot_name: deps.bot_name.clone(),
            bot_identity: StdMutex::new((deps.bot_open_id, deps.bot_name)),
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
            locale_service,
            agent_registry: deps.agent_registry,
            task_executor,
            task_groups: StdMutex::new(persisted_task_groups),
            chat_tasks: deps.chat_tasks,
            tool_runs: Arc::new(StdMutex::new(std::collections::HashMap::new())),
            chat_provisioner: deps.chat_provisioner,
            new_session_wizards: Arc::new(
                crate::commands::session::new::NewSessionBroker::default(),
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
            pending_persist_lock: Arc::new(StdMutex::new(())),
            pending_persist_seq: Arc::new(AtomicU64::new(0)),
            pending_persisted_seq: Arc::new(AtomicU64::new(0)),
            durable: deps.durable,
            metrics,
            workspace_leases,
            restored_pending: AtomicUsize::new(restored_pending),
            approval_timeout: DEFAULT_APPROVAL_TIMEOUT,
            scope_stop_hook: StdMutex::new(None),
            connection_control: StdMutex::new(None),
            retention_status: StdMutex::new(crate::durable::retention::RetentionStatus::default()),
            scope_usage: StdMutex::new(HashMap::new()),
            plan_modes: StdMutex::new(HashSet::new()),
            init_drafts: StdMutex::new(HashMap::new()),
            commit_drafts: StdMutex::new(HashMap::new()),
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
        const MAX_TRACKED_SCOPES: usize = 512;
        let mut usage_map = self
            .scope_usage
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if usage_map.len() >= MAX_TRACKED_SCOPES
            && !usage_map.contains_key(scope)
            && let Some(oldest) = usage_map.keys().next().cloned()
        {
            usage_map.remove(&oldest);
        }
        usage_map.insert(scope.to_string(), usage.clone());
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

    /// Record an inbound message idempotency key in the durable store.
    /// Returns `Ok(true)` if newly seen, `Ok(false)` on duplicate delivery.
    pub async fn mark_inbound_seen(
        &self,
        message_id: &str,
        scope: &str,
    ) -> Result<bool, larkline_contract::ports::repositories::RepositoryError> {
        self.durable.mark_inbound_seen(message_id, scope).await
    }

    /// Whether an inbound message passes the live access policy.
    /// Update the resolved bot identity at runtime (for example after fetching
    /// `/open-apis/bot/v3/info` on connect).
    pub fn set_bot_identity(&self, open_id: Option<String>, name: Option<String>) {
        let mut identity = lock(&self.bot_identity);
        if open_id.is_some() {
            identity.0 = open_id;
        }
        if name.is_some() {
            identity.1 = name;
        }
    }

    /// Effective bot open_id (runtime-resolved or statically configured).
    pub fn bot_open_id(&self) -> Option<String> {
        lock(&self.bot_identity)
            .0
            .clone()
            .or_else(|| self.bot_open_id.clone())
    }

    /// Effective bot display name (runtime-resolved or statically configured).
    pub fn bot_name(&self) -> Option<String> {
        lock(&self.bot_identity)
            .1
            .clone()
            .or_else(|| self.bot_name.clone())
    }

    pub fn message_allowed(&self, message: &InboundMessage) -> bool {
        let bot_open_id = self.bot_open_id();
        policy::allowed(&self.live_profile(), message, bot_open_id.as_deref())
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

    pub fn new_session_broker(&self) -> Arc<crate::commands::session::new::NewSessionBroker> {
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
    pub(crate) async fn owner_state(&self) -> crate::chat::owner::OwnerSnapshot {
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

    /// Resolve the latest display language and source for one scope.
    ///
    /// Call this once at a command / card-render boundary and pass the returned
    /// [`Localizer`](larkline_i18n::Localizer) through the rendering pipeline.
    pub async fn locale_for_scope(&self, scope: &str) -> crate::chat::locale::LocaleResolution {
        self.locale_service
            .resolve(scope, self.profile_display_locale())
            .await
    }

    /// Resolved localizer for rendering text or cards for one scope.
    ///
    /// Resolve this once at a command or card-render boundary. The scope
    /// settings repository is in-memory, so every call sees the latest
    /// `/lang` / profile setting without stale cache state.
    pub async fn localizer_for_scope(&self, scope: &str) -> larkline_i18n::Localizer {
        self.locale_for_scope(scope).await.localizer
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
    /// cache from [`crate::chat::owner`].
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
        if crate::chat::owner::can_run_admin_command(&profile, None, sender_id) {
            return true;
        }
        let owner_id = self.runtime_owner_id(&profile).await;
        if crate::chat::owner::can_run_admin_command(&profile, owner_id.as_deref(), sender_id) {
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
    pub(super) fn save_preference(
        &self,
        edit: PreferenceEdit,
        locale: larkline_i18n::Localizer,
    ) -> Result<(), String> {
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
        self.reload_profile_with_locale(locale)
    }

    /// Re-read this bridge's profile from the root config into the live
    /// snapshot. Leaves the old snapshot untouched on any failure.
    ///
    /// The live profile and the global run cap move together, so a
    /// `/config set maxConcurrentRuns` update is visible to the next
    /// queue-driver pass; the driver is woken when the cap changes.
    pub(crate) fn reload_profile(&self) -> Result<(), String> {
        self.reload_profile_with_locale(self.profile_display_locale().into())
    }

    /// [`reload_profile`] with an explicit display locale for failure messages.
    pub(crate) fn reload_profile_with_locale(
        &self,
        locale: larkline_i18n::Localizer,
    ) -> Result<(), String> {
        let profile_name = self.profile_repo.profile_name();
        let profile = self
            .profile_repo
            .load_profile(&profile_name)
            .map_err(|err| err.to_string())?
            .ok_or_else(|| match self.profile_repo.config_path() {
                Some(path) => larkline_i18n::tr!(
                    locale,
                    "chat.profile.not_found_in_path",
                    path = path.display(),
                    profile_name = profile_name
                ),
                None => larkline_i18n::tr!(
                    locale,
                    "chat.profile.not_found",
                    profile_name = profile_name
                ),
            })?;
        let cap = profile.max_concurrent_runs();
        self.agent_registry.refresh_profile(&profile);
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
        agent: ProviderId,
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
        agent: ProviderId,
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
}
