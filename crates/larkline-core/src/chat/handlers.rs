use super::*;

impl CoreRuntime {
    pub(super) async fn handle_command(
        self: &Arc<Self>,
        message: &InboundMessage,
        text: &str,
    ) -> Option<crate::commands::CommandOutcome> {
        let command = text.split_whitespace().next().unwrap_or_default();
        let args = text.get(command.len()..).unwrap_or_default().trim();
        // Commands must target exactly the scope the message belongs to: in a
        // topic group `/stop` aborts that topic's run and `/clear` clears that
        // topic's context, never a sibling topic's.
        let scope = scope_key(message);

        // Commands ported later live in `commands.rs`; it returns `None` for
        // everything still handled inline below (and for unknown slash text,
        // which keeps falling through to the agent).
        if let Some(outcome) = crate::commands::handle(self, message, command, args).await {
            if outcome.effect != crate::commands::CommandEffect::None {
                // Debug level: an access-list effect contains open ids.
                tracing::debug!(
                    command,
                    effect = ?outcome.effect,
                    "command changed bridge state"
                );
            }
            return Some(outcome);
        }

        let locale = self.localizer_for_scope(&scope).await;
        match command {
            "/stop" => {
                let target = args.trim();
                if target.is_empty() {
                    let (stopped, _dropped) = self.stop_scope(&scope);
                    return Some(crate::commands::CommandOutcome::reply(if stopped {
                        locale.t("chat.task.stopped", &[])
                    } else {
                        locale.t("chat.task.none_running", &[])
                    }));
                }
                // Explicit scopes are admin-only, matching the TypeScript
                // `handleStop` gate. They let a user abort a run that has no
                // chat scope: a cloud-doc comment run (`comment:<hash>`) or a
                // meeting run (`meeting:<id>`).
                if !self.can_run_admin_command(message_sender_id(message)).await {
                    tracing::info!(command = "/stop", target, "admin-deny");
                    return Some(crate::commands::CommandOutcome::reply(
                        locale.t(STOP_SCOPE_DENIED_KEY, &[]),
                    ));
                }
                let (stopped, _dropped) = self.stop_scope(target);
                // The meeting manager mirrors its runs in core's active map
                // but still owns its own map; synchronously clear it too so
                // `/stop meeting:<id>` and `/meeting stop` cannot race.
                let stopped = stopped || self.interrupt_external_scope(target);
                Some(crate::commands::CommandOutcome::reply(if stopped {
                    larkline_i18n::tr!(locale, "chat.stop.requested", target = target)
                } else {
                    larkline_i18n::tr!(locale, "chat.stop.not_found", target = target)
                }))
            }
            "/pwd" => Some(crate::commands::CommandOutcome::reply(
                self.handle_pwd(&scope, locale).await,
            )),
            "/status" => Some(crate::commands::CommandOutcome::reply(
                self.handle_status(&scope, locale).await,
            )),
            "/config" => Some(crate::commands::CommandOutcome::reply(
                self.handle_config(&scope, message, args, locale).await,
            )),
            "/help" => {
                let input = crate::commands::help::help_card_input(locale);
                let card = self.cards.help_card(&input);
                Some(
                    crate::commands::CommandOutcome::reply(
                        locale.t(crate::commands::help::HELP_FALLBACK_KEY, &[]),
                    )
                    .with_card(card),
                )
            }
            _ => None,
        }
    }

    /// `/pwd`: the effective cwd for this scope (project/ScopeSettings/
    /// legacy workspace/profile default all resolved through one path).
    pub(super) async fn handle_pwd(&self, scope: &str, locale: larkline_i18n::Localizer) -> String {
        let settings = self.resolve_effective_settings(scope, false).await;
        larkline_i18n::tr!(locale, "chat.pwd.current", cwd = settings.cwd.display())
    }

    /// `/status`: effective project/agent/model/effort plus profile/app/cwd/
    /// reply-mode/agent-context/active-scope summary.
    pub(super) async fn handle_status(
        &self,
        scope: &str,
        locale: larkline_i18n::Localizer,
    ) -> String {
        let settings = self.resolve_effective_settings(scope, false).await;
        let cwd_str = settings.cwd.to_string_lossy().into_owned();
        let resume = self
            .sessions
            .resume_for_agent(scope, settings.agent, &cwd_str)
            .await
            .ok()
            .flatten();
        let availability = self.agent_registry().availability(settings.agent).await;
        let capabilities = crate::commands::session::capabilities_with_snapshot(
            self,
            scope,
            settings.agent,
            settings.cwd.as_path(),
            locale,
        )
        .await;
        let snapshot = self
            .agent_registry()
            .runtime_snapshot(
                settings.agent,
                Some(settings.cwd.as_path()),
                resume.as_deref(),
            )
            .await;
        let agent_binary = if availability.available {
            availability
                .binary
                .as_deref()
                .map(|path| path.display().to_string())
                .unwrap_or_else(|| locale.t("chat.common.default", &[]))
        } else {
            larkline_i18n::tr!(
                locale,
                "chat.status.agent_binary_missing",
                reason = availability.reason.as_deref().unwrap_or("unavailable")
            )
        };
        let agent_version = snapshot
            .version
            .clone()
            .unwrap_or_else(|| locale.t("chat.status.not_probed", &[]));
        let runtime = crate::commands::runtime_status_label(locale, snapshot.runtime_started);
        let model_options =
            larkline_kernel::domain::capabilities::format_options(&capabilities.models, locale);
        let effort_options =
            larkline_kernel::domain::capabilities::format_options(&capabilities.efforts, locale);
        let runtime_config = crate::commands::runtime_config_label(locale, &snapshot);
        let config_options = crate::commands::config_options_label(locale, &snapshot);

        let profile = self.live_profile();
        let app = profile.app();
        let app_id = app
            .map(|app| app.id.as_str().to_string())
            .unwrap_or_else(|| locale.t("chat.common.not_configured", &[]));
        let tenant = app
            .map(|app| tenant_label(app.tenant).to_string())
            .unwrap_or_else(|| locale.t("chat.common.not_configured", &[]));
        let session = match resume {
            Some(id) => larkline_i18n::tr!(
                locale,
                "chat.status.resumable",
                short = id.chars().take(8).collect::<String>()
            ),
            None => locale.t("chat.status.not_resumable", &[]),
        };
        // Expose every live run scope, including the comment / meeting scopes
        // that `/stop <scope>` can target. Without this, those ids would be
        // impossible to discover from IM.
        let active_scopes = self.active_scope_list();
        let active_run = self.is_scope_active(scope);
        let active_scopes = if active_scopes.is_empty() {
            locale.t("chat.common.none", &[])
        } else {
            active_scopes.join(", ")
        };
        let enabled_agents = profile
            .enabled_agents()
            .iter()
            .map(|agent| agent.display_name())
            .collect::<Vec<_>>()
            .join(", ");
        let default_agent = profile.default_agent();

        let project_context = crate::commands::coding::project::project_status_lines(&settings.cwd)
            .await
            .join("\n");
        let model = settings
            .model
            .clone()
            .unwrap_or_else(|| locale.t("chat.common.use_default", &[]));
        let effort = settings
            .effort
            .clone()
            .unwrap_or_else(|| locale.t("chat.common.use_default", &[]));
        let project = settings
            .project_name
            .clone()
            .unwrap_or_else(|| locale.t("chat.common.not_set", &[]));
        let default_model = profile
            .default_model()
            .map(str::to_string)
            .unwrap_or_else(|| locale.t("chat.common.use_default", &[]));
        let default_effort = profile
            .default_effort()
            .map(str::to_string)
            .unwrap_or_else(|| locale.t("chat.common.use_default", &[]));
        larkline_i18n::tr!(
            locale,
            "chat.status.template",
            profile = self.profile_name,
            agent = settings.agent.display_name(),
            model = model,
            effort = effort,
            project = project,
            default_agent = default_agent.display_name(),
            default_model = default_model,
            default_effort = default_effort,
            enabled_agents = enabled_agents,
            agent_binary = agent_binary,
            agent_version = agent_version,
            runtime = runtime,
            model_options = model_options,
            effort_options = effort_options,
            runtime_config = runtime_config,
            config_options = config_options,
            app_id = app_id,
            tenant = tenant,
            cwd = settings.cwd.display(),
            reply_mode = reply_mode_label(profile.message_reply()),
            session = session,
            active_run = if active_run { "yes" } else { "no" },
            active_scopes = active_scopes,
            project_context = project_context
        )
    }

    /// `/config` and `/config set <key> <value>`.
    ///
    /// The TypeScript command opens a CardKit form with every preference; the
    /// Rust bridge implements the text subset the run flow consumes. Reads are
    /// open to any user the message policy already admitted. Writes reuse the
    /// `/meeting` admin gate: `access.admins`, the legacy `access.allowed_users`
    /// fallback while the admin list is empty, or the runtime app owner
    /// resolved by [`crate::chat::owner`]. A denied gate never writes; an allowed one
    /// persists to the root config and reloads the live profile (including the
    /// run limiter when `maxConcurrentRuns` changed).
    pub(super) async fn handle_config(
        &self,
        scope: &str,
        message: &InboundMessage,
        args: &str,
        locale: larkline_i18n::Localizer,
    ) -> String {
        let mut words = args.split_whitespace();
        match words.next() {
            None => self.render_config(locale),
            Some("set") => {
                let key = words.next().unwrap_or_default();
                let value = words.next().unwrap_or_default();
                if words.next().is_some() {
                    return locale.t(crate::commands::CONFIG_USAGE_KEY, &[]);
                }
                let edit = match parse_config_set(key, value, locale) {
                    Ok(edit) => edit,
                    Err(reply) => return reply,
                };
                let sender_id = message_sender_id(message);
                if !self.can_run_admin_command(sender_id).await {
                    tracing::info!(command = "/config set", key, "admin-deny");
                    return locale.t(CONFIG_DENIED_KEY, &[]);
                }
                match self.save_preference(edit, locale) {
                    Ok(()) => {
                        let reply_locale = self.localizer_for_scope(scope).await;
                        larkline_i18n::tr!(
                            reply_locale,
                            "chat.config.saved",
                            key = key,
                            value = value
                        )
                    }
                    Err(err) => larkline_i18n::tr!(locale, "chat.config.save_failed", error = err),
                }
            }
            Some(_) => locale.t(crate::commands::CONFIG_USAGE_KEY, &[]),
        }
    }

    /// `/config` reply body.
    pub(super) fn render_config(&self, locale: larkline_i18n::Localizer) -> String {
        let profile = self.live_profile();
        let usage = locale.t(crate::commands::CONFIG_USAGE_KEY, &[]);
        larkline_i18n::tr!(
            locale,
            "chat.config.template",
            profile = self.profile_name,
            message_reply = reply_mode_label(profile.message_reply()),
            show_tool_calls = profile.show_tool_calls(),
            max_concurrent_runs = profile.max_concurrent_runs(),
            display_locale = profile.display_locale().code(),
            usage = usage
        )
    }
}
