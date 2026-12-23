use super::*;

impl CoreRuntime {
    pub(super) async fn handle_command(
        self: &Arc<Self>,
        message: &InboundMessage,
        text: &str,
    ) -> Option<String> {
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
            return Some(outcome.into_reply());
        }

        match command {
            "/stop" => {
                let target = args.trim();
                if target.is_empty() {
                    let (stopped, _dropped) = self.stop_scope(&scope);
                    return Some(if stopped {
                        "已停止当前任务。".to_string()
                    } else {
                        "当前没有正在运行的任务。".to_string()
                    });
                }
                // Explicit scopes are admin-only, matching the TypeScript
                // `handleStop` gate. They let a user abort a run that has no
                // chat scope: a cloud-doc comment run (`comment:<hash>`) or a
                // meeting run (`meeting:<id>`).
                if !self.can_run_admin_command(message_sender_id(message)).await {
                    tracing::info!(command = "/stop", target, "admin-deny");
                    return Some(STOP_SCOPE_DENIED_REPLY.to_string());
                }
                let (stopped, _dropped) = self.stop_scope(target);
                // The meeting manager mirrors its runs in core's active map
                // but still owns its own map; synchronously clear it too so
                // `/stop meeting:<id>` and `/meeting stop` cannot race.
                let stopped = stopped || self.interrupt_external_scope(target);
                Some(if stopped {
                    format!("已请求停止 `{target}`。")
                } else {
                    format!("未找到正在运行的任务：`{target}`。")
                })
            }
            "/pwd" => Some(self.handle_pwd(&scope).await),
            "/status" => Some(self.handle_status(&scope).await),
            "/config" => Some(self.handle_config(message, args).await),
            "/help" => Some(
                "可用命令：\n\
                 /new [群名] [--project <项目名|路径>] [--agent <claude|codex|opencode|pi|omp>] [--model <模型>] [--effort <思考强度>] 新建会话（创建新群聊；无参数打开向导）\n\
                 /new chat [群名] 兼容别名（已迁移，等价于 /new，提示使用 /new）\n\
                 /clear 或 /reset 中断当前任务并清空上下文（保留会话设置、项目与 timeout）\n\
                 /session [show|project <名称|路径>|agent <claude|codex|opencode|pi|omp>|model <模型|default>|effort <思考强度|default>] 查看/修改当前会话设置（修改需管理员；project/agent 会重置 session）\n\
                 /cd <绝对路径|~/子路径> 切换工作目录（需管理员，会重置 session，保留 agent/model/effort）\n\
                 /pwd 显示当前工作目录\n\
                 /ws [list|save <name>|use <name>|remove <name>] 命名工作目录/项目别名（/work 同义，需管理员）\n\
                 /resume [use <session-id>] 查看/恢复会话\n\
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
            ),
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
        let snapshot = self.agent_registry().runtime_snapshot(
            settings.agent,
            Some(settings.cwd.as_path()),
            resume.as_deref(),
        );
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
             active scopes: {active_scopes}",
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
        let value = action.action.value.as_object()?;
        if value.get(BRIDGE_CALLBACK_MARKER).and_then(Value::as_bool) != Some(true) {
            return None;
        }

        // Internal `/new` wizard buttons are signed with CallbackTokens and
        // never forwarded to the agent. They never carry `bridge_token`, so a
        // value with that marker stays on the agent-rendered branch below even
        // if its payload happens to contain an `action` field starting with
        // `new_session:`.
        if value.get(BRIDGE_TOKEN_FIELD).is_none()
            && let Some(action_name) = value.get("action").and_then(Value::as_str)
        {
            if crate::application::new_session::is_new_session_action(action_name) {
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
            if is_acp_permission_action(action_name) {
                let clicker = action.operator.open_id.as_deref().unwrap_or_default();
                return self
                    .handle_acp_permission_callback(
                        &action.action.value,
                        action.card_context.as_ref(),
                        clicker,
                    )
                    .await;
            }
            if is_acp_elicitation_action(action_name) {
                let clicker = action.operator.open_id.as_deref().unwrap_or_default();
                return self
                    .handle_acp_elicitation_callback(
                        &action.action.value,
                        action.action.form_value.as_ref(),
                        action.card_context.as_ref(),
                        clicker,
                    )
                    .await;
            }
        }

        // A `bridge_token` selects the agent-rendered contract. Checked before
        // the native fields because an agent payload may legitimately carry
        // state fields named `action`/`scope`; those must not be mistaken for
        // a bridge-rendered button.
        if value.get(BRIDGE_TOKEN_FIELD).is_some() {
            return self.handle_agent_callback(action, value).await;
        }

        // CoreRuntime-rendered button: signed with the process-local CallbackTokens
        // key. These values always carry `action` + `scope`.
        if let (Some(action_name), Some(scope)) = (
            value.get("action").and_then(Value::as_str),
            value.get("scope").and_then(Value::as_str),
        ) {
            // The token binds the scope, but a card can be forwarded to
            // another chat: refuse a click whose carrier message lives
            // elsewhere (the event carries the real chat id when available).
            // A topic run's stop button carries `${chatId}:${threadId}`, so
            // accept that shape for the click's chat while still rejecting a
            // different chat.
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
            return match action_name {
                "stop" => {
                    // The stop button is the card equivalent of `/stop`: abort
                    // the run and drop the batch queued while it was live.
                    let (stopped, _dropped) = self.stop_scope(scope);
                    Some(if stopped {
                        "已停止当前任务。".to_string()
                    } else {
                        "当前没有正在运行的任务。".to_string()
                    })
                }
                name if name.starts_with("approval:") => {
                    let clicker = action.operator.open_id.as_deref().unwrap_or_default();
                    self.handle_approval_action(scope, name, value, clicker)
                        .await
                }
                name if name.starts_with("answer:") => {
                    let clicker = action.operator.open_id.as_deref().unwrap_or_default();
                    self.handle_answer_action(
                        scope,
                        name,
                        value,
                        action.action.form_value.as_ref(),
                        clicker,
                    )
                    .await
                }
                _ => None,
            };
        }

        None
    }

    /// Handle a signed ACP permission card callback.
    ///
    /// Routing only reaches here when the value carries no `bridge_token`
    /// marker, so an agent-rendered callback cannot be reinterpreted as an ACP
    /// internal action. The broker re-verifies the token/action fields, the
    /// carrier chat, the pending state/option index, and the initiator-or-admin
    /// operator rule before resolving the ACP request.
    pub(super) async fn handle_acp_permission_callback(
        self: &Arc<Self>,
        value: &Value,
        card_context: Option<&crate::domain::action::CardActionContext>,
        clicker: &str,
    ) -> Option<String> {
        let object = value.as_object()?;
        let action_name = object.get("action").and_then(Value::as_str)?;
        let checker = CoreRuntimeAcpAdminChecker {
            bridge: Arc::downgrade(self),
        };
        self.acp_interactions
            .resolve_permission_callback(action_name, object, card_context, clicker, &checker)
            .await
    }

    /// Handle a signed ACP elicitation form callback (submit/decline/cancel).
    ///
    /// Routing only reaches here when the value carries no `bridge_token`
    /// marker, so an agent-rendered callback cannot be reinterpreted as an ACP
    /// internal action. The broker re-verifies the token/action type/fields,
    /// the carrier chat, pending state, and initiator-or-admin rule. Submit
    /// callbacks validate and merge CardActionPayload.form_value through the
    /// shared schema validator; invalid submissions update the card with
    /// feedback and never send an ACP response.
    pub(super) async fn handle_acp_elicitation_callback(
        self: &Arc<Self>,
        value: &Value,
        form_value: Option<&Value>,
        card_context: Option<&crate::domain::action::CardActionContext>,
        clicker: &str,
    ) -> Option<String> {
        let object = value.as_object()?;
        let action_name = object.get("action").and_then(Value::as_str)?;
        let checker = CoreRuntimeAcpAdminChecker {
            bridge: Arc::downgrade(self),
        };
        self.acp_interactions
            .resolve_elicitation_callback(
                action_name,
                object,
                form_value,
                card_context,
                clicker,
                &checker,
            )
            .await
    }

    /// Handle an allow/deny click on an approval card.
    ///
    /// The generic bridge-button check has already verified the process-local
    /// token against the full `approval:<decision>:<request>:<operator>` action.
    /// Rebuild that action from the payload so the unsigned fields cannot be
    /// swapped after verification, then require the clicker to be the run's
    /// initiator before delivering the decision to the run task.
    pub(super) async fn handle_approval_action(
        &self,
        scope: &str,
        action_name: &str,
        value: &serde_json::Map<String, Value>,
        clicker: &str,
    ) -> Option<String> {
        let decision = value.get("decision").and_then(Value::as_str)?;
        let request_id = value.get("request_id").and_then(Value::as_str)?;
        let operator = value.get("operator").and_then(Value::as_str)?;
        let run_id = value.get("run_id").and_then(Value::as_u64)?;
        let choice = match decision {
            "allow" => PermissionChoice::Allow,
            "allow_session" => PermissionChoice::AllowSession,
            "deny" => PermissionChoice::Deny,
            _ => return None,
        };
        if approval_action(decision, request_id, operator, run_id) != action_name {
            tracing::warn!(
                scope,
                "rejected an approval click whose action fields were changed"
            );
            return Some("操作已失效，请重新发起。".to_string());
        }
        if clicker != operator {
            tracing::info!(scope, clicker, operator, "approval click from another user");
            return Some("只有发起本次任务的人可以处理授权。".to_string());
        }
        let (run_matches, broker) = {
            let active = lock(&self.active);
            let run = active.get(scope);
            (
                run.is_some_and(|run| run.id == run_id),
                run.and_then(|run| run.interactions.clone()),
            )
        };
        let Some(broker) = broker else {
            return Some("该授权请求已失效。".to_string());
        };
        if !run_matches || broker.run_id != run_id {
            return Some("该授权请求已失效。".to_string());
        }
        if broker.operator != operator {
            return Some("只有发起本次任务的人可以处理授权。".to_string());
        }
        if broker
            .tx
            .send(InteractionDecision::Approval {
                request_id: request_id.to_string(),
                choice,
                by: clicker.to_string(),
            })
            .is_err()
        {
            return Some("该授权请求已失效。".to_string());
        }
        tracing::info!(
            scope,
            request_id,
            decision,
            operator,
            "approval decision accepted"
        );
        // The card is updated by the run task with the actual outcome; do not
        // claim the tool was allowed here, because a click can race the timeout.
        Some("已收到你的选择。".to_string())
    }

    /// Handle a click on a user-question option or its submit button.
    pub(super) async fn handle_answer_action(
        &self,
        scope: &str,
        action_name: &str,
        value: &serde_json::Map<String, Value>,
        form_value: Option<&Value>,
        clicker: &str,
    ) -> Option<String> {
        let request_id = value.get("request_id").and_then(Value::as_str)?;
        let operator = value.get("operator").and_then(Value::as_str)?;
        let run_id = value.get("run_id").and_then(Value::as_u64)?;
        let question_index = value.get("question_index").and_then(Value::as_u64)? as usize;
        let option_index = value.get("option_index").and_then(Value::as_u64)? as usize;
        let submit = value
            .get("submit")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let question_count = value
            .get("question_count")
            .and_then(Value::as_u64)
            .unwrap_or(0) as usize;
        let texts: Vec<String> = if submit && question_count > 0 {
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
        if answer_action(
            request_id,
            question_index,
            option_index,
            submit,
            operator,
            run_id,
        ) != action_name
        {
            return Some("操作已失效，请重新发起。".to_string());
        }
        if clicker != operator {
            return Some("只有发起本次任务的人可以回答。".to_string());
        }
        let (run_matches, broker) = {
            let active = lock(&self.active);
            let run = active.get(scope);
            (
                run.is_some_and(|run| run.id == run_id),
                run.and_then(|run| run.interactions.clone()),
            )
        };
        let Some(broker) = broker else {
            return Some("该问题已失效。".to_string());
        };
        if !run_matches || broker.run_id != run_id || broker.operator != operator {
            return Some("该问题已失效。".to_string());
        }
        if broker
            .tx
            .send(InteractionDecision::Answer {
                request_id: request_id.to_string(),
                question_index,
                option_index,
                submit,
                texts,
                by: clicker.to_string(),
            })
            .is_err()
        {
            return Some("该问题已失效。".to_string());
        }
        Some(if submit {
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

        if !card_click_allowed(&self.live_profile(), chat_id, operator) {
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

    /// Persist the agent's session id under the run scope, bound to `agent`.
    #[cfg(test)]
    pub(super) async fn save_scope_session(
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

    pub(super) async fn run_batch(
        self: Arc<Self>,
        batch: Vec<InboundMessage>,
        interrupt: Arc<RunInterrupt>,
        generation: u64,
        run_id: u64,
        operator: String,
        mut interaction_rx: tokio::sync::mpsc::UnboundedReceiver<InteractionDecision>,
    ) -> anyhow::Result<()> {
        let Some(first) = batch.first() else {
            return Ok(());
        };
        let chat_id = first.chat_id.0.clone();
        // Topic groups run under `chatId:threadId`; p2p/regular groups keep
        // the plain chat id, preserving existing sessions.json keys.
        let scope = scope_key(first);
        let last_message_id = batch
            .last()
            .map(|message| message.message_id.0.clone())
            .unwrap_or_else(|| first.message_id.0.clone());
        let started = Instant::now();
        // Resolve effective settings once for the whole batch: agent, model,
        // effort and cwd are snapshotted so a mid-run /cd or /session change
        // cannot split one batch's session record from its agent process.
        let mut profile = self.live_profile();
        let effective = self
            .resolve_effective_settings_with_profile(&profile, &scope, false)
            .await;
        let agent = effective.agent;
        // Card/COT/approval contexts use the effective agent display name.
        profile.agent_kind = agent;
        let cwd = self.ensure_run_cwd(effective.cwd.clone()).await;
        let cwd_str = cwd.to_string_lossy().into_owned();
        let resume = self.resume_scope_session(&scope, agent, &cwd_str).await;

        // Resolve every resource on the batch before spawning: downloads are
        // best-effort (a failed attachment is logged and skipped), and the
        // policy decisions are reported in the prompt either way.
        let attachments = self.resolve_attachments(&batch, &profile).await;
        let prompt = self.build_batch_prompt(&batch, &attachments);
        let reply_mode = profile.message_reply();
        // Idle watchdog for this run (TS `runIdleTimeoutMs`, `/timeout`
        // override first). Resolved once at run start, like TS.
        let idle_minutes = self.run_idle_timeout_minutes(&scope).await;

        let durable_key = format!("message:{last_message_id}");
        let mut durable_run: Option<Box<DurableRun>> = match self
            .durable_begin_run(&scope, agent, cwd.clone(), &durable_key)
            .await
        {
            DurableStart::Disabled => None,
            DurableStart::Duplicate(turn) => {
                tracing::info!(
                    scope = %scope,
                    turn = %turn.id,
                    message_id = %last_message_id,
                    "duplicate inbound message; skipping duplicate turn"
                );
                return Ok(());
            }
            DurableStart::Active(run) => Some(run),
        };
        // Durable production runs enforce the workspace concurrency policy:
        // one writer per canonical workspace unless the policy explicitly
        // allows parallel access. Legacy file-only runs keep parallel default
        // behavior for backward compatibility.
        let _workspace_lease = if self.durable.is_some() {
            Some(
                self.workspace_leases
                    .acquire(
                        &cwd,
                        crate::domain::workspace_policy::WorkspaceAccess::Write,
                    )
                    .await,
            )
        } else {
            None
        };

        // COT process message (TS `cotEnabled || reasoningBubble`). When one is
        // live it *replaces* the progress card: the bubble already streams the
        // same text/tool events, so keeping both would duplicate the whole run
        // (and the card would duplicate reasoning, too).
        let mut cot = CotRun::prepare(
            CotPlan::for_profile(&profile),
            self.cot_transport.clone(),
            CotRunParams {
                chat_id: chat_id.clone(),
                // The bubble inherits this message's thread in a topic; the
                // triggering message of the batch is always in that thread.
                origin_message_id: last_message_id.clone(),
                // TS uses the per-run id (`execution.runId`) in every step/
                // message id it publishes; a fresh UUID keeps them unique.
                run_id: format!("run-{}", uuid::Uuid::new_v4()),
                scope: scope.clone(),
                input_preview: batch
                    .last()
                    .map(|message| message.text.clone())
                    .unwrap_or_default(),
            },
        );
        // A process bubble is created now; a reasoning-only bubble waits for
        // the first reasoning event. A rejected create disables the COT path
        // and the run falls back to the progress card (TS
        // `fallback-existing-reply`).
        if let Some(run) = cot.as_mut()
            && !run.start().await
        {
            cot = None;
        }
        let cot_path = cot.is_some();
        let card_format = if cot_path {
            None
        } else {
            CardFormat::for_reply_mode(reply_mode)
        };
        // The TS bridge skips the typing reaction while a COT bubble is the
        // progress surface (the bubble itself is the acknowledgement).
        let _working_reaction = (!cot_path).then(|| {
            WorkingReaction::start(
                Arc::clone(&self.reaction_transport),
                last_message_id.clone(),
            )
        });

        let mut view = RunView::default();
        // After the first rollover the current card renders only the events
        // that happened since the rollover; `view` keeps the full run for the
        // final answer, session and terminal state.
        let mut tail: Option<RunView> = None;
        let mut streaming: Option<Box<dyn PlatformStream>> = None;
        let mut message_id: Option<String> = None;
        if let Some(format) = card_format {
            let card = self.initial_card(&scope, &profile, &view, started, format);
            // Prefer a CardKit 2.0 streaming entity: every later update is one
            // whole-card PUT with its own sequence. If either the entity or the
            // reference message cannot be created, the plain message path below
            // is the fallback (and is the only path when streaming is off).
            match reply::start_streaming_card(
                &*self.transport,
                &scope,
                &chat_id,
                Some(&last_message_id),
                card.clone(),
                STREAMING_ELEMENT_ID,
            )
            .await
            {
                Ok(handle) => {
                    message_id = Some(handle.message_id().to_string());
                    streaming = Some(handle);
                }
                Err(err) => {
                    tracing::warn!(
                        error = %err,
                        "cannot start streaming card; falling back to message card"
                    );
                    match reply::send_card(
                        &*self.transport,
                        &scope,
                        &chat_id,
                        Some(&last_message_id),
                        &card,
                    )
                    .await
                    {
                        Ok(id) => message_id = Some(id.0),
                        Err(err) => {
                            tracing::warn!(error = %err, "cannot send run card; falling back to text");
                        }
                    }
                }
            }
        }

        tracing::info!(
            scope = %scope,
            agent = agent.binary_name(),
            model = ?effective.model,
            effort = ?effective.effort,
            cwd = %cwd_str,
            resume = resume.is_some(),
            "starting agent run"
        );
        let run_permissions = RunPermissions::from_profile(&profile);
        let acp_ctx = AcpRunContext {
            scope: scope.clone(),
            chat_id: chat_id.clone(),
            source_message_id: Some(last_message_id.clone()),
            run_id,
            operator: operator.clone(),
            agent_name: agent.display_name().to_string(),
            cwd: cwd.clone(),
            reply_in_thread: first
                .thread_id
                .as_deref()
                .is_some_and(|thread| !thread.is_empty()),
            access: run_permissions.effective_access(),
        };
        let mut acp_guard =
            AcpRunCancelGuard::new(Arc::clone(&self.acp_interactions), acp_ctx.clone());
        let request = AgentRunRequest {
            kind: agent,
            binary: None,
            cwd: cwd.clone(),
            prompt,
            session_id: resume,
            model: effective.model.clone(),
            effort: effective.effort.clone(),
            permissions: run_permissions,
            approvals: true,
            images: accepted_image_paths(&attachments),
            bot_open_id: self.bot_open_id.clone(),
            bot_name: self.bot_name.clone(),
            acp_interaction: Some(AcpRunInteraction {
                ctx: acp_ctx.clone(),
                handler: Arc::clone(&self.acp_interactions) as Arc<dyn AcpInteractionHandler>,
            }),
        };

        let mut process = match self.agent_registry.start_run(request).await {
            Ok(process) => process,
            Err(err) => {
                tracing::warn!(
                    scope = %scope,
                    agent = agent.binary_name(),
                    error = %err,
                    "cannot start agent run"
                );
                let message = err.to_string();
                view.apply(&AgentEvent::Error {
                    message: message.clone(),
                    termination_reason: TerminationReason::Failed,
                });
                let start_error = AgentEvent::Error {
                    message: message.clone(),
                    termination_reason: TerminationReason::Failed,
                };
                self.durable_record_events(&mut durable_run, std::slice::from_ref(&start_error))
                    .await;
                self.durable_finish_run(
                    &mut durable_run,
                    TurnStatus::Failed,
                    Some(&AgentError::new(message.clone())),
                )
                .await;
                if let Some(run) = cot.take() {
                    let _ = run.finish(TerminationReason::Failed, Some(&message)).await;
                }
                let cot_final = cot_path.then(|| final_answer_only_view(&view));
                let final_view = cot_final.as_ref().unwrap_or(&view);
                self.finalize(
                    &scope,
                    &chat_id,
                    &mut streaming,
                    message_id.as_deref(),
                    Some(&last_message_id),
                    final_view,
                    reply_mode,
                    started,
                    false,
                    agent,
                    None,
                )
                .await;
                acp_guard.disarm();
                return Err(err.into());
            }
        };

        // The 30-minute wall clock is only a safety net for runs without an
        // idle timeout; TS has no wall clock, so an idle watchdog governs a
        // live-but-active run for as long as the agent keeps producing events.
        let now = tokio::time::Instant::now();
        let deadline = wall_clock_deadline(idle_minutes, now);
        let mut watchdog = IdleWatchdog::new(idle_minutes, self.idle_timeout_unit, now);
        // CardKit closes a streaming entity around ten minutes. At the safe
        // age the card is rolled over to a fresh entity; if that cannot be
        // created the old behavior (pause + separate final answer) remains.
        let mut pause_deadline =
            card_format.map(|_| tokio::time::Instant::from_std(started + self.card_safe_age));
        let mut paused = false;
        let mut last_update = Instant::now();
        // Pinned read future, kept alive across pause ticks so an in-flight
        // line is never cancelled mid-read (see `next_tick`).
        let mut pending = process.next_events();
        loop {
            let pause_at = if paused { None } else { pause_deadline };
            match next_tick(
                &mut pending,
                &interrupt,
                deadline,
                pause_at,
                watchdog.deadline(),
            )
            .await
            {
                LoopTick::Interrupted => {
                    // Cooperative stop: drop the read (and its borrow) before
                    // killing the child. The partial answer stays in `view`
                    // and the run still goes through `finalize`.
                    drop(pending);
                    process.kill().await;
                    view.mark_interrupted();
                    if let Some(tail) = tail.as_mut() {
                        tail.mark_interrupted();
                    }
                    break;
                }
                LoopTick::IdleTimeout => {
                    // Same cooperative shape as `/stop`: kill the child, keep
                    // the partial answer and render the TS timeout notice.
                    drop(pending);
                    process.kill().await;
                    let minutes = watchdog.minutes().unwrap_or_default();
                    tracing::warn!(scope = %scope, minutes, "agent idle timeout; stopping the run");
                    view.mark_idle_timeout(minutes);
                    if let Some(tail) = tail.as_mut() {
                        tail.mark_idle_timeout(minutes);
                    }
                    break;
                }
                LoopTick::TimedOut => {
                    drop(pending);
                    process.kill().await;
                    let event = AgentEvent::Error {
                        message: "运行超时（30 分钟），已终止。".to_string(),
                        termination_reason: TerminationReason::Timeout,
                    };
                    self.durable_record_events(&mut durable_run, std::slice::from_ref(&event))
                        .await;
                    view.apply(&event);
                    if let Some(tail) = tail.as_mut() {
                        tail.apply(&event);
                    }
                    // The rich-card terminal notice reports the deadline in
                    // minutes (TS `idleTimeoutMinutes`); text/markdown replies
                    // keep using the error message above.
                    view.idle_timeout_minutes = Some(RUN_TIMEOUT.as_secs() / 60);
                    if let Some(tail) = tail.as_mut() {
                        tail.idle_timeout_minutes = Some(RUN_TIMEOUT.as_secs() / 60);
                    }
                    break;
                }
                LoopTick::PauseElapsed => {
                    let Some(format) = card_format else { continue };
                    let render_view = tail.as_ref().unwrap_or(&view);
                    if self
                        .rollover_progress(
                            &scope,
                            &chat_id,
                            &last_message_id,
                            &mut streaming,
                            &mut message_id,
                            render_view,
                            started,
                            format,
                            agent,
                        )
                        .await
                    {
                        // The continuation card starts empty; only events
                        // after this point are rendered into it.
                        tail = Some(RunView {
                            continuation_note: Some(STREAM_CONTINUATION_NOTE.to_string()),
                            ..RunView::default()
                        });
                        paused = false;
                        pause_deadline = Some(tokio::time::Instant::from_std(
                            Instant::now() + self.card_safe_age,
                        ));
                        last_update = Instant::now();
                        tracing::info!(scope = %scope, "progress card rolled over");
                    } else {
                        paused = true;
                        self.pause_progress(
                            &scope,
                            &mut streaming,
                            message_id.as_deref(),
                            render_view,
                            started,
                            CardStyle { format, agent },
                        )
                        .await;
                        last_update = Instant::now();
                    }
                    // `pending` is untouched and is awaited again next tick.
                }
                LoopTick::Eof => {
                    drop(pending);
                    let tail_events = process.finish().await;
                    self.durable_record_events(&mut durable_run, &tail_events)
                        .await;
                    for event in tail_events {
                        view.apply(&event);
                        if let Some(tail) = tail.as_mut() {
                            tail.apply(&event);
                        }
                        // The publisher sees the same flushed tail as the view,
                        // so a final text/tool event still reaches the bubble.
                        if let Some(run) = cot.as_mut() {
                            run.observe(&event).await;
                        }
                    }
                    break;
                }
                LoopTick::Events(events) => {
                    drop(pending);
                    self.durable_record_events(&mut durable_run, &events).await;
                    for event in &events {
                        // Track tool flight and re-arm the watchdog before
                        // folding the event (the TS `armOrPauseIdle` order).
                        watchdog.observe(event, tokio::time::Instant::now());
                        view.apply(event);
                        if let Some(tail) = tail.as_mut() {
                            tail.apply(event);
                        }
                        // A reasoning-only bubble is created on first use; the
                        // create is bounded by `COT_REQUEST_TIMEOUT` inside the
                        // publisher, so it cannot pin the event loop for long.
                        if let Some(run) = cot.as_mut() {
                            run.observe(event).await;
                        }
                    }
                    // A permission request blocks the agent until the user
                    // answers. Collect every request in this batch and handle
                    // them one at a time; the provider is waiting on stdin.
                    let mut requested: std::collections::VecDeque<PendingApproval> =
                        std::collections::VecDeque::new();
                    let mut requested_questions: std::collections::VecDeque<PendingQuestion> =
                        std::collections::VecDeque::new();
                    for event in &events {
                        if let AgentEvent::QuestionRequest {
                            request_id,
                            questions,
                            raw_input,
                            ..
                        } = event
                        {
                            requested_questions.push_back(PendingQuestion {
                                request_id: request_id.clone(),
                                questions: questions.clone(),
                                raw_input: raw_input.clone(),
                                selected: vec![Vec::new(); questions.len()],
                                locked: vec![false; questions.len()],
                                text_answers: Vec::new(),
                                card_message_id: None,
                            });
                        }
                        if let AgentEvent::PermissionRequest {
                            request_id,
                            tool_name,
                            input,
                            description,
                            suggestions,
                            ..
                        } = event
                        {
                            requested.push_back(PendingApproval {
                                request_id: request_id.clone(),
                                tool_name: tool_name.clone(),
                                input: input.clone(),
                                description: description.clone(),
                                suggestions: suggestions.clone(),
                            });
                        }
                    }
                    let mut stop_run = false;
                    while let Some(request) = requested.pop_front() {
                        if view.finished {
                            let _ = process
                                .respond_to_permission(
                                    &request.request_id,
                                    PermissionResponse::Deny {
                                        message: "任务已结束。".to_string(),
                                    },
                                )
                                .await;
                            stop_run = true;
                            break;
                        }
                        let label = request.tool_name.clone();
                        view.pending_approval = Some(label.clone());
                        if let Some(tail) = tail.as_mut() {
                            tail.pending_approval = Some(label.clone());
                        }
                        if let Some(format) = card_format
                            && !paused
                        {
                            let render_view = tail.as_ref().unwrap_or(&view);
                            self.refresh_card(
                                &scope,
                                &mut streaming,
                                message_id.as_deref(),
                                render_view,
                                started,
                                CardStyle { format, agent },
                            )
                            .await;
                            last_update = Instant::now();
                        }
                        // Claude can grant a session rule only when the CLI
                        // supplied one; Codex supports acceptForSession for
                        // command/file/permission requests.
                        let allow_session =
                            agent == AgentKind::Codex || !request.suggestions.is_empty();
                        let approval_message = if operator.is_empty() {
                            None
                        } else {
                            self.send_approval_card(
                                &scope,
                                &chat_id,
                                &last_message_id,
                                run_id,
                                &operator,
                                &format!("{} · {}", agent.display_name(), cwd_str),
                                &request,
                                allow_session,
                            )
                            .await
                        };
                        let Some(approval_message) = approval_message else {
                            // No card means no one can answer; do not leave the
                            // agent blocked for the full timeout.
                            tracing::warn!(
                                scope,
                                request_id = %request.request_id,
                                "cannot present an approval card; denying the tool"
                            );
                            let _ = reply::send_text(
                                &*self.transport,
                                &scope,
                                &chat_id,
                                Some(&last_message_id),
                                "无法创建授权卡片，已自动拒绝本次工具调用。",
                            )
                            .await;
                            if let Err(err) = process
                                .respond_to_permission(
                                    &request.request_id,
                                    PermissionResponse::Deny {
                                        message: "无法创建授权卡片，已自动拒绝。".to_string(),
                                    },
                                )
                                .await
                            {
                                tracing::warn!(error = %err, "cannot deliver the fallback denial");
                            }
                            self.durable_resolve_permission(
                                durable_run.as_deref(),
                                &request.request_id,
                                PermissionDecision::DenyOnce,
                                None,
                            )
                            .await;
                            view.pending_approval = None;
                            if let Some(tail) = tail.as_mut() {
                                tail.pending_approval = None;
                            }
                            continue;
                        };
                        let outcome = self
                            .wait_for_approval(
                                process.as_mut(),
                                &mut interaction_rx,
                                &interrupt,
                                &request,
                                allow_session,
                            )
                            .await;
                        let (status, by, choice) = match &outcome {
                            ApprovalWait::Answered { choice, by } => {
                                let status = match choice {
                                    PermissionChoice::Allow => "✅ 已允许",
                                    PermissionChoice::AllowSession => "✅ 本次会话已允许",
                                    PermissionChoice::Deny => "⛔ 已拒绝",
                                };
                                (status, by.as_str(), Some(*choice))
                            }
                            ApprovalWait::TimedOut => ("⌛ 超时自动拒绝", "", None),
                            ApprovalWait::Interrupted => ("⏹ 已停止", "", None),
                        };
                        match &outcome {
                            ApprovalWait::Answered { choice, by } => {
                                let decision = match choice {
                                    PermissionChoice::Allow => PermissionDecision::AllowOnce,
                                    PermissionChoice::AllowSession => {
                                        PermissionDecision::AllowAlways
                                    }
                                    PermissionChoice::Deny => PermissionDecision::DenyOnce,
                                };
                                self.durable_resolve_permission(
                                    durable_run.as_deref(),
                                    &request.request_id,
                                    decision,
                                    Some(by),
                                )
                                .await;
                            }
                            ApprovalWait::TimedOut => {
                                self.durable_expire_interaction(
                                    durable_run.as_deref(),
                                    &request.request_id,
                                )
                                .await;
                            }
                            ApprovalWait::Interrupted => {}
                        }
                        tracing::info!(
                            scope,
                            request_id = %request.request_id,
                            allow = matches!(
                                choice,
                                Some(PermissionChoice::Allow | PermissionChoice::AllowSession)
                            ),
                            by,
                            "approval decided"
                        );
                        let card = self.cards.approval_decided_card(&request.tool_name, status);
                        if let Err(err) = self
                            .transport
                            .update_card_message(&approval_message, &card)
                            .await
                        {
                            tracing::warn!(
                                error = %err,
                                "cannot update the decided approval card"
                            );
                        }
                        view.pending_approval = None;
                        if let Some(tail) = tail.as_mut() {
                            tail.pending_approval = None;
                        }
                        if matches!(outcome, ApprovalWait::Interrupted) {
                            process.kill().await;
                            view.mark_interrupted();
                            if let Some(tail) = tail.as_mut() {
                                tail.mark_interrupted();
                            }
                            stop_run = true;
                            break;
                        }
                        if let Some(format) = card_format
                            && !paused
                        {
                            let render_view = tail.as_ref().unwrap_or(&view);
                            self.refresh_card(
                                &scope,
                                &mut streaming,
                                message_id.as_deref(),
                                render_view,
                                started,
                                CardStyle { format, agent },
                            )
                            .await;
                            last_update = Instant::now();
                        }
                        if view.finished {
                            stop_run = true;
                            break;
                        }
                    }
                    while !stop_run {
                        let Some(mut question) = requested_questions.pop_front() else {
                            break;
                        };
                        if view.finished {
                            let _ = process
                                .respond_to_question(&question.request_id, &question.raw_input, &[])
                                .await;
                            stop_run = true;
                            break;
                        }
                        let outcome = self
                            .run_question(
                                &scope,
                                &chat_id,
                                &last_message_id,
                                &operator,
                                run_id,
                                process.as_mut(),
                                &mut interaction_rx,
                                &interrupt,
                                &mut question,
                            )
                            .await;
                        match outcome {
                            QuestionOutcome::Answered => {
                                self.durable_resolve_question(
                                    durable_run.as_deref(),
                                    &question.request_id,
                                    Self::question_answer_pairs(&question),
                                    (!operator.is_empty()).then_some(operator.as_str()),
                                )
                                .await;
                            }
                            QuestionOutcome::TimedOut => {
                                self.durable_expire_interaction(
                                    durable_run.as_deref(),
                                    &question.request_id,
                                )
                                .await;
                            }
                            QuestionOutcome::Interrupted => {
                                process.kill().await;
                                view.mark_interrupted();
                                if let Some(tail) = tail.as_mut() {
                                    tail.mark_interrupted();
                                }
                                stop_run = true;
                                break;
                            }
                        }
                        if view.finished {
                            stop_run = true;
                            break;
                        }
                    }
                    if stop_run {
                        break;
                    }
                    if view.finished {
                        break;
                    }
                    if let Some(format) = card_format
                        && !paused
                        && last_update.elapsed() >= CARD_UPDATE_INTERVAL
                    {
                        let render_view = tail.as_ref().unwrap_or(&view);
                        self.refresh_card(
                            &scope,
                            &mut streaming,
                            message_id.as_deref(),
                            render_view,
                            started,
                            CardStyle { format, agent },
                        )
                        .await;
                        last_update = Instant::now();
                    }
                    pending = process.next_events();
                }
            }
        }

        // Any ACP approval card still pending when the run loop exits is
        // invalidated immediately, before the final reply is rendered.
        self.acp_interactions.cancel_run(&acp_ctx).await;
        acp_guard.disarm();

        // Approval runs keep stdin open for control responses; close it so a
        // finished Claude process can exit before `finalize` reports.
        process.close_stdin().await;

        // EOF without a protocol terminal is still a normal finish (TS
        // `finalizeIfRunning`); an interrupted/timed-out view already has its
        // terminal and must keep it.
        if !view.finished {
            view.apply(&AgentEvent::Done {
                session_id: None,
                thread_id: None,
                termination_reason: TerminationReason::Normal,
            });
        }

        let terminal_reason = view.termination.unwrap_or(TerminationReason::Normal);
        let terminal_event = if let Some(message) = view.error.clone() {
            AgentEvent::Error {
                message,
                termination_reason: terminal_reason,
            }
        } else {
            AgentEvent::Done {
                session_id: view.session_id.clone(),
                thread_id: view.thread_id.clone(),
                termination_reason: terminal_reason,
            }
        };
        self.durable_record_events(&mut durable_run, std::slice::from_ref(&terminal_event))
            .await;
        let (turn_status, turn_error) = match terminal_reason {
            TerminationReason::Normal => (TurnStatus::Completed, None),
            TerminationReason::Failed => (
                TurnStatus::Failed,
                Some(AgentError::new(
                    view.error
                        .clone()
                        .unwrap_or_else(|| "agent run failed".to_string()),
                )),
            ),
            TerminationReason::Interrupted => (TurnStatus::Cancelled, None),
            TerminationReason::Timeout => (
                TurnStatus::Interrupted,
                Some(AgentError::with_kind(
                    larkline_kernel::domain::AgentErrorKind::Timeout,
                    "agent run timed out",
                )),
            ),
        };
        self.durable_finish_run(&mut durable_run, turn_status, turn_error.as_ref())
            .await;

        if let Some(key) = view.session_key().map(str::to_string) {
            // Saves from runs that started before a `/clear` (or another
            // context reset) are dropped, so a slow finish cannot resurrect the
            // context the user just cleared.
            self.save_scope_session_if_current(&scope, agent, &key, &cwd_str, generation)
                .await;
        }

        // Every terminal path reaches here: a normal agent finish, `/stop`,
        // the idle watchdog, the wall-clock cap and EOF-without-terminal all
        // leave the view terminal, and the COT bubble is completed from it.
        if let Some(run) = cot.take() {
            let termination = view.termination.unwrap_or(TerminationReason::Normal);
            if let Some(reason) = run.finish(termination, view.error.as_deref()).await {
                // TS `sendCotDegradedNotice`: publishing stopped mid-run, so
                // explain why the process bubble never completed. The final
                // answer is still sent below; a notice failure is only logged.
                tracing::warn!(scope = %scope, reason = %reason, "COT publishing degraded");
                if let Err(err) = reply::send_markdown(
                    &*self.transport,
                    &scope,
                    &chat_id,
                    Some(&last_message_id),
                    COT_DEGRADED_NOTICE,
                )
                .await
                {
                    tracing::warn!(error = %err, "cannot send the COT degraded notice");
                }
            }
        }
        // With a COT bubble the process was already published there, so the
        // final reply carries only the answer text (TS
        // `finalAnswerOnlyState`): no reasoning/tool duplication. A rolled-over
        // run does the same: the earlier cards already show the progress, and
        // the last card receives the complete answer without replaying every
        // tool panel.
        let answer_only = (cot_path || tail.is_some()).then(|| final_answer_only_view(&view));
        let final_view = answer_only.as_ref().unwrap_or(&view);
        let conversation_view = durable_run.as_ref().and_then(|run| run.conversation_view());

        self.finalize(
            &scope,
            &chat_id,
            &mut streaming,
            message_id.as_deref(),
            Some(&last_message_id),
            final_view,
            reply_mode,
            started,
            paused,
            agent,
            conversation_view.as_deref(),
        )
        .await;
        Ok(())
    }
}
