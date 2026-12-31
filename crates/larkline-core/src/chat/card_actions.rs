use super::*;

impl CoreRuntime {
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
        let scope = action
            .action
            .value
            .get("scope")
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| {
                action
                    .card_context
                    .as_ref()
                    .and_then(|context| context.open_chat_id.as_deref())
                    .map(str::to_string)
            });
        let locale = match scope.as_deref() {
            Some(scope) if !scope.is_empty() => self.localizer_for_scope(scope).await,
            _ => self.profile_display_locale().into(),
        };
        self.handle_card_action_impl(action, locale).await
    }

    async fn handle_card_action_impl(
        self: &Arc<Self>,
        action: &CardActionEvent,
        locale: larkline_i18n::Localizer,
    ) -> Option<String> {
        let raw_name = action.action.raw.get("name").and_then(Value::as_str);
        if raw_name == Some(larkline_contract::presentation::NEW_SESSION_FORM_NEXT_BUTTON)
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
            && crate::commands::session::new::is_new_session_action(action_name)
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
            return Some(locale.t("chat.action.expired", &[]));
        }
        let token = value
            .get("token")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if !self.tokens.verify(scope, action_name, token) {
            tracing::warn!(scope, action_name, "rejected card callback with bad token");
            return Some(locale.t("chat.action.expired", &[]));
        }
        // Enforce access policy for bridge-rendered controls (stop, lang,
        // task, resume) when access lists are configured on a non-Team profile.
        if !larkline_kernel::domain::interaction::is_permission_action(action_name)
            && !larkline_kernel::domain::interaction::is_question_action(action_name)
        {
            let profile = self.live_profile();
            let has_access_restrictions = profile.mode != crate::config::ProfileMode::Team
                && profile.access.as_ref().is_some_and(|access| {
                    !access.allowed_users.is_empty()
                        || !access.allowed_chats.is_empty()
                        || !access.admins.is_empty()
                });
            if has_access_restrictions {
                let clicker = action.operator.open_id.as_deref().unwrap_or_default();
                let chat_id = scope.split(':').next().unwrap_or(scope);
                let mut allowed =
                    !clicker.is_empty() && card_click_allowed(&profile, None, chat_id, clicker);
                if !allowed && !clicker.is_empty() {
                    let owner_id = self.runtime_owner_id(&profile).await;
                    allowed = card_click_allowed(&profile, owner_id.as_deref(), chat_id, clicker);
                }
                if !allowed {
                    tracing::info!(
                        scope,
                        action = action_name,
                        clicker,
                        "bridge card callback denied by access policy"
                    );
                    return Some(locale.t("chat.action.expired", &[]));
                }
            }
        }
        match action_name {
            "stop" => {
                let (stopped, _dropped) = self.stop_scope(scope);
                Some(if stopped {
                    locale.t("chat.task.stopped", &[])
                } else {
                    locale.t("chat.task.none_running", &[])
                })
            }
            name if name.starts_with("lang:") => {
                crate::commands::settings::language::handle_card_action(
                    self,
                    scope,
                    name,
                    action.card_context.as_ref(),
                )
                .await
            }
            name if name.starts_with("task_") || name == "tool_stop" => {
                crate::commands::coding::task::handle_card_action(self, scope, name, value).await
            }
            name if name == "resume_page" || name == "resume_use" => {
                crate::commands::handle_resume_card_action(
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
                self.handle_permission_action(scope, name, value, clicker, locale)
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
                    locale,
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
        locale: larkline_i18n::Localizer,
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
            return Some(locale.t("chat.action.expired", &[]));
        }
        if clicker != parsed.operator {
            return Some(locale.t("chat.permission.initiator_only", &[]));
        }
        let broker = {
            let active = lock(&self.active);
            active
                .get(scope)
                .filter(|run| run.id == parsed.run_id)
                .and_then(|run| run.interactions.clone())
        };
        let Some(broker) = broker else {
            return Some(locale.t("chat.permission.expired", &[]));
        };
        if broker.operator != parsed.operator {
            return Some(locale.t("chat.permission.initiator_only", &[]));
        }
        let id = InteractionId::new(parsed.request_id);
        let pending = self.permissions.get_interaction(&id).await.ok().flatten()?;
        let InteractionPayload::Permission(request) = pending.payload else {
            return Some(locale.t("chat.permission.kind_mismatch", &[]));
        };
        let option = request.options.get(parsed.option_index)?;
        let decision = crate::permissions::decision_for_option(option);
        let provider_option_id = crate::permissions::provider_option_id_for(option);
        let resolution = self
            .permissions
            .resolve_permission(&id, clicker, decision, Some(&provider_option_id))
            .await
            .ok()?;
        if !resolution.applied {
            return Some(locale.t("chat.permission.handled", &[]));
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
            return Some(locale.t("chat.permission.expired", &[]));
        }
        Some(locale.t("chat.permission.choice_received", &[]))
    }

    /// Forward a unified question option/submit click to the active run.
    pub(super) async fn handle_question_action(
        &self,
        scope: &str,
        action_name: &str,
        value: &serde_json::Map<String, Value>,
        form_value: Option<&Value>,
        clicker: &str,
        locale: larkline_i18n::Localizer,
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
            return Some(locale.t("chat.action.expired", &[]));
        }
        if clicker != parsed.operator {
            return Some(locale.t("chat.question.initiator_only", &[]));
        }
        let broker = {
            let active = lock(&self.active);
            active
                .get(scope)
                .filter(|run| run.id == parsed.run_id)
                .and_then(|run| run.interactions.clone())
        };
        let Some(broker) = broker else {
            return Some(locale.t("chat.question.expired", &[]));
        };
        if broker.operator != parsed.operator {
            return Some(locale.t("chat.question.expired", &[]));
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
        // Validate that a submission has at least a non-empty typed answer
        // or was pre-filled via option buttons; note option-button selections
        // live inside `handle_unified_question`, so only check empty submits
        // when the form has no typed values and no option choices can exist.
        if broker
            .tx
            .send(InteractionDecision::Question {
                request_id: parsed.request_id.to_string(),
                question_index: parsed.question_index,
                option_index: parsed.option_index,
                submit: parsed.submit,
                texts: texts.clone(),
                by: clicker.to_string(),
            })
            .is_err()
        {
            return Some(locale.t("chat.question.expired", &[]));
        }
        Some(if parsed.submit {
            locale.t("chat.question.submitted", &[])
        } else {
            locale.t("chat.question.choice_recorded", &[])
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

        let requested_scope = value
            .get("scope")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty() && scope_belongs_to_chat(s, chat_id))
            .unwrap_or(chat_id);
        let expected = CallbackExpected {
            // The Rust bridge keeps no TypeScript run ids or policy
            // fingerprints, so it cannot bind those; see the callback docs.
            run_id: None,
            scope: requested_scope.to_string(),
            chat_id: chat_id.to_string(),
            operator_open_id: operator.to_string(),
            action: AGENT_CALLBACK_ACTION.to_string(),
            policy_fingerprint: None,
        };
        let verified_payload = match auth.verify(token, &expected) {
            Ok(payload) => {
                tracing::info!(
                    scope = %payload.s,
                    operator = %operator,
                    run_id = %payload.r,
                    "verified agent card callback"
                );
                payload
            }
            Err(reason) => {
                tracing::warn!(
                    scope = requested_scope,
                    operator,
                    reason = reason.as_str(),
                    "rejected agent card callback"
                );
                return None;
            }
        };

        let profile = self.live_profile();
        let mut allowed = card_click_allowed(&profile, None, chat_id, operator);
        if !allowed && profile.mode != crate::config::ProfileMode::Team {
            let owner_id = self.runtime_owner_id(&profile).await;
            allowed = card_click_allowed(&profile, owner_id.as_deref(), chat_id, operator);
        }
        if !allowed {
            tracing::info!(
                scope = requested_scope,
                operator,
                "card-click denied by access policy"
            );
            return None;
        }

        // Preserve topic thread isolation when the signed callback scope is a
        // topic scope (`chat_id:thread_id`).
        let thread_id = verified_payload
            .s
            .strip_prefix(chat_id)
            .and_then(|rest| rest.strip_prefix(':'))
            .filter(|thread| !thread.is_empty())
            .map(str::to_string);

        // Strip the bridge markers so the agent only sees the fields it set
        // (plus CardKit form values, mirroring the TypeScript forwarder).
        let payload = strip_callback_markers(value, action.action.form_value.as_ref());
        let text = format!("[card-click] {payload}");
        tracing::info!(
            scope = %verified_payload.s,
            chars = text.chars().count(),
            "forwarding card click to the agent"
        );
        self.enqueue(card_click_message(
            action,
            chat_id,
            thread_id,
            operator,
            Some(&verified_payload.n),
            text,
        ));
        None
    }
}
