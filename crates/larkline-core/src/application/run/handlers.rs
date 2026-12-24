use super::*;

impl CoreRuntime {
    pub(super) async fn handle_command(
        self: &Arc<Self>,
        message: &InboundMessage,
        text: &str,
    ) -> Option<crate::application::commands::CommandOutcome> {
        let command = text.split_whitespace().next().unwrap_or_default();
        let args = text.get(command.len()..).unwrap_or_default().trim();
        // Commands must target exactly the scope the message belongs to: in a
        // topic group `/stop` aborts that topic's run and `/clear` clears that
        // topic's context, never a sibling topic's.
        let scope = scope_key(message);

        // Commands ported later live in `commands.rs`; it returns `None` for
        // everything still handled inline below (and for unknown slash text,
        // which keeps falling through to the agent).
        if let Some(outcome) =
            crate::application::commands::handle(self, message, command, args).await
        {
            if outcome.effect != crate::application::commands::CommandEffect::None {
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
                    return Some(crate::application::commands::CommandOutcome::reply(
                        if stopped {
                            "已停止当前任务。".to_string()
                        } else {
                            "当前没有正在运行的任务。".to_string()
                        },
                    ));
                }
                // Explicit scopes are admin-only, matching the TypeScript
                // `handleStop` gate. They let a user abort a run that has no
                // chat scope: a cloud-doc comment run (`comment:<hash>`) or a
                // meeting run (`meeting:<id>`).
                if !self.can_run_admin_command(message_sender_id(message)).await {
                    tracing::info!(command = "/stop", target, "admin-deny");
                    return Some(crate::application::commands::CommandOutcome::reply(
                        STOP_SCOPE_DENIED_REPLY.to_string(),
                    ));
                }
                let (stopped, _dropped) = self.stop_scope(target);
                // The meeting manager mirrors its runs in core's active map
                // but still owns its own map; synchronously clear it too so
                // `/stop meeting:<id>` and `/meeting stop` cannot race.
                let stopped = stopped || self.interrupt_external_scope(target);
                Some(crate::application::commands::CommandOutcome::reply(
                    if stopped {
                        format!("已请求停止 `{target}`。")
                    } else {
                        format!("未找到正在运行的任务：`{target}`。")
                    },
                ))
            }
            "/pwd" => Some(crate::application::commands::CommandOutcome::reply(
                self.handle_pwd(&scope).await,
            )),
            "/status" => Some(crate::application::commands::CommandOutcome::reply(
                self.handle_status(&scope).await,
            )),
            "/config" => Some(crate::application::commands::CommandOutcome::reply(
                self.handle_config(message, args).await,
            )),
            "/help" => Some(crate::application::commands::CommandOutcome::reply(
                "可用命令：\n\
                 /new [群名] [--project <项目名|路径>] [--agent <claude|codex|opencode|pi|omp>] [--model <模型>] [--effort <思考强度>] 新建会话（创建新群聊；无参数打开向导）\n\
                 /new chat [群名] 兼容别名（已迁移，等价于 /new，提示使用 /new）\n\
                 /clear 或 /reset 中断当前任务并清空上下文（保留会话设置、项目与 timeout）\n\
                 /session [show|project <名称|路径>|agent <claude|codex|opencode|pi|omp>|model <模型|default>|effort <思考强度|default>] 查看/修改当前会话设置（修改需管理员；project/agent 会重置 session）\n\
                 /cd <绝对路径|~/子路径> 切换工作目录（需管理员，会重置 session，保留 agent/model/effort）\n\
                 /pwd 显示当前工作目录\n\
                 /ws [list|save <name>|use <name>|remove <name>] 命名工作目录/项目别名（/work 同义，需管理员）\n\
                 /resume [use <session-id>] 查看/恢复会话\n\
                 /task [goal|list|show <id>|cancel <id>|retry <id>] 后台子任务/多 agent 编排\n\
                 /diff 查看当前 Git diff 摘要\n\
                 /project 查看项目上下文（分支、变更、构建命令）\n\
                 /test|/build|/lint 后台运行项目测试/构建/检查\n\
                 /pr [create [title]|view] GitHub PR 操作\n\
                 /ci 查看当前 PR CI 状态\n\
                 /agent [list|show|capabilities|use <provider>] 查看或切换当前会话 Provider（use 需管理员）\n\
                 /timeout [<1-120>|off|default] 当前 session 探活（指定 comment scope 需管理员）\n\
                 /status 显示当前状态\n\
                 /config 查看/修改机器人级回复偏好（修改需管理员）\n\
                 /doctor 自检（需管理员）\n\
                 /account 当前应用（需管理员）\n\
                 /ps 运行/队列状态（需管理员）\n\
                 /exit 关闭 bot 的 CLI 指引（需管理员）\n\
                 /reconnect 重连指引（需管理员）\n\
                 /doc 云文档评论说明\n\
                 /invite user|admin|group 维护访问名单（需管理员）\n\
                 /remove user|admin|group 维护访问名单（需管理员）\n\
                 /stop 中断当前任务\n\
                 /stop <scope> 中断指定运行（如 comment:… / meeting:…，需管理员）\n\
                 /meeting 会议智能体（入会/离会/纪要，需管理员）\n\
                 /help 显示帮助\n\
                 OpenCode 说明：需安装支持 `opencode acp --help` 的 OpenCode；provider 登录需在终端执行 `opencode auth login`（飞书内无法完成）。\n\
                 OpenCode 的模型/思考强度来自当前项目 configOptions（首次运行后缓存，/session model|effort 与 /new 校验使用动态列表）。\n\
                 同名斜杠命令：与 larkline 命令同名的 `/...` 会被 larkline 优先处理，无法调用 OpenCode 同名命令或 skill；其他 `/` 开头消息会透传给 OpenCode。"
                    .to_string(),
            )),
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
        let runtime = crate::application::commands::runtime_status_label(snapshot.runtime_started);
        let model_options = crate::domain::capabilities::format_options(&capabilities.models);
        let effort_options = crate::domain::capabilities::format_options(&capabilities.efforts);
        let runtime_config = crate::application::commands::runtime_config_label(&snapshot);
        let config_options = crate::application::commands::config_options_label(&snapshot);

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

        let project_context =
            crate::application::commands::dev::project_status_lines(&settings.cwd)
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
    /// resolved by [`crate::application::owner`]. A denied gate never writes; an allowed one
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
             maxConcurrentRuns: {}\n\n\
             {CONFIG_USAGE}",
            self.profile_name,
            reply_mode_label(profile.message_reply()),
            profile.show_tool_calls(),
            profile.max_concurrent_runs(),
        )
    }

    /// Active run id for a scope (used by integration test harnesses to build
    /// real permission card callbacks without scraping rendered cards).
    #[doc(hidden)]
    pub fn active_run_id_for_scope(&self, scope: &str) -> Option<u64> {
        lock(&self.active).get(scope).map(|run| run.id)
    }

    /// Sign a bridge callback action for the given scope.
    #[doc(hidden)]
    pub fn callback_token_for(&self, scope: &str, action: &str) -> String {
        self.tokens.sign(scope, action)
    }

    /// Handle a click on a card button.
    ///
    /// Two contracts are served:
    ///
    /// * **bridge-rendered buttons** (`action` + `scope` + process-local
    ///   `token`), notably the stop button: the click aborts the run and drops
    ///   the batch queued while it was live;
    /// * **agent-rendered callbacks** (`__bridge_cb: true` + a v1
    ///   `bridge_token`): after verification the markers are stripped and the
    ///   rest of the value is queued as a `[card-click] {…}` message in the
    ///   same chat scope, so the agent resumes its session with the click as a
    ///   follow-up user message.
    ///
    /// Returns a short user-facing status when the bridge handled the click
    /// itself; `None` for forwarded callbacks (the agent replies) and for
    /// foreign clicks.
    pub async fn handle_card_action(self: &Arc<Self>, action: &CardActionEvent) -> Option<String> {
        let raw_name = action.action.raw.get("name").and_then(Value::as_str);
        if raw_name == Some(crate::application::new_session::NEW_SESSION_FORM_NEXT_BUTTON)
            && action
                .action
                .value
                .get("action")
                .and_then(Value::as_str)
                .is_none()
        {
            let clicker = action.operator.open_id.as_deref().unwrap_or_default();
            return self
                .handle_new_session_form_submit(
                    raw_name.unwrap_or_default(),
                    action.action.form_value.as_ref(),
                    action.card_context.as_ref(),
                    clicker,
                )
                .await;
        }
        let value = action.action.value.as_object()?;
        if value.get(BRIDGE_CALLBACK_MARKER).and_then(Value::as_bool) != Some(true) {
            return None;
        }

        if value.get(BRIDGE_TOKEN_FIELD).is_none()
            && let Some(action_name) = value.get("action").and_then(Value::as_str)
            && crate::application::new_session::is_new_session_action(action_name)
        {
            let clicker = action.operator.open_id.as_deref().unwrap_or_default();
            return self
                .handle_new_session_callback_with_form(
                    &action.action.value,
                    action.action.form_value.as_ref(),
                    action.card_context.as_ref(),
                    clicker,
                )
                .await;
        }

        // Agent-rendered callbacks carry a v1 bridge token and are forwarded
        // to the agent as a synthetic user message.
        if value.get(BRIDGE_TOKEN_FIELD).is_some() {
            return self.handle_agent_callback(action, value).await;
        }

        let (Some(action_name), Some(scope)) = (
            value.get("action").and_then(Value::as_str),
            value.get("scope").and_then(Value::as_str),
        ) else {
            return None;
        };
        if let Some(clicked_chat) = action
            .card_context
            .as_ref()
            .and_then(|context| context.open_chat_id.as_deref())
            .filter(|chat| !chat.is_empty())
            && !scope_belongs_to_chat(scope, clicked_chat)
        {
            tracing::warn!(
                scope,
                clicked_chat,
                "rejected card callback clicked from another chat"
            );
            return Some("操作已失效，请重新发起。".to_string());
        }
        let token = value
            .get("token")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if !self.tokens.verify(scope, action_name, token) {
            tracing::warn!(scope, action_name, "rejected card callback with bad token");
            return Some("操作已失效，请重新发起。".to_string());
        }
        match action_name {
            "stop" => {
                let (stopped, _dropped) = self.stop_scope(scope);
                Some(if stopped {
                    "已停止当前任务。".to_string()
                } else {
                    "当前没有正在运行的任务。".to_string()
                })
            }
            name if name.starts_with("task_") || name == "tool_stop" => {
                crate::application::commands::dev::handle_card_action(self, scope, name, value)
                    .await
            }
            name if name == "resume_page" || name == "resume_use" => {
                crate::application::commands::handle_resume_card_action(
                    self,
                    scope,
                    name,
                    value,
                    action.card_context.as_ref(),
                )
                .await
            }
            name if larkline_kernel::domain::interaction::is_permission_action(name) => {
                let clicker = action.operator.open_id.as_deref().unwrap_or_default();
                self.handle_permission_action(scope, name, value, clicker)
                    .await
            }
            name if larkline_kernel::domain::interaction::is_question_action(name) => {
                let clicker = action.operator.open_id.as_deref().unwrap_or_default();
                self.handle_question_action(
                    scope,
                    name,
                    value,
                    action.action.form_value.as_ref(),
                    clicker,
                )
                .await
            }
            _ => None,
        }
    }

    /// Resolve a unified permission interaction atomically and deliver the
    /// decision to the active run.
    pub(super) async fn handle_permission_action(
        &self,
        scope: &str,
        action_name: &str,
        value: &serde_json::Map<String, Value>,
        clicker: &str,
    ) -> Option<String> {
        use larkline_kernel::domain::InteractionId;
        use larkline_kernel::domain::interaction::{InteractionPayload, parse_permission_action};

        let parsed = parse_permission_action(action_name)?;
        let payload_request = value.get("request_id").and_then(Value::as_str)?;
        let payload_operator = value.get("operator").and_then(Value::as_str)?;
        let payload_run = value.get("run_id").and_then(Value::as_u64)?;
        let payload_option = value.get("option_index").and_then(Value::as_u64)? as usize;
        if parsed.request_id != payload_request
            || parsed.operator != payload_operator
            || parsed.run_id != payload_run
            || parsed.option_index != payload_option
        {
            return Some("操作已失效，请重新发起。".to_string());
        }
        if clicker != parsed.operator {
            return Some("只有发起本次任务的人可以处理授权。".to_string());
        }
        let broker = {
            let active = lock(&self.active);
            active
                .get(scope)
                .filter(|run| run.id == parsed.run_id)
                .and_then(|run| run.interactions.clone())
        };
        let Some(broker) = broker else {
            return Some("该授权请求已失效。".to_string());
        };
        if broker.operator != parsed.operator {
            return Some("只有发起本次任务的人可以处理授权。".to_string());
        }
        let id = InteractionId::new(parsed.request_id);
        let pending = self.permissions.get_interaction(&id).await.ok().flatten()?;
        let InteractionPayload::Permission(request) = pending.payload else {
            return Some("操作类型不匹配。".to_string());
        };
        let option = request.options.get(parsed.option_index)?;
        let decision = crate::application::permissions::decision_for_option(option);
        let provider_option_id = crate::application::permissions::provider_option_id_for(option);
        let resolution = self
            .permissions
            .resolve_permission(&id, clicker, decision, Some(&provider_option_id))
            .await
            .ok()?;
        if !resolution.applied {
            return Some("该授权请求已失效或已处理。".to_string());
        }
        if broker
            .tx
            .send(InteractionDecision::Permission {
                request_id: parsed.request_id.to_string(),
                decision: resolution.decision,
                provider_option_id: resolution.provider_option_id,
                by: clicker.to_string(),
            })
            .is_err()
        {
            return Some("该授权请求已失效。".to_string());
        }
        Some("已收到你的选择。".to_string())
    }

    /// Forward a unified question option/submit click to the active run.
    pub(super) async fn handle_question_action(
        &self,
        scope: &str,
        action_name: &str,
        value: &serde_json::Map<String, Value>,
        form_value: Option<&Value>,
        clicker: &str,
    ) -> Option<String> {
        use larkline_kernel::domain::interaction::parse_question_action;

        let parsed = parse_question_action(action_name)?;
        if value.get("request_id").and_then(Value::as_str) != Some(parsed.request_id)
            || value.get("operator").and_then(Value::as_str) != Some(parsed.operator)
            || value.get("run_id").and_then(Value::as_u64) != Some(parsed.run_id)
            || value.get("question_index").and_then(Value::as_u64)
                != Some(parsed.question_index as u64)
            || value.get("option_index").and_then(Value::as_u64) != Some(parsed.option_index as u64)
            || value
                .get("submit")
                .and_then(Value::as_bool)
                .unwrap_or(false)
                != parsed.submit
        {
            return Some("操作已失效，请重新发起。".to_string());
        }
        if clicker != parsed.operator {
            return Some("只有发起本次任务的人可以回答。".to_string());
        }
        let broker = {
            let active = lock(&self.active);
            active
                .get(scope)
                .filter(|run| run.id == parsed.run_id)
                .and_then(|run| run.interactions.clone())
        };
        let Some(broker) = broker else {
            return Some("该问题已失效。".to_string());
        };
        if broker.operator != parsed.operator {
            return Some("该问题已失效。".to_string());
        }
        let question_count = value
            .get("question_count")
            .and_then(Value::as_u64)
            .unwrap_or(0) as usize;
        let texts: Vec<String> = if parsed.submit && question_count > 0 {
            let form = form_value.and_then(Value::as_object);
            (0..question_count)
                .map(|index| {
                    form.and_then(|form| form.get(&format!("q_{index}")))
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string()
                })
                .collect()
        } else {
            Vec::new()
        };
        if broker
            .tx
            .send(InteractionDecision::Question {
                request_id: parsed.request_id.to_string(),
                question_index: parsed.question_index,
                option_index: parsed.option_index,
                submit: parsed.submit,
                texts,
                by: clicker.to_string(),
            })
            .is_err()
        {
            return Some("该问题已失效。".to_string());
        }
        Some(if parsed.submit {
            "已提交。".to_string()
        } else {
            "已记录选择。".to_string()
        })
    }

    /// Verify and forward an agent-rendered card callback.
    ///
    /// Fails closed: a missing callback key, missing chat/operator context, a
    /// malformed/expired/replayed token, or a denied operator all drop the
    /// click with a warning and never reach the agent.
    pub(super) async fn handle_agent_callback(
        self: &Arc<Self>,
        action: &CardActionEvent,
        value: &serde_json::Map<String, Value>,
    ) -> Option<String> {
        let token = value
            .get(BRIDGE_TOKEN_FIELD)
            .and_then(Value::as_str)
            .unwrap_or_default();
        if token.is_empty() {
            tracing::warn!("ignoring agent card callback without a usable bridge_token");
            return None;
        }
        let Some(auth) = self.callback_auth.as_ref() else {
            tracing::warn!("rejected agent card callback: no callback key configured");
            return None;
        };
        // The card action event carries the chat and message it was rendered
        // on through `card_context`; without them the token cannot be bound to
        // a scope and the click is dropped.
        let chat_id = action
            .card_context
            .as_ref()
            .and_then(|context| context.open_chat_id.as_deref())
            .unwrap_or_default();
        let operator = action.operator.open_id.as_deref().unwrap_or_default();
        if chat_id.is_empty() || operator.is_empty() {
            tracing::warn!("rejected agent card callback without chat/operator context");
            return None;
        }

        let expected = CallbackExpected {
            // The Rust bridge keeps no TypeScript run ids or policy
            // fingerprints, so it cannot bind those; see the callback docs.
            run_id: None,
            scope: chat_id.to_string(),
            chat_id: chat_id.to_string(),
            operator_open_id: operator.to_string(),
            action: AGENT_CALLBACK_ACTION.to_string(),
            policy_fingerprint: None,
        };
        match auth.verify(token, &expected) {
            Ok(payload) => tracing::info!(
                scope = %payload.s,
                operator = %operator,
                run_id = %payload.r,
                "verified agent card callback"
            ),
            Err(reason) => {
                tracing::warn!(
                    scope = chat_id,
                    operator,
                    reason = reason.as_str(),
                    "rejected agent card callback"
                );
                return None;
            }
        }

        let profile = self.live_profile();
        let mut allowed = card_click_allowed(&profile, None, chat_id, operator);
        if !allowed && profile.mode != crate::config::ProfileMode::Team {
            let owner_id = self.runtime_owner_id(&profile).await;
            allowed = card_click_allowed(&profile, owner_id.as_deref(), chat_id, operator);
        }
        if !allowed {
            tracing::info!(
                scope = chat_id,
                operator,
                "card-click denied by access policy"
            );
            return None;
        }

        // Strip the bridge markers so the agent only sees the fields it set
        // (plus CardKit form values, mirroring the TypeScript forwarder).
        let payload = strip_callback_markers(value, action.action.form_value.as_ref());
        let text = format!("[card-click] {payload}");
        tracing::info!(
            scope = chat_id,
            chars = text.chars().count(),
            "forwarding card click to the agent"
        );
        self.enqueue(card_click_message(action, chat_id, operator, text));
        None
    }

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
    pub(super) async fn ensure_run_cwd(&self, cwd: PathBuf) -> PathBuf {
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
        let settings = crate::application::settings::resolve_effective_settings(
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
        agent: AgentKind,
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
        agent: AgentKind,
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
