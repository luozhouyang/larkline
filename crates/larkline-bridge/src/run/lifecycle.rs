use super::*;

impl Bridge {
    /// Build a bridge.
    ///
    /// `app_secret` is the profile's resolved App Secret. It becomes callback
    /// key version 1 (the same key TypeScript uses), so `lark-cli`-minted
    /// `bridge_token` values verify by default. Explicit `extra.callback.*`
    /// keys or `LARKLINE_CALLBACK_SECRET` still take precedence. Pass `None`
    /// when no secret could be resolved; agent callbacks then fail closed
    /// unless a key is configured explicitly. The value is consumed into the
    /// (redacted) [`CallbackAuth`], where it stays for token verification, and
    /// is never logged as plaintext.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        channel: Channel,
        profile: ProfileConfig,
        agent_binary: PathBuf,
        cwd: PathBuf,
        bot_open_id: Option<String>,
        bot_name: Option<String>,
        paths: AppPaths,
        app_secret: Option<&str>,
    ) -> anyhow::Result<Self> {
        // The production transport is the `lark-channel` channel itself; the
        // media cache reuses its authenticated OpenAPI client.
        let media = MediaCache::for_channel(&paths, &channel);
        let transport: Arc<dyn BridgeTransport> = Arc::new(channel.clone());
        Self::build(
            transport,
            channel.rest().clone(),
            media,
            profile,
            agent_binary,
            cwd,
            bot_open_id,
            bot_name,
            paths,
            app_secret,
            None,
        )
    }

    /// Build a bridge for a process with a transient default-agent override
    /// (the CLI's `run --agent <kind>` flag).
    ///
    /// `profile` already reflects the override for effective run settings and
    /// registry selection, while `migration_default_agent` is the profile's
    /// persisted default agent captured before the override. Legacy
    /// agent-less sessions are migrated with the persisted default, so a
    /// one-shot `--agent` cannot permanently rewrite their ownership.
    #[allow(clippy::too_many_arguments)]
    pub fn new_with_migration_default_agent(
        channel: Channel,
        profile: ProfileConfig,
        agent_binary: PathBuf,
        cwd: PathBuf,
        bot_open_id: Option<String>,
        bot_name: Option<String>,
        paths: AppPaths,
        app_secret: Option<&str>,
        migration_default_agent: AgentKind,
    ) -> anyhow::Result<Self> {
        let media = MediaCache::for_channel(&paths, &channel);
        let transport: Arc<dyn BridgeTransport> = Arc::new(channel.clone());
        Self::build(
            transport,
            channel.rest().clone(),
            media,
            profile,
            agent_binary,
            cwd,
            bot_open_id,
            bot_name,
            paths,
            app_secret,
            Some(migration_default_agent),
        )
    }

    /// Build a bridge with an injected outbound transport and REST client.
    ///
    /// This is the constructor used by the end-to-end run-flow tests: the fake
    /// transport records text/card sends and streaming frames, while the REST
    /// client is never called because the COT transport, attachment downloader
    /// and reaction transport are injected too. `media` owns the attachment
    /// downloader, so callers can start with a failing/offline one.
    #[allow(clippy::too_many_arguments)]
    pub fn new_with_transport(
        transport: Arc<dyn BridgeTransport>,
        rest: RestClient,
        media: MediaCache,
        profile: ProfileConfig,
        agent_binary: PathBuf,
        cwd: PathBuf,
        bot_open_id: Option<String>,
        bot_name: Option<String>,
        paths: AppPaths,
        app_secret: Option<&str>,
    ) -> anyhow::Result<Self> {
        Self::build(
            transport,
            rest,
            media,
            profile,
            agent_binary,
            cwd,
            bot_open_id,
            bot_name,
            paths,
            app_secret,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn build(
        transport: Arc<dyn BridgeTransport>,
        rest: RestClient,
        media: MediaCache,
        profile: ProfileConfig,
        agent_binary: PathBuf,
        cwd: PathBuf,
        bot_open_id: Option<String>,
        bot_name: Option<String>,
        paths: AppPaths,
        app_secret: Option<&str>,
        migration_default_agent: Option<AgentKind>,
    ) -> anyhow::Result<Self> {
        let mut sessions = SessionStore::load(&paths.sessions_file)
            .with_context(|| format!("cannot load {}", paths.sessions_file.display()))?;

        // `workspaces.default` in the profile is authoritative. The CLI
        // resolves its `--cwd` (otherwise `paths.default_workspace_dir`)
        // before constructing the bridge, so `cwd` is the runtime fallback for
        // profiles that do not define a default.
        let default_dir = match profile_default_workspace(&profile) {
            Some(default_dir) => default_dir,
            None if !cwd.as_os_str().is_empty() => cwd,
            None => paths.default_workspace_dir.clone(),
        };
        let workspaces = WorkspaceStore::load_with_default(&paths.workspaces_file, &default_dir)
            .with_context(|| format!("cannot load {}", paths.workspaces_file.display()))?;
        let mut projects = ProjectStore::load(&paths.projects_file)
            .with_context(|| format!("cannot load {}", paths.projects_file.display()))?;
        let mut scope_settings = ScopeSettingsStore::load(&paths.scope_settings_file)
            .with_context(|| format!("cannot load {}", paths.scope_settings_file.display()))?;

        // Migrate legacy workspace aliases/per-chat cwds and agent-less
        // sessions in one place. Stores persist their own mutations; sessions
        // are filled in memory, so flush all three when anything changed.
        //
        // Migrate legacy sessions against the persisted default agent, not a
        // transient process-level `--agent` override (which is only reflected
        // in `profile` for effective run selection/registry setup).
        let mut migration_profile;
        let migration_profile = match migration_default_agent {
            Some(agent) => {
                migration_profile = profile.clone();
                migration_profile.agent_kind = agent;
                if let Some(defaults) = migration_profile.defaults.as_mut() {
                    defaults.agent = None;
                }
                &migration_profile
            }
            None => &profile,
        };
        let migration = migrate_legacy_state(
            migration_profile,
            &workspaces,
            &mut projects,
            &mut scope_settings,
            &mut sessions,
        );
        if migration.changed() {
            projects
                .save()
                .with_context(|| format!("cannot save {}", paths.projects_file.display()))?;
            scope_settings
                .save()
                .with_context(|| format!("cannot save {}", paths.scope_settings_file.display()))?;
            sessions
                .save()
                .with_context(|| format!("cannot save {}", paths.sessions_file.display()))?;
        }
        if migration.has_changes()
            || !migration.project_conflicts.is_empty()
            || !migration.warnings.is_empty()
        {
            tracing::info!(
                projects_added = migration.projects_added.len(),
                conflicts = migration.project_conflicts.len(),
                scopes_updated = migration.scopes_updated.len(),
                sessions_updated = migration.sessions_updated,
                warnings = migration.warnings.len(),
                "migrated legacy bridge state"
            );
        }

        // Configure the shared agent registry: enabled agents, explicit
        // profile binary overrides, then the legacy/default binary passed by
        // the CLI or tests for the profile's effective default agent.
        let agent_registry = Arc::new(AgentRegistry::new());
        agent_registry.set_enabled_agents(profile.enabled_agents());
        if let Some(agents) = profile.agents.as_ref()
            && let Some(binaries) = agents.binaries.as_ref()
        {
            agent_registry.set_binary_overrides(
                binaries
                    .iter()
                    .map(|(kind, path)| (*kind, PathBuf::from(path))),
            );
        }
        let default_agent = profile.default_agent();
        if agent_registry.binary_override(default_agent).is_none()
            && !agent_binary.as_os_str().is_empty()
        {
            agent_registry.set_binary_override(default_agent, agent_binary.clone());
        }

        // Restore messages queued by the previous process. The access policy is
        // re-checked so a user removed from the allowlist cannot replay a
        // prompt, and a corrupt/expired file is treated as empty.
        let pending_store = PendingStore::new(paths.pending_file.clone());
        let loaded_pending = pending_store.load(chrono::Utc::now().timestamp_millis());
        let mut pending =
            PendingQueue::with_limits(DEBOUNCE, QueueLimits::per_scope(MAX_PENDING_PER_SCOPE));
        let mut restored_pending = 0usize;
        let mut restored_denied = 0usize;
        for (scope, messages) in loaded_pending.scopes {
            let kept: Vec<NormalizedMessage> = messages
                .into_iter()
                .filter(|message| {
                    if policy::allowed(&profile, message, bot_open_id.as_deref()) {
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
                path = %paths.pending_file.display(),
                restored = restored_pending,
                denied = restored_denied,
                expired = loaded_pending.stats.expired,
                invalid = loaded_pending.stats.invalid,
                corrupt = loaded_pending.stats.corrupt,
                "pending queue restored"
            );
        }

        let mut callback_auth = CallbackAuth::from_profile_and_app_secret(&profile, app_secret);
        if let Some(auth) = callback_auth.as_mut() {
            // Durable replay protection (TS `CallbackNonceStore`): load the
            // used/revoked nonces persisted by a previous run, then write
            // every acceptance through before verify returns.
            let loaded = auth.load_nonce_store(paths.callback_nonces_file.clone());
            tracing::info!(
                path = %paths.callback_nonces_file.display(),
                loaded,
                "callback nonce store ready"
            );
        }
        match callback_auth.as_ref() {
            Some(auth) => tracing::info!(
                key_versions = ?auth.key_versions(),
                "agent card callbacks enabled"
            ),
            None => tracing::info!(
                "agent card callbacks are disabled: no callback key configured \
                 (profile extra.callback.secret, {}, or the profile App Secret)",
                larkline_lark::callback::CALLBACK_SECRET_ENV
            ),
        }
        let live_profile = profile.clone();
        let run_limit = Arc::new(RunLimiter::new(profile.max_concurrent_runs()));
        tracing::info!(cap = run_limit.cap(), "global agent run concurrency cap");
        // The owner lookup reuses the bridge's tenant token cache. It stays
        // lazy: no request is made until an admin-gated command needs it.
        let owner = OwnerGate::new(Arc::new(RestOwnerSource::new(rest.clone())));
        // COT messages reuse the same tenant token cache as every other REST
        // call; the transport is injectable so tests stay offline.
        let cot_transport: Arc<dyn CotTransport> = Arc::new(CotClient::new(rest.clone()));
        let reaction_transport: Arc<dyn ReactionTransport> = Arc::new(rest.clone());
        let chat_provisioner: Arc<dyn larkline_lark::chat_provisioner::ChatProvisioner> = Arc::new(
            larkline_lark::chat_provisioner::RestChatProvisioner::new(rest.clone()),
        );
        let new_session_wizards = Arc::new(crate::new_session::NewSessionBroker::default());
        let tokens = Arc::new(CallbackTokens::new());
        let acp_interactions = Arc::new(AcpInteractions::new(
            Arc::clone(&transport),
            Arc::clone(&tokens),
            ACP_INTERACTION_TIMEOUT,
        ));

        Ok(Self {
            transport,
            rest,
            reaction_transport,
            profile,
            agent_binary,
            bot_open_id,
            bot_name,
            paths,
            tokens,
            acp_interactions,
            callback_auth,
            live_profile: StdMutex::new(live_profile),
            run_limit,
            owner,
            sessions: Mutex::new(sessions),
            workspaces: Mutex::new(workspaces),
            projects: Mutex::new(projects),
            scope_settings: Mutex::new(scope_settings),
            agent_registry,
            chat_provisioner,
            new_session_wizards,
            media,
            active: StdMutex::new(HashMap::new()),
            pending: StdMutex::new(pending),
            pending_wakeup: Notify::new(),
            pending_driver_started: AtomicBool::new(false),
            next_run_id: AtomicU64::new(1),
            run_generations: StdMutex::new(HashMap::new()),
            meeting: StdMutex::new(None),
            cot_transport,
            idle_timeout_unit: Duration::from_secs(60),
            card_safe_age: CARD_SAFE_AGE,
            pending_store,
            restored_pending: AtomicUsize::new(restored_pending),
            approval_timeout: DEFAULT_APPROVAL_TIMEOUT,
        })
    }

    /// Override the progress-card safe age.
    ///
    /// Production keeps the crate's 8.5-minute guard. This exists for the
    /// run-flow integration tests, which force a rollover without waiting the
    /// real interval; it is also the knob a tenant with a shorter CardKit
    /// lifetime should use.
    pub fn with_card_safe_age(mut self, safe_age: Duration) -> Self {
        self.card_safe_age = safe_age;
        self
    }

    /// Override the wall-clock length of one idle-timeout minute.
    ///
    /// Production keeps the default of 60 seconds. This exists for the
    /// run-flow integration tests: a `/timeout 1` scope override then expires
    /// after `unit` instead of after a real minute, while the rendered notice
    /// still reports the configured minutes.
    pub fn with_idle_timeout_unit(mut self, unit: Duration) -> Self {
        self.idle_timeout_unit = unit;
        self
    }

    /// Override how long an approval card waits for a decision.
    ///
    /// Production uses ten minutes; tests shorten it to exercise the automatic
    /// denial without waiting.
    pub fn with_approval_timeout(mut self, timeout: Duration) -> Self {
        self.approval_timeout = timeout;
        self.acp_interactions = Arc::new(AcpInteractions::new(
            Arc::clone(&self.transport),
            Arc::clone(&self.tokens),
            timeout,
        ));
        self
    }

    /// Override how long a pending ACP permission card waits before it is
    /// auto-rejected. Production uses five minutes.
    pub fn with_acp_interaction_timeout(mut self, timeout: Duration) -> Self {
        self.acp_interactions = Arc::new(AcpInteractions::new(
            Arc::clone(&self.transport),
            Arc::clone(&self.tokens),
            timeout,
        ));
        self
    }

    /// Shared ACP permission interaction broker (card callbacks/cleanup).
    pub fn acp_interactions(&self) -> Arc<AcpInteractions> {
        Arc::clone(&self.acp_interactions)
    }

    /// Replace the working-reaction transport.
    ///
    /// Production reuses the REST client created by [`Bridge::new`]; tests
    /// inject a no-op so a run never calls the reaction endpoints.
    pub fn with_reaction_transport(mut self, transport: Arc<dyn ReactionTransport>) -> Self {
        self.reaction_transport = transport;
        self
    }

    /// Authenticated REST client shared by comments, COT, meetings and the
    /// owner lookup. Comment runs also use it directly for in-thread replies.
    pub(crate) fn rest(&self) -> &RestClient {
        &self.rest
    }

    /// Replace the COT transport.
    ///
    /// Production uses the REST-backed [`CotClient`] created in
    /// [`Bridge::new`]; tests inject a fake so COT publishing never touches
    /// the network.
    pub fn with_cot_transport(mut self, transport: Arc<dyn CotTransport>) -> Self {
        self.cot_transport = transport;
        self
    }

    /// Replace the attachment downloader.
    ///
    /// Production uses the SDK-backed downloader created in [`Bridge::new`];
    /// tests inject a fake so the attachment path never touches the network.
    pub fn with_attachment_downloader(
        mut self,
        downloader: Arc<dyn larkline_lark::media::ResourceDownloader>,
    ) -> Self {
        self.media = self.media.with_downloader(downloader);
        self
    }

    /// Start the in-meeting agent (VC bot) manager.
    ///
    /// No-op (returns `false`) when `extra.meeting.enabled` is not set, when
    /// there is no Tokio runtime to host the poll task, or when a manager is
    /// already live (returns `true` then). The manager is stopped and its
    /// meetings are left by [`Bridge::stop_meeting`].
    pub fn start_meeting(self: &Arc<Self>) -> bool {
        let profile = self.live_profile();
        let config = meeting::config_from_profile(&profile);
        if !config.enabled {
            return false;
        }
        let mut slot = lock(&self.meeting);
        if slot.is_some() {
            return true;
        }
        if tokio::runtime::Handle::try_current().is_err() {
            tracing::warn!("no tokio runtime available to start the meeting manager");
            return false;
        }

        let api: Arc<dyn meeting::MeetingApi> =
            Arc::new(meeting::RestMeetingApi::new(self.rest().clone()));
        let host: Arc<dyn MeetingHost> = Arc::new(BridgeMeetingHost {
            bridge: Arc::downgrade(self),
        });
        // The CLI routes `vc.bot.*` frames off its long connection, so the push
        // lane is wired; `received` only moves once a frame actually arrives.
        let agent = AgentSettings {
            permissions: RunPermissions::from_profile(&profile),
            bot_open_id: self
                .bot_open_id
                .clone()
                .or_else(|| config.bot_open_id.clone()),
            bot_name: self.bot_name.clone().or_else(|| config.bot_name.clone()),
        };
        let manager = Arc::new(
            MeetingManager::new(config, agent, api, host)
                .with_run_limit(Arc::clone(&self.run_limit)),
        );
        manager.set_push_hooked(true, None);
        let handle = manager.start();
        tracing::info!(
            trigger = %manager.config().trigger,
            poll_interval_ms = manager.config().poll_interval_ms,
            "meeting agent started"
        );
        *slot = Some(MeetingRuntime { manager, handle });
        true
    }

    /// Stop the meeting manager and leave every meeting (5s budget).
    pub async fn stop_meeting(self: &Arc<Self>) {
        let runtime = lock(&self.meeting).take();
        let Some(runtime) = runtime else {
            return;
        };
        runtime.handle.stop();
        runtime.manager.interrupt_all();
        if tokio::time::timeout(Duration::from_secs(5), runtime.manager.leave_all())
            .await
            .is_err()
        {
            tracing::warn!("timed out leaving meetings on shutdown");
        }
    }

    /// The live meeting manager, when the capability is enabled and started.
    pub fn meeting_manager(&self) -> Option<Arc<MeetingManager>> {
        lock(&self.meeting)
            .as_ref()
            .map(|runtime| Arc::clone(&runtime.manager))
    }

    /// Route one `vc.bot.*` long-connection frame to the meeting manager.
    ///
    /// Called for `ChannelEvent::Unknown` payloads by the CLI event loop;
    /// returns `true` when the frame belonged to the in-meeting agent.
    pub fn handle_meeting_event(self: &Arc<Self>, raw: &Value) -> bool {
        let Some(manager) = self.meeting_manager() else {
            return false;
        };
        manager.handle_push(raw)
    }

    /// `/meeting …`: config check, admin gate, then the manager's command.
    pub(super) async fn handle_meeting_command(
        self: &Arc<Self>,
        message: &NormalizedMessage,
        args: &str,
    ) -> String {
        let profile = self.live_profile();
        let config = meeting::config_from_profile(&profile);
        if !config.enabled {
            return meeting::MEETING_DISABLED_REPLY.to_string();
        }
        let sender_id = message_sender_id(message);
        if !self.can_run_admin_command(sender_id).await {
            tracing::info!(command = "/meeting", "admin-deny");
            return meeting::MEETING_DENIED_REPLY.to_string();
        }
        if !self.start_meeting() {
            return meeting::MEETING_NOT_READY_REPLY.to_string();
        }
        let Some(manager) = self.meeting_manager() else {
            return meeting::MEETING_NOT_READY_REPLY.to_string();
        };
        let scope = scope_key(message);
        manager
            .handle_command_with_reply(
                args,
                sender_id,
                &message.chat_id,
                meeting::ImReplyTarget {
                    scope: Some(&scope),
                    parent_message_id: Some(&message.message_id),
                },
            )
            .await
    }

    pub fn sessions_path(&self) -> &std::path::Path {
        self.paths.sessions_file.as_path()
    }

    /// Resolved application paths (config/profile files) for command handlers.
    pub(crate) fn app_paths(&self) -> &AppPaths {
        &self.paths
    }

    /// Live workspace store. Commands mutate it through the store API so the
    /// change is persisted immediately; runs read the same store.
    pub(crate) fn workspace_store(&self) -> &Mutex<WorkspaceStore> {
        &self.workspaces
    }

    /// Saved project aliases store (projects.json).
    pub fn projects_store(&self) -> &Mutex<ProjectStore> {
        &self.projects
    }

    /// Per-scope session settings store (scope-settings.json).
    pub fn scope_settings_store(&self) -> &Mutex<ScopeSettingsStore> {
        &self.scope_settings
    }

    /// Shared agent registry: adapters and binary overrides used by every run
    /// flow (IM, comments, meetings).
    pub fn agent_registry(&self) -> &Arc<AgentRegistry> {
        &self.agent_registry
    }

    /// Replace the group-chat provisioner used by `/new` session creation.
    ///
    /// Production uses `RestChatProvisioner` over the bridge's REST client;
    /// tests inject a fake so no network call is made.
    pub fn with_chat_provisioner(
        mut self,
        provisioner: Arc<dyn larkline_lark::chat_provisioner::ChatProvisioner>,
    ) -> Self {
        self.chat_provisioner = provisioner;
        self
    }

    pub(crate) fn callback_tokens(&self) -> &CallbackTokens {
        self.tokens.as_ref()
    }

    pub(crate) fn chat_provisioner(
        &self,
    ) -> Arc<dyn larkline_lark::chat_provisioner::ChatProvisioner> {
        Arc::clone(&self.chat_provisioner)
    }

    pub(crate) fn new_session_broker(&self) -> &crate::new_session::NewSessionBroker {
        &self.new_session_wizards
    }

    /// Close every instantiated agent adapter. Called by the CLI on shutdown
    /// after the meeting manager has stopped.
    pub async fn shutdown_agents(&self) {
        self.acp_interactions.cancel_all().await;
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
    pub(crate) async fn owner_state(&self) -> owner::OwnerSnapshot {
        self.owner.snapshot().await
    }

    /// Shared global run limiter. Comment and meeting runs use this to take a
    /// slot with [`RunLimiter::acquire_within`].
    pub(crate) fn run_limiter(&self) -> &Arc<RunLimiter> {
        &self.run_limit
    }

    /// Current profile snapshot: the startup profile, replaced by
    /// [`Bridge::save_preference`] after `/config set` writes `config.json`.
    pub(crate) fn live_profile(&self) -> ProfileConfig {
        lock(&self.live_profile).clone()
    }

    /// Idle watchdog for a run scope, in minutes.
    ///
    /// The per-scope `/timeout` override (persisted in `sessions.json`) wins
    /// over the live profile's `preferences.runIdleTimeoutMinutes`. `0` from
    /// either source disables the watchdog. Resolved once per run, so a
    /// `/timeout` issued while a run is live applies from the next run —
    /// exactly like the TypeScript bridge, which computes `idleTimeoutMs` when
    /// the run starts.
    pub(super) async fn run_idle_timeout_minutes(&self, scope: &str) -> Option<u64> {
        let scope_override = self.sessions.lock().await.idle_timeout_minutes(scope);
        let preference = self
            .live_profile()
            .preferences
            .as_ref()
            .and_then(|preferences| preferences.run_idle_timeout_minutes);
        resolve_idle_timeout_minutes(scope_override, preference)
    }

    /// Resolve the runtime owner id for the profile's app, with the 30-minute
    /// cache from [`larkline_lark::owner`].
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
    pub(crate) async fn can_run_admin_command(&self, sender_id: &str) -> bool {
        let profile = self.live_profile();
        if owner::can_run_admin_command(&profile, None, sender_id) {
            return true;
        }
        let owner_id = self.runtime_owner_id(&profile).await;
        if owner::can_run_admin_command(&profile, owner_id.as_deref(), sender_id) {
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
        let config_file = self.paths.config_file.clone();
        let profile_name = self.paths.profile.clone();
        larkline_core::store::with_config_lock(&config_file, |root| {
            let profile = root
                .profiles
                .get_mut(&profile_name)
                .ok_or_else(|| CoreError::Message(format!("unknown profile: {profile_name}")))?;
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
        let root = larkline_core::store::load_root(&self.paths.config_file)
            .map_err(|err| err.to_string())?;
        let profile = root
            .as_ref()
            .and_then(|root| root.profile(&self.paths.profile))
            .cloned()
            .ok_or_else(|| {
                format!(
                    "{} 中没有 profile {}",
                    self.paths.config_file.display(),
                    self.paths.profile
                )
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

    pub async fn handle_message(self: &Arc<Self>, message: NormalizedMessage) {
        if !policy::allowed(&self.live_profile(), &message, self.bot_open_id.as_deref()) {
            return;
        }
        let text = message.text.trim().to_string();
        if text.is_empty() {
            return;
        }
        // Resolve once for command side effects; `scope_key` is pure, so the
        // command handlers can resolve the same scope from the same message.
        let scope = scope_key(&message);

        // `/meeting ask|notes` can run the agent for up to `RUN_TIMEOUT`. The
        // CLI awaits this handler before it can answer a WebSocket heartbeat,
        // so meeting commands are detached and send their own reply — the same
        // reason file-comment runs are spawned by the event loop.
        if is_meeting_command(&text) {
            self.discard_pending(&scope);
            let bridge = Arc::clone(self);
            let meeting_scope = scope.clone();
            tokio::spawn(async move {
                if let Some(reply) = bridge.handle_command(&message, &text).await
                    && !reply.is_empty()
                    && let Err(err) = reply::send_text(
                        &*bridge.transport,
                        &meeting_scope,
                        &message.chat_id,
                        Some(&message.message_id),
                        reply,
                    )
                    .await
                {
                    tracing::warn!(error = %err, "cannot send /meeting reply");
                }
            });
            return;
        }

        if let Some(reply) = self.handle_command(&message, &text).await {
            // Boundary/location commands bypass the debounce queue and drop
            // anything waiting for this scope (TS: `pending.cancel(scope)`).
            // Non-interrupting `/session show|model|effort` keep queued
            // messages because they neither interrupt the run nor reset its
            // context.
            let command = text.split_whitespace().next().unwrap_or_default();
            let args = text.get(command.len()..).unwrap_or_default().trim();
            if crate::commands::preserves_pending(command, args) {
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
            if reply.is_empty() {
                return;
            }
            // Topic scopes reply to the triggering message with
            // `reply_in_thread`; everything else stays a top-level send.
            if let Err(err) = reply::send_text(
                &*self.transport,
                &scope,
                &message.chat_id,
                Some(&message.message_id),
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

    /// Handle a cloud-doc file-comment event the SDK could not type.
    ///
    /// The event arrives as [`lark_channel::event::ChannelEvent::Unknown`] and
    /// keeps its full platform payload; parsing, gating, the agent run and the
    /// reply into the comment thread live in [`crate::comments`].
    ///
    /// Callers spawn this instead of awaiting it: an agent run may take up to
    /// `RUN_TIMEOUT`, and the event loop must stay free to acknowledge
    /// frames and answer heartbeats.
    pub async fn handle_comment_event(self: &Arc<Self>, raw: &Value) {
        crate::comments::handle_comment_mention(self, raw).await;
    }

    /// Queue a message for its scope and make sure the debounce driver runs.
    pub(crate) fn enqueue(self: &Arc<Self>, message: NormalizedMessage) {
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
    /// [`Bridge::new`] restores the messages eagerly (so `/ps` and `/status`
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
    pub(super) fn persist_pending(&self) {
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
    /// [`Bridge::enqueue`] it cannot race the 600ms driver timer.
    #[cfg(test)]
    pub(crate) fn queue_blocked_for_test(self: &Arc<Self>, message: NormalizedMessage) {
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
    pub(super) async fn pending_driver(self: Arc<Self>) {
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
        pending: &mut PendingQueue<NormalizedMessage>,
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
        let interactions = Arc::new(InteractionBroker {
            run_id: id,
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
    /// [`Bridge::active`], so `/stop` either sees the run and aborts it or sees
    /// nothing at all. The returned guard inside the task removes the entry on
    /// normal completion *and* on abort; the run future owns its global
    /// [`RunPermit`](crate::run_limit::RunPermit), so aborting also releases
    /// the slot and drops the agent child (`kill_on_drop`).
    ///
    /// Returns the task handle so the meeting manager can keep its own
    /// per-meeting abort map in sync (it aborts the same task).
    pub(crate) fn spawn_tracked<F>(self: &Arc<Self>, scope: &str, future: F) -> JoinHandle<()>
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
    pub(crate) fn finish_run(&self, scope: &str, id: u64) {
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
    /// Runs driven by [`Bridge::run_batch`] carry a [`RunInterrupt`]: the flag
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
    pub(crate) fn scope_generation(&self, scope: &str) -> u64 {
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
        self.sessions
            .lock()
            .await
            .clear(scope)
            .map_err(|err| err.to_string())
    }

    /// `/stop` and the card stop button: abort the run, drop its queued
    /// follow-up batch, and clear the block so the chat can be used again.
    ///
    /// Works for every run kind registered in [`Bridge::active`]: an IM batch
    /// under its chat/topic scope, a comment run under `comment:<hash>`, or a
    /// meeting run under `meeting:<id>`. The pending-queue cleanup is a no-op
    /// for scopes that have no queue.
    pub(crate) fn stop_scope(self: &Arc<Self>, scope: &str) -> (bool, usize) {
        // Holding the pending lock makes stop atomic with respect to a driver
        // that is registering a new batch (same lock order as `start_due_batch`).
        let mut pending = lock(&self.pending);
        let (stopped, cooperative) = self.request_stop(scope);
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
    pub(crate) fn is_scope_active(&self, scope: &str) -> bool {
        lock(&self.active)
            .get(scope)
            .is_some_and(|run| !run.abort.is_finished())
    }

    /// Fallback abort for `/stop meeting:<id>` when the mirror entry is gone.
    ///
    /// The meeting manager's own map is the authority for its runs; normally
    /// [`Bridge::stop_scope`] already aborted the mirrored task, but calling
    /// the manager keeps `/meeting stop` and `/stop meeting:<id>` consistent
    /// even if the two maps ever diverge.
    pub(super) fn interrupt_meeting_scope(&self, scope: &str) -> bool {
        let Some(meeting_id) = scope.strip_prefix("meeting:") else {
            return false;
        };
        self.meeting_manager()
            .is_some_and(|manager| manager.interrupt(meeting_id))
    }

    /// Drop the scope's queued batch (any handled command does this).
    pub(super) fn discard_pending(&self, scope: &str) -> usize {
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
