use super::*;

impl CoreRuntime {
    /// Effective cwd for a run, creating the directory when needed.
    ///
    /// A `/cd` target that cannot be created (deleted, permissions, replaced
    /// by a file) is reported and the profile default is used instead, so the
    /// run still has a chance to start. Comment runs pass their document
    /// scope as the key, so the same rules apply per document; IM runs pass
    /// the session scope (chat id or `chatId:threadId`).
    #[allow(dead_code)]
    pub(crate) async fn workspace_cwd(&self, scope: &str) -> PathBuf {
        let cwd = match self.workspaces.cwd_for(scope).await {
            Some(cwd) => Some(cwd),
            None => self.workspaces.default_dir().await,
        }
        .map(PathBuf::from)
        .unwrap_or_else(|| self.default_workspace_dir.clone());
        self.ensure_run_cwd(cwd).await
    }

    /// Ensure a resolved run cwd exists, falling back to the workspace default
    /// when it cannot be created (deleted, permissions, replaced by a file).
    pub(crate) async fn ensure_run_cwd(&self, cwd: PathBuf) -> PathBuf {
        match fs::create_dir_all(&cwd).and_then(|_| {
            let canonical = fs::canonicalize(&cwd)?;
            let metadata = fs::metadata(&canonical)?;
            if metadata.is_dir() {
                Ok(canonical)
            } else {
                Err(std::io::Error::other("workspace path is not a directory"))
            }
        }) {
            Ok(canonical) => canonical,
            Err(err) => {
                tracing::warn!(
                    cwd = %cwd.display(),
                    error = %err,
                    "cannot create workspace; falling back to the default"
                );
                let default = self
                    .workspaces
                    .default_dir()
                    .await
                    .map(PathBuf::from)
                    .unwrap_or_else(|| self.default_workspace_dir.clone());
                if cwd != default
                    && let Err(err) = fs::create_dir_all(&default)
                {
                    tracing::warn!(
                        cwd = %default.display(),
                        error = %err,
                        "cannot create the default workspace"
                    );
                }
                default
            }
        }
    }

    /// Resolve effective settings for `scope` against a specific profile
    /// snapshot and the bridge's shared stores.
    pub async fn resolve_effective_settings_with_profile(
        &self,
        profile: &ProfileConfig,
        scope: &str,
        headless: bool,
    ) -> EffectiveSessionSettings {
        let settings = crate::settings::resolve_effective_settings(
            profile,
            scope,
            headless,
            &self.default_workspace_dir,
            &*self.workspaces,
            &*self.projects,
            &*self.scope_settings,
        )
        .await;
        for notice in &settings.notices {
            tracing::warn!(
                scope,
                headless,
                notice = %notice,
                "effective session settings fell back to a default"
            );
        }
        settings
    }

    /// Resolve effective settings for `scope` from the current live profile.
    pub async fn resolve_effective_settings(
        &self,
        scope: &str,
        headless: bool,
    ) -> EffectiveSessionSettings {
        let profile = self.live_profile();
        self.resolve_effective_settings_with_profile(&profile, scope, headless)
            .await
    }

    /// Headless settings (comments/meetings): robot defaults, ignoring
    /// interactive scope overrides, with the run cwd prepared on disk.
    pub async fn resolve_headless_settings(&self, scope: &str) -> EffectiveSessionSettings {
        let mut settings = self.resolve_effective_settings(scope, true).await;
        settings.cwd = self.ensure_run_cwd(settings.cwd).await;
        settings
    }

    /// Resumable session id for a run scope bound to `agent` and `cwd`.
    pub async fn resume_scope_session(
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

    /// Persist a run's session only while its scope generation is current.
    ///
    /// `/clear`, `/cd`, `/session project|agent`, `/ws use` and `/resume` bump
    /// the generation so a run that was already streaming when the user reset
    /// the context cannot write it back afterwards. The session is bound to the
    /// effective `agent` and `cwd`, so another agent never resumes it. Returns
    /// whether the session was saved.
    pub(crate) async fn save_scope_session_if_current(
        &self,
        scope: &str,
        agent: ProviderId,
        session_key: &str,
        cwd: &str,
        generation: u64,
    ) -> bool {
        if self.scope_generation(scope) != generation {
            tracing::info!(
                scope,
                generation,
                current = self.scope_generation(scope),
                "dropping a session save from a run superseded by a session reset"
            );
            return false;
        }
        if let Err(err) = self
            .sessions
            .set_agent(scope, agent, session_key, cwd)
            .await
        {
            tracing::warn!(error = %err, "cannot persist session");
            return false;
        }
        true
    }
}
