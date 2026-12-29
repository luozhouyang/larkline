use super::*;

impl CoreRuntime {
    pub(super) fn wizard_button(
        &self,
        wizard: &PendingWizard,
        label: impl Into<String>,
        action: WizardAction,
        selected: bool,
        disabled: bool,
        note: Option<String>,
    ) -> NewSessionCardButton {
        let action_name = action.encode();
        let token = self.callback_tokens().sign(&wizard.scope, &action_name);
        NewSessionCardButton::new(label, action_name, token)
            .selected(selected)
            .disabled(disabled, note)
    }

    pub(super) async fn render_wizard_step1_card(
        &self,
        wizard: &PendingWizard,
        error: Option<&str>,
    ) -> Result<RenderedCard, String> {
        let project_entries = self.projects_store().list().await.unwrap_or_default();
        let project_buttons: Vec<NewSessionCardButton> = project_entries
            .iter()
            .map(|entry| {
                let selected = wizard.selected_project.as_deref() == Some(entry.name.as_str());
                let action = WizardAction::SelectProject {
                    request_id: wizard.request_id.clone(),
                    value: entry.name.clone(),
                };
                self.wizard_button(wizard, entry.name.clone(), action, selected, false, None)
            })
            .collect();
        let profile = self.live_profile();
        let mut kinds = profile.enabled_agents();
        if kinds.is_empty() {
            kinds = AgentKind::ALL.to_vec();
        }
        if !kinds.contains(&wizard.selected_agent) {
            kinds.insert(0, wizard.selected_agent);
        }
        let cwd_path = wizard.selected_cwd.as_deref().map(PathBuf::from);
        let mut agent_buttons = Vec::new();
        for kind in kinds {
            let caps = self
                .agent_registry()
                .capabilities(kind, cwd_path.as_deref())
                .await;
            let available = caps.available;
            let note = if available {
                None
            } else {
                Some(
                    caps.unavailable_reason
                        .clone()
                        .filter(|reason| !reason.trim().is_empty())
                        .unwrap_or_else(|| "当前不可用".to_string()),
                )
            };
            let action = WizardAction::SelectAgent {
                request_id: wizard.request_id.clone(),
                value: agent_action_value(kind).to_string(),
            };
            agent_buttons.push(self.wizard_button(
                wizard,
                kind.display_name(),
                action,
                kind == wizard.selected_agent,
                !available,
                note,
            ));
        }
        let project_label = wizard
            .selected_project
            .clone()
            .unwrap_or_else(|| "新会话".to_string());
        let current_group = wizard
            .group_name
            .clone()
            .unwrap_or_else(|| default_group_name(&project_label, wizard.selected_agent));
        let next_action = WizardAction::Next {
            request_id: wizard.request_id.clone(),
        }
        .encode();
        let next_token = self.callback_tokens().sign(&wizard.scope, &next_action);
        let cancel_action = WizardAction::Cancel {
            request_id: wizard.request_id.clone(),
        }
        .encode();
        let cancel_token = self.callback_tokens().sign(&wizard.scope, &cancel_action);
        let locale = self.display_locale_for_scope(&wizard.scope).await;
        Ok(self
            .cards
            .new_session_step1_card(&NewSessionStep1CardInput {
                locale,
                scope: &wizard.scope,
                operator: &wizard.operator,
                request_id: &wizard.request_id,
                group_name: wizard.group_name.as_deref().unwrap_or(""),
                group_name_placeholder: &current_group,
                selected_project: wizard.selected_project.as_deref(),
                selected_cwd: wizard.selected_cwd.as_deref(),
                projects: &project_buttons,
                agents: &agent_buttons,
                next_action: &next_action,
                next_token: &next_token,
                cancel_action: &cancel_action,
                cancel_token: &cancel_token,
                error,
            }))
    }

    pub(super) async fn render_wizard_step2_card(
        &self,
        wizard: &PendingWizard,
        error: Option<&str>,
    ) -> Result<RenderedCard, String> {
        let cwd_path = wizard.selected_cwd.as_deref().map(PathBuf::from);
        let caps = self
            .agent_registry()
            .capabilities(wizard.selected_agent, cwd_path.as_deref())
            .await;
        let mut model_options = caps.models.clone();
        if model_options.is_empty() {
            model_options.push(default_option());
        }
        if !model_options.iter().any(|option| option.is_default) {
            model_options.insert(0, default_option());
        }
        let model_buttons: Vec<NewSessionCardButton> = model_options
            .iter()
            .map(|option| {
                let value = option
                    .id
                    .clone()
                    .unwrap_or_else(|| DEFAULT_OPTION_ACTION_VALUE.to_string());
                let action = WizardAction::SelectModel {
                    request_id: wizard.request_id.clone(),
                    value,
                };
                self.wizard_button(
                    wizard,
                    option.label.clone(),
                    action,
                    option.id.as_deref() == wizard.selected_model.as_deref(),
                    false,
                    None,
                )
            })
            .collect();
        let mut effort_options = caps.efforts.clone();
        if !effort_options.is_empty() && !effort_options.iter().any(|option| option.is_default) {
            effort_options.insert(0, default_option());
        }
        let effort_buttons: Vec<NewSessionCardButton> =
            if effort_options.is_empty() || effort_options.iter().all(|option| option.is_default) {
                Vec::new()
            } else {
                effort_options
                    .iter()
                    .map(|option| {
                        let value = option
                            .id
                            .clone()
                            .unwrap_or_else(|| DEFAULT_OPTION_ACTION_VALUE.to_string());
                        let action = WizardAction::SelectEffort {
                            request_id: wizard.request_id.clone(),
                            value,
                        };
                        self.wizard_button(
                            wizard,
                            option.label.clone(),
                            action,
                            option.id.as_deref() == wizard.selected_effort.as_deref(),
                            false,
                            None,
                        )
                    })
                    .collect()
            };
        let project_label = wizard.selected_project.as_deref().unwrap_or("未选择");
        let cwd_text = wizard.selected_cwd.as_deref().unwrap_or("未选择");
        let group_name = wizard
            .group_name
            .clone()
            .unwrap_or_else(|| default_group_name(project_label, wizard.selected_agent));
        let model_label = option_label(&model_options, wizard.selected_model.as_deref());
        let effort_label = if effort_options.is_empty() {
            "跟随默认".to_string()
        } else {
            option_label(&effort_options, wizard.selected_effort.as_deref())
        };
        let summary = format!(
            "**摘要**\n- 群名：{group_name}\n- 项目：{project_label}\n- 工作目录：`{cwd_text}`\n- Agent：{}\n- 模型：{model_label}\n- 思考强度：{effort_label}",
            wizard.selected_agent.display_name()
        );
        let confirm_action = WizardAction::Confirm {
            request_id: wizard.request_id.clone(),
        }
        .encode();
        let confirm_token = self.callback_tokens().sign(&wizard.scope, &confirm_action);
        let back_action = WizardAction::Back {
            request_id: wizard.request_id.clone(),
        }
        .encode();
        let back_token = self.callback_tokens().sign(&wizard.scope, &back_action);
        let cancel_action = WizardAction::Cancel {
            request_id: wizard.request_id.clone(),
        }
        .encode();
        let cancel_token = self.callback_tokens().sign(&wizard.scope, &cancel_action);
        let locale = self.display_locale_for_scope(&wizard.scope).await;
        Ok(self
            .cards
            .new_session_step2_card(&NewSessionStep2CardInput {
                locale,
                scope: &wizard.scope,
                operator: &wizard.operator,
                request_id: &wizard.request_id,
                summary: &summary,
                models: &model_buttons,
                efforts: &effort_buttons,
                confirm_action: &confirm_action,
                confirm_token: &confirm_token,
                back_action: &back_action,
                back_token: &back_token,
                cancel_action: &cancel_action,
                cancel_token: &cancel_token,
                error,
            }))
    }

    pub(super) async fn render_wizard_error_card(
        &self,
        wizard: &PendingWizard,
        error: &str,
    ) -> RenderedCard {
        let locale = self.display_locale_for_scope(&wizard.scope).await;
        let retry_action = WizardAction::Retry {
            request_id: wizard.request_id.clone(),
        }
        .encode();
        let retry_token = self.callback_tokens().sign(&wizard.scope, &retry_action);
        let back_action = WizardAction::Back {
            request_id: wizard.request_id.clone(),
        }
        .encode();
        let back_token = self.callback_tokens().sign(&wizard.scope, &back_action);
        let cancel_action = WizardAction::Cancel {
            request_id: wizard.request_id.clone(),
        }
        .encode();
        let cancel_token = self.callback_tokens().sign(&wizard.scope, &cancel_action);
        self.cards
            .new_session_error_card(&NewSessionErrorCardInput {
                locale,
                scope: &wizard.scope,
                operator: &wizard.operator,
                request_id: &wizard.request_id,
                error,
                retry_action: &retry_action,
                retry_token: &retry_token,
                back_action: &back_action,
                back_token: &back_token,
                cancel_action: &cancel_action,
                cancel_token: &cancel_token,
            })
    }

    pub(super) async fn render_wizard_committed_error_card(
        &self,
        created: &NewSessionCreated,
        error: &str,
    ) -> RenderedCard {
        let locale = self.display_locale_for_scope(&created.chat_id).await;
        let cwd_text = created.cwd.to_string_lossy().to_string();
        let summary = NewSessionSummaryCardInput {
            locale,
            group_name: &created.group_name,
            chat_id: if created.chat_id.trim().is_empty() {
                "未知"
            } else {
                created.chat_id.as_str()
            },
            project: &created.project_label,
            cwd: &cwd_text,
            agent: created.agent.display_name(),
            model: created.model.as_deref().unwrap_or("跟随默认"),
            effort: created.effort.as_deref().unwrap_or("跟随默认"),
        };
        self.cards.new_session_committed_error_card(&summary, error)
    }

    pub(super) async fn render_wizard_created_card(
        &self,
        created: &NewSessionCreated,
    ) -> RenderedCard {
        let locale = self.display_locale_for_scope(&created.chat_id).await;
        let cwd_text = created.cwd.to_string_lossy().to_string();
        let summary = NewSessionSummaryCardInput {
            locale,
            group_name: &created.group_name,
            chat_id: &created.chat_id,
            project: &created.project_label,
            cwd: &cwd_text,
            agent: created.agent.display_name(),
            model: created.model.as_deref().unwrap_or("跟随默认"),
            effort: created.effort.as_deref().unwrap_or("跟随默认"),
        };
        self.cards.new_session_created_card(&summary)
    }

    pub(super) async fn update_wizard_card(
        &self,
        wizard: &PendingWizard,
        card_context: Option<&CardActionContext>,
        card: RenderedCard,
    ) {
        let message_id = card_context
            .and_then(|context| context.open_message_id.as_deref())
            .filter(|id| !id.is_empty());
        if let Some(message_id) = message_id {
            match self.transport.update_card_message(message_id, &card).await {
                Ok(()) => return,
                Err(error) => tracing::warn!(
                    error = %error,
                    message_id,
                    "cannot update new-session wizard card; sending a new card"
                ),
            }
        }
        match reply::send_card(
            &*self.transport,
            &wizard.scope,
            &wizard.chat_id,
            wizard.source_message_id.as_deref(),
            &card,
        )
        .await
        {
            Ok(message_id) => self
                .new_session_broker()
                .set_card_message_id(&wizard.request_id, message_id.0),
            Err(error) => tracing::warn!(
                error = %error,
                "cannot send new-session wizard card"
            ),
        }
    }

    pub(super) async fn show_step1_error(
        &self,
        wizard: &PendingWizard,
        card_context: Option<&CardActionContext>,
        error: &str,
    ) {
        if let Ok(card) = self.render_wizard_step1_card(wizard, Some(error)).await {
            self.update_wizard_card(wizard, card_context, card).await;
        }
    }

    pub(super) async fn show_step2_error(
        &self,
        wizard: &PendingWizard,
        card_context: Option<&CardActionContext>,
        error: &str,
    ) {
        if let Ok(card) = self.render_wizard_step2_card(wizard, Some(error)).await {
            self.update_wizard_card(wizard, card_context, card).await;
        }
    }

    pub(super) async fn fail_wizard(
        &self,
        wizard: &PendingWizard,
        card_context: Option<&CardActionContext>,
        error: String,
    ) {
        let updated = self
            .new_session_broker()
            .mark_failed(&wizard.request_id, error.clone())
            .unwrap_or_else(|| wizard.clone());
        let text = larkline_i18n::translate_text(
            self.display_locale_for_scope(&updated.scope).await,
            &format!("❌ 创建会话失败：{error}"),
        );
        if let Err(send_error) = reply::send_text(
            &*self.transport,
            &updated.scope,
            &updated.chat_id,
            updated.source_message_id.as_deref(),
            text,
        )
        .await
        {
            tracing::warn!(
                error = %send_error,
                "cannot send new-session failure reply"
            );
        }
        let card = self.render_wizard_error_card(&updated, &error).await;
        self.update_wizard_card(&updated, card_context, card).await;
    }

    pub(super) async fn handle_wizard_next(
        &self,
        request_id: &str,
        operator: &str,
        scope: &str,
        snapshot: &PendingWizard,
        form_value: Option<&Value>,
        card_context: Option<&CardActionContext>,
    ) -> Option<String> {
        if snapshot.step != WizardStep::Step1 {
            return Some("操作已失效，请重新发起。".to_string());
        }
        let form = form_value.and_then(Value::as_object);
        let group_input = form
            .and_then(|form| form.get("group_name"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string);
        let project_input = form
            .and_then(|form| form.get("project"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string);
        let save_project_input = form
            .and_then(|form| form.get("project_name"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string);
        let new_group_name = match group_input.as_deref() {
            Some(name) => match validate_group_name(name) {
                Ok(name) => Some(name),
                Err(error) => {
                    self.show_step1_error(snapshot, card_context, &error).await;
                    return Some(error);
                }
            },
            None => snapshot.group_name.clone(),
        };
        let resolved_project = match project_input.as_deref() {
            Some(project) => {
                match self
                    .resolve_project_input(project, save_project_input.as_deref())
                    .await
                {
                    Ok(project) => project,
                    Err(error) => {
                        self.show_step1_error(snapshot, card_context, &error).await;
                        return Some(error);
                    }
                }
            }
            None => match self.resolve_pending_project(snapshot).await {
                Ok(project) => project,
                Err(error) => {
                    self.show_step1_error(snapshot, card_context, &error).await;
                    return Some(error);
                }
            },
        };
        let caps = self
            .agent_registry()
            .capabilities(
                snapshot.selected_agent,
                Some(resolved_project.canonical.as_path()),
            )
            .await;
        if !caps.available {
            let error = validate_selection(&caps, None, None)
                .err()
                .map(|error| error.to_string())
                .unwrap_or_else(|| {
                    format!("{} 当前不可用", snapshot.selected_agent.display_name())
                });
            self.show_step1_error(snapshot, card_context, &error).await;
            return Some(error);
        }
        let model = snapshot
            .selected_model
            .clone()
            .filter(|model| caps.has_model(model));
        let effort = snapshot
            .selected_effort
            .clone()
            .filter(|effort| caps.has_effort(effort));
        let project_label = resolved_project.label.clone();
        let cwd_text = resolved_project.canonical.to_string_lossy().to_string();
        let save_name = resolved_project.save.as_ref().map(|save| save.name.clone());
        let updated = match self.new_session_broker().update_editable(
            request_id,
            operator,
            scope,
            &snapshot.chat_id,
            move |wizard| {
                wizard.selected_project = Some(project_label);
                wizard.selected_cwd = Some(cwd_text);
                wizard.save_project_name = save_name;
                wizard.group_name = new_group_name;
                wizard.selected_model = model;
                wizard.selected_effort = effort;
                wizard.step = WizardStep::Step2;
                wizard.state = WizardState::Pending;
                wizard.error = None;
                Ok(())
            },
        ) {
            Ok(wizard) => wizard,
            Err(rejection) => return Some(broker_rejection_message(rejection)),
        };
        match self.render_wizard_step2_card(&updated, None).await {
            Ok(card) => self.update_wizard_card(&updated, card_context, card).await,
            Err(error) => {
                self.show_step1_error(snapshot, card_context, &error).await;
                return Some(error);
            }
        }
        Some("请选择模型与思考强度。".to_string())
    }

    pub(super) async fn handle_wizard_select_project(
        &self,
        request_id: &str,
        operator: &str,
        scope: &str,
        snapshot: &PendingWizard,
        value: &str,
        card_context: Option<&CardActionContext>,
    ) -> Option<String> {
        if snapshot.step != WizardStep::Step1 {
            return Some("操作已失效，请重新发起。".to_string());
        }
        let project = match self.resolve_project_input(value, None).await {
            Ok(project) => project,
            Err(error) => {
                self.show_step1_error(snapshot, card_context, &error).await;
                return Some(error);
            }
        };
        let caps = self
            .agent_registry()
            .capabilities(snapshot.selected_agent, Some(project.canonical.as_path()))
            .await;
        let model = snapshot
            .selected_model
            .clone()
            .filter(|model| caps.has_model(model));
        let effort = snapshot
            .selected_effort
            .clone()
            .filter(|effort| caps.has_effort(effort));
        let label = project.label.clone();
        let cwd_text = project.canonical.to_string_lossy().to_string();
        let save_name = project.save.as_ref().map(|save| save.name.clone());
        let updated = match self.new_session_broker().update_editable(
            request_id,
            operator,
            scope,
            &snapshot.chat_id,
            move |wizard| {
                wizard.selected_project = Some(label);
                wizard.selected_cwd = Some(cwd_text);
                wizard.save_project_name = save_name;
                wizard.selected_model = model;
                wizard.selected_effort = effort;
                wizard.state = WizardState::Pending;
                wizard.error = None;
                Ok(())
            },
        ) {
            Ok(wizard) => wizard,
            Err(rejection) => return Some(broker_rejection_message(rejection)),
        };
        match self.render_wizard_step1_card(&updated, None).await {
            Ok(card) => self.update_wizard_card(&updated, card_context, card).await,
            Err(error) => return Some(error),
        }
        Some(format!(
            "已选择项目「{}」。",
            updated.selected_project.as_deref().unwrap_or(value)
        ))
    }

    pub(super) async fn handle_wizard_select_agent(
        &self,
        request_id: &str,
        operator: &str,
        scope: &str,
        snapshot: &PendingWizard,
        value: &str,
        card_context: Option<&CardActionContext>,
    ) -> Option<String> {
        if snapshot.step != WizardStep::Step1 {
            return Some("操作已失效，请重新发起。".to_string());
        }
        let Some(kind) = AgentKind::ALL
            .into_iter()
            .find(|kind| agent_action_value(*kind) == value)
        else {
            return Some("操作已失效，请重新发起。".to_string());
        };
        if let Err(error) = ensure_agent_enabled(&self.live_profile(), kind) {
            self.show_step1_error(snapshot, card_context, &error).await;
            return Some(error);
        }
        let cwd_path = snapshot.selected_cwd.as_deref().map(PathBuf::from);
        let caps = self
            .agent_registry()
            .capabilities(kind, cwd_path.as_deref())
            .await;
        if !caps.available {
            let error = validate_selection(&caps, None, None)
                .err()
                .map(|error| error.to_string())
                .unwrap_or_else(|| format!("{} 当前不可用", kind.display_name()));
            self.show_step1_error(snapshot, card_context, &error).await;
            return Some(error);
        }
        let model = snapshot
            .selected_model
            .clone()
            .filter(|model| caps.has_model(model));
        let effort = snapshot
            .selected_effort
            .clone()
            .filter(|effort| caps.has_effort(effort));
        let updated = match self.new_session_broker().update_editable(
            request_id,
            operator,
            scope,
            &snapshot.chat_id,
            move |wizard| {
                wizard.selected_agent = kind;
                wizard.selected_model = model;
                wizard.selected_effort = effort;
                wizard.state = WizardState::Pending;
                wizard.error = None;
                Ok(())
            },
        ) {
            Ok(wizard) => wizard,
            Err(rejection) => return Some(broker_rejection_message(rejection)),
        };
        match self.render_wizard_step1_card(&updated, None).await {
            Ok(card) => self.update_wizard_card(&updated, card_context, card).await,
            Err(error) => return Some(error),
        }
        Some(format!("已选择 {}。", kind.display_name()))
    }

    pub(super) async fn handle_wizard_select_model(
        &self,
        request_id: &str,
        operator: &str,
        scope: &str,
        snapshot: &PendingWizard,
        value: &str,
        card_context: Option<&CardActionContext>,
    ) -> Option<String> {
        if snapshot.step != WizardStep::Step2 {
            return Some("操作已失效，请重新发起。".to_string());
        }
        let selected = if value == DEFAULT_OPTION_ACTION_VALUE {
            None
        } else {
            normalize_selection_value(value)
        };
        let cwd_path = snapshot.selected_cwd.as_deref().map(PathBuf::from);
        let caps = self
            .agent_registry()
            .capabilities(snapshot.selected_agent, cwd_path.as_deref())
            .await;
        if !caps.available {
            let error = validate_selection(&caps, None, None)
                .err()
                .map(|error| error.to_string())
                .unwrap_or_else(|| {
                    format!("{} 当前不可用", snapshot.selected_agent.display_name())
                });
            self.show_step2_error(snapshot, card_context, &error).await;
            return Some(error);
        }
        if let Some(model) = selected.as_deref()
            && !caps.has_model(model)
        {
            let error = format!(
                "{} 不支持模型 `{model}`。",
                snapshot.selected_agent.display_name()
            );
            self.show_step2_error(snapshot, card_context, &error).await;
            return Some(error);
        }
        let updated = match self.new_session_broker().update_editable(
            request_id,
            operator,
            scope,
            &snapshot.chat_id,
            move |wizard| {
                wizard.selected_model = selected;
                wizard.state = WizardState::Pending;
                wizard.error = None;
                Ok(())
            },
        ) {
            Ok(wizard) => wizard,
            Err(rejection) => return Some(broker_rejection_message(rejection)),
        };
        match self.render_wizard_step2_card(&updated, None).await {
            Ok(card) => self.update_wizard_card(&updated, card_context, card).await,
            Err(error) => return Some(error),
        }
        Some("已选择模型。".to_string())
    }

    pub(super) async fn handle_wizard_select_effort(
        &self,
        request_id: &str,
        operator: &str,
        scope: &str,
        snapshot: &PendingWizard,
        value: &str,
        card_context: Option<&CardActionContext>,
    ) -> Option<String> {
        if snapshot.step != WizardStep::Step2 {
            return Some("操作已失效，请重新发起。".to_string());
        }
        let selected = if value == DEFAULT_OPTION_ACTION_VALUE {
            None
        } else {
            normalize_selection_value(value)
        };
        let cwd_path = snapshot.selected_cwd.as_deref().map(PathBuf::from);
        let caps = self
            .agent_registry()
            .capabilities(snapshot.selected_agent, cwd_path.as_deref())
            .await;
        if !caps.available {
            let error = validate_selection(&caps, None, None)
                .err()
                .map(|error| error.to_string())
                .unwrap_or_else(|| {
                    format!("{} 当前不可用", snapshot.selected_agent.display_name())
                });
            self.show_step2_error(snapshot, card_context, &error).await;
            return Some(error);
        }
        if let Some(effort) = selected.as_deref()
            && !caps.has_effort(effort)
        {
            let error = format!(
                "{} 不支持思考强度 `{effort}`。",
                snapshot.selected_agent.display_name()
            );
            self.show_step2_error(snapshot, card_context, &error).await;
            return Some(error);
        }
        let updated = match self.new_session_broker().update_editable(
            request_id,
            operator,
            scope,
            &snapshot.chat_id,
            move |wizard| {
                wizard.selected_effort = selected;
                wizard.state = WizardState::Pending;
                wizard.error = None;
                Ok(())
            },
        ) {
            Ok(wizard) => wizard,
            Err(rejection) => return Some(broker_rejection_message(rejection)),
        };
        match self.render_wizard_step2_card(&updated, None).await {
            Ok(card) => self.update_wizard_card(&updated, card_context, card).await,
            Err(error) => return Some(error),
        }
        Some("已选择思考强度。".to_string())
    }

    pub(super) async fn handle_wizard_back(
        &self,
        request_id: &str,
        operator: &str,
        scope: &str,
        snapshot: &PendingWizard,
        card_context: Option<&CardActionContext>,
    ) -> Option<String> {
        let updated = match self.new_session_broker().update_editable(
            request_id,
            operator,
            scope,
            &snapshot.chat_id,
            |wizard| {
                wizard.step = WizardStep::Step1;
                wizard.state = WizardState::Pending;
                wizard.error = None;
                Ok(())
            },
        ) {
            Ok(wizard) => wizard,
            Err(rejection) => return Some(broker_rejection_message(rejection)),
        };
        match self.render_wizard_step1_card(&updated, None).await {
            Ok(card) => self.update_wizard_card(&updated, card_context, card).await,
            Err(error) => return Some(error),
        }
        Some("已返回上一步。".to_string())
    }

    pub(super) async fn handle_wizard_cancel(
        &self,
        request_id: &str,
        operator: &str,
        scope: &str,
        snapshot: &PendingWizard,
        card_context: Option<&CardActionContext>,
    ) -> Option<String> {
        match self
            .new_session_broker()
            .cancel(request_id, operator, scope, &snapshot.chat_id)
        {
            Ok(removed) => {
                let locale = self.display_locale_for_scope(&removed.scope).await;
                let card = self
                    .cards
                    .new_session_cancelled_card(locale, "未创建任何会话，也未写入设置。");
                self.update_wizard_card(&removed, card_context, card).await;
                Some("已取消创建会话。".to_string())
            }
            Err(BrokerRejection::Creating) => Some("正在创建会话，请稍候。".to_string()),
            Err(BrokerRejection::Done) => Some("会话已创建，无法取消。".to_string()),
            Err(rejection) => Some(broker_rejection_message(rejection)),
        }
    }

    pub(super) async fn handle_wizard_confirm(
        &self,
        request_id: &str,
        operator: &str,
        scope: &str,
        snapshot: &PendingWizard,
        card_context: Option<&CardActionContext>,
    ) -> Option<String> {
        let wizard = match self.new_session_broker().begin_create(
            request_id,
            operator,
            scope,
            &snapshot.chat_id,
        ) {
            Ok(wizard) => wizard,
            Err(rejection) => return Some(broker_rejection_message(rejection)),
        };
        let resolved = match self.revalidate_wizard_selection(&wizard).await {
            Ok(resolved) => resolved,
            Err(error) => {
                self.fail_wizard(&wizard, card_context, error.clone()).await;
                return Some(format!("创建会话失败：{error}"));
            }
        };
        let provisioned = match self.provision_new_session_group(&resolved).await {
            Ok(created) => created,
            Err(error) => {
                self.fail_wizard(&wizard, card_context, error.clone()).await;
                return Some(format!("创建会话失败：{error}"));
            }
        };
        // The group exists now: transition to the terminal committed state
        // before any persistence work so no retry (or concurrent click) can
        // ever call create_group again, even if a store write fails.
        let created_chat = CreatedChat {
            chat_id: provisioned.chat_id.clone(),
            name: provisioned.name.clone(),
        };
        let committed = self
            .new_session_broker()
            .mark_committed(&wizard.request_id, created_chat.clone())
            .unwrap_or_else(|| {
                let mut wizard = wizard.clone();
                wizard.state = WizardState::Committed;
                wizard.created_chat = Some(created_chat.clone());
                wizard
            });
        let created = self.new_session_created_value(&resolved, &created_chat.chat_id);
        match self
            .persist_new_session_stores(&resolved, &created.chat_id)
            .await
        {
            Ok(()) => {
                let updated = self
                    .new_session_broker()
                    .mark_done(&wizard.request_id, created_chat)
                    .unwrap_or_else(|| {
                        let mut wizard = committed.clone();
                        wizard.state = WizardState::Done;
                        wizard
                    });
                self.send_new_session_success_effects(&resolved, &created)
                    .await;
                let card = self.render_wizard_created_card(&created).await;
                self.update_wizard_card(&updated, card_context, card).await;
                Some("会话已创建。".to_string())
            }
            Err(error) => {
                let updated = self
                    .new_session_broker()
                    .set_committed_error(&wizard.request_id, error.clone())
                    .unwrap_or_else(|| {
                        let mut wizard = committed.clone();
                        wizard.error = Some(error.clone());
                        wizard
                    });
                let text = larkline_i18n::translate_text(
                    self.display_locale_for_scope(&updated.scope).await,
                    &format!("⚠️ {error}"),
                );
                if let Err(send_error) = reply::send_text(
                    &*self.transport,
                    &updated.scope,
                    &updated.chat_id,
                    updated.source_message_id.as_deref(),
                    text,
                )
                .await
                {
                    tracing::warn!(
                        error = %send_error,
                        "cannot send new-session persistence failure reply"
                    );
                }
                let card = self
                    .render_wizard_committed_error_card(&created, &error)
                    .await;
                self.update_wizard_card(&updated, card_context, card).await;
                Some(error)
            }
        }
    }
}
