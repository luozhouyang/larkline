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

        match command {
            "/stop" => {
                let target = args.trim();
                if target.is_empty() {
                    let (stopped, _dropped) = self.stop_scope(&scope);
                    return Some(crate::commands::CommandOutcome::reply(if stopped {
                        "已停止当前任务。".to_string()
                    } else {
                        "当前没有正在运行的任务。".to_string()
                    }));
                }
                // Explicit scopes are admin-only, matching the TypeScript
                // `handleStop` gate. They let a user abort a run that has no
                // chat scope: a cloud-doc comment run (`comment:<hash>`) or a
                // meeting run (`meeting:<id>`).
                if !self.can_run_admin_command(message_sender_id(message)).await {
                    tracing::info!(command = "/stop", target, "admin-deny");
                    return Some(crate::commands::CommandOutcome::reply(
                        STOP_SCOPE_DENIED_REPLY.to_string(),
                    ));
                }
                let (stopped, _dropped) = self.stop_scope(target);
                // The meeting manager mirrors its runs in core's active map
                // but still owns its own map; synchronously clear it too so
                // `/stop meeting:<id>` and `/meeting stop` cannot race.
                let stopped = stopped || self.interrupt_external_scope(target);
                Some(crate::commands::CommandOutcome::reply(if stopped {
                    format!("已请求停止 `{target}`。")
                } else {
                    format!("未找到正在运行的任务：`{target}`。")
                }))
            }
            "/pwd" => Some(crate::commands::CommandOutcome::reply(
                self.handle_pwd(&scope).await,
            )),
            "/status" => Some(crate::commands::CommandOutcome::reply(
                self.handle_status(&scope).await,
            )),
            "/config" => Some(crate::commands::CommandOutcome::reply(
                self.handle_config(message, args).await,
            )),
            "/help" => {
                let locale = self.localizer_for_scope(&scope).await;
                let input = crate::commands::help::help_card_input(locale);
                let card = self.cards.help_card(&input);
                Some(
                    crate::commands::CommandOutcome::reply(crate::commands::help::HELP_FALLBACK)
                        .with_card(card),
                )
            }
            _ => None,
        }
    }

    /// `/pwd`: the effective cwd for this scope (project/ScopeSettings/
    /// legacy workspace/profile default all resolved through one path).
    pub(super) async fn handle_pwd(&self, scope: &str) -> String {
        let settings = self.resolve_effective_settings(scope, false).await;
        format!("当前 cwd：{}", settings.cwd.display())
    }

    /// `/status`: effective project/agent/model/effort plus profile/app/cwd/
    /// reply-mode/agent-context/active-scope summary.
    pub(super) async fn handle_status(&self, scope: &str) -> String {
        let settings = self.resolve_effective_settings(scope, false).await;
        let cwd_str = settings.cwd.to_string_lossy().into_owned();
        let resume = self
            .sessions
            .resume_for_agent(scope, settings.agent, &cwd_str)
            .await
            .ok()
            .flatten();
        let availability = self.agent_registry().availability(settings.agent).await;
        let capabilities = self
            .agent_registry()
            .capabilities(settings.agent, Some(settings.cwd.as_path()))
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
                .unwrap_or_else(|| "(default)".to_string())
        } else {
            format!(
                "(missing) {}",
                availability.reason.as_deref().unwrap_or("unavailable")
            )
        };
        let agent_version = snapshot
            .version
            .clone()
            .unwrap_or_else(|| "未探测".to_string());
        let runtime = crate::commands::runtime_status_label(snapshot.runtime_started);
        let model_options =
            larkline_kernel::domain::capabilities::format_options(&capabilities.models);
        let effort_options =
            larkline_kernel::domain::capabilities::format_options(&capabilities.efforts);
        let runtime_config = crate::commands::runtime_config_label(&snapshot);
        let config_options = crate::commands::config_options_label(&snapshot);

        let profile = self.live_profile();
        let app = profile.app();
        let app_id = app.map(|app| app.id.as_str()).unwrap_or("(未配置)");
        let tenant = app
            .map(|app| tenant_label(app.tenant))
            .unwrap_or("(未配置)");
        let session = match resume {
            Some(id) => format!("可恢复（{}…）", id.chars().take(8).collect::<String>()),
            None => "不可恢复（当前 cwd/agent 下没有会话）".to_string(),
        };
        // Expose every live run scope, including the comment / meeting scopes
        // that `/stop <scope>` can target. Without this, those ids would be
        // impossible to discover from IM.
        let active_scopes = self.active_scope_list();
        let active_run = self.is_scope_active(scope);
        let active_scopes = if active_scopes.is_empty() {
            "(无)".to_string()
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
        format!(
            "📊 当前状态\n\
             profile: {}\n\
             agent: {}\n\
             model: {}\n\
             effort: {}\n\
             project: {}\n\
             bot defaults: agent {} / model {} / effort {}\n\
             available agents: {enabled_agents}\n\
             agent binary: {agent_binary}\n\
             agent version: {agent_version}\n\
             runtime: {runtime}\n\
             model options: {model_options}\n\
             effort options: {effort_options}\n\
             runtime config: {runtime_config}\n\
             config options: {config_options}\n\
             app id: {app_id}\n\
             tenant: {tenant}\n\
             cwd: {}\n\
             reply mode: {}\n\
             session: {session}\n\
             active run: {}\n\
             active scopes: {active_scopes}\n\
             {project_context}",
            self.profile_name,
            settings.agent.display_name(),
            settings.model.as_deref().unwrap_or("跟随默认"),
            settings.effort.as_deref().unwrap_or("跟随默认"),
            settings.project_name.as_deref().unwrap_or("(未设置)"),
            default_agent.display_name(),
            profile.default_model().unwrap_or("跟随默认"),
            profile.default_effort().unwrap_or("跟随默认"),
            settings.cwd.display(),
            reply_mode_label(profile.message_reply()),
            if active_run { "yes" } else { "no" },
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
    pub(super) async fn handle_config(&self, message: &InboundMessage, args: &str) -> String {
        let mut words = args.split_whitespace();
        match words.next() {
            None => self.render_config(),
            Some("set") => {
                let key = words.next().unwrap_or_default();
                let value = words.next().unwrap_or_default();
                if words.next().is_some() {
                    return CONFIG_USAGE.to_string();
                }
                let edit = match parse_config_set(key, value) {
                    Ok(edit) => edit,
                    Err(reply) => return reply,
                };
                let sender_id = message_sender_id(message);
                if !self.can_run_admin_command(sender_id).await {
                    tracing::info!(command = "/config set", key, "admin-deny");
                    return CONFIG_DENIED_REPLY.to_string();
                }
                match self.save_preference(edit) {
                    Ok(()) => format!("✓ 已保存 {key} = {value}（已立即生效）"),
                    Err(err) => format!("保存配置失败：{err}"),
                }
            }
            Some(_) => CONFIG_USAGE.to_string(),
        }
    }

    /// `/config` reply body.
    pub(super) fn render_config(&self) -> String {
        let profile = self.live_profile();
        format!(
            "⚙️ 当前配置（profile: {}）\n\
             messageReply: {}\n\
             showToolCalls: {}\n\
             maxConcurrentRuns: {}\n\
             displayLocale: {}\n\n\
             {CONFIG_USAGE}",
            self.profile_name,
            reply_mode_label(profile.message_reply()),
            profile.show_tool_calls(),
            profile.max_concurrent_runs(),
            profile.display_locale().code(),
        )
    }
}
