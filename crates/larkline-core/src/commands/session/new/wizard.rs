use super::*;

#[derive(Clone, Copy)]
pub(super) struct WizardActionContext<'a> {
    pub request_id: &'a str,
    pub operator: &'a str,
    pub scope: &'a str,
    pub snapshot: &'a PendingWizard,
    pub card_context: Option<&'a CardActionContext>,
    pub locale: larkline_i18n::Localizer,
}

impl CoreRuntime {
    /// Reload the profile from disk before rendering/acting on the wizard so a
    /// newly added agent appears in the card list without a bridge restart.
    /// Failures keep the last known profile.
    pub(super) fn refresh_profile_for_agent_list(&self, locale: larkline_i18n::Localizer) {
        if let Err(error) = self.reload_profile_with_locale(locale) {
            tracing::warn!(
                error = %error,
                "cannot reload profile for new-session agent list; keeping last known profile"
            );
        }
    }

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
        locale: larkline_i18n::Localizer,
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
            kinds = larkline_kernel::provider_catalog::default_enabled_ids();
        }
        if !kinds.contains(&wizard.selected_agent) {
            kinds.insert(0, wizard.selected_agent);
        }
        let cwd_path = wizard.selected_cwd.as_deref().map(PathBuf::from);
        let mut agent_buttons = Vec::new();
        for kind in kinds {
            let caps = self
                .agent_registry()
                .capabilities(kind, cwd_path.as_deref(), locale)
                .await;
            let available = caps.available;
            let note = if available {
                None
            } else {
                Some(
                    caps.unavailable_reason
                        .clone()
                        .filter(|reason| !reason.trim().is_empty())
                        .unwrap_or_else(|| {
                            locale.t("commands.session.new.currently_unavailable", &[])
                        }),
                )
            };
            let action = WizardAction::SelectAgent {
                request_id: wizard.request_id.clone(),
                value: agent_action_value(kind).to_string(),
            };
            let display_name = crate::commands::provider_display_name(&profile, kind);
            agent_buttons.push(self.wizard_button(
                wizard,
                &display_name,
                action,
                kind == wizard.selected_agent,
                !available,
                note,
            ));
        }
        let project_label = wizard
            .selected_project
            .clone()
            .unwrap_or_else(|| locale.t("commands.session.new.default_group_name", &[]));
        let current_group = wizard
            .group_name
            .clone()
            .unwrap_or_else(|| default_group_name(&project_label, wizard.selected_agent, locale));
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
        locale: larkline_i18n::Localizer,
    ) -> Result<RenderedCard, String> {
        let cwd_path = wizard.selected_cwd.as_deref().map(PathBuf::from);
        let caps = self
            .agent_registry()
            .capabilities(wizard.selected_agent, cwd_path.as_deref(), locale)
            .await;
        let mut model_options = caps.models.clone();
        if model_options.is_empty() {
            model_options.push(default_option(locale));
        }
        if !model_options.iter().any(|option| option.is_default) {
            model_options.insert(0, default_option(locale));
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
            effort_options.insert(0, default_option(locale));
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
        let not_selected = locale.t("commands.session.new.not_selected", &[]);
        let project_label = wizard.selected_project.as_deref().unwrap_or(&not_selected);
        let cwd_text = wizard.selected_cwd.as_deref().unwrap_or(&not_selected);
        let group_name = wizard
            .group_name
            .clone()
            .unwrap_or_else(|| default_group_name(project_label, wizard.selected_agent, locale));
        let model_label = option_label(&model_options, wizard.selected_model.as_deref(), locale);
        let effort_label = if effort_options.is_empty() {
            locale.t("commands.session.follow_default", &[])
        } else {
            option_label(&effort_options, wizard.selected_effort.as_deref(), locale)
        };
        let summary = larkline_i18n::tr!(
            locale,
            "commands.session.new.summary",
            group_name = group_name,
            project_label = project_label,
            cwd_text = cwd_text,
            agent = wizard.selected_agent.display_name(),
            model_label = model_label,
            effort_label = effort_label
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
        locale: larkline_i18n::Localizer,
    ) -> RenderedCard {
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
        locale: larkline_i18n::Localizer,
    ) -> RenderedCard {
        let cwd_text = created.cwd.to_string_lossy().to_string();
        let follow_default = locale.t("commands.session.follow_default", &[]);
        let created_agent = created.agent.display_name();
        let chat_id = if created.chat_id.trim().is_empty() {
            locale.t("commands.session.new.unknown", &[])
        } else {
            created.chat_id.clone()
        };
        let summary = NewSessionSummaryCardInput {
            locale,
            group_name: &created.group_name,
            chat_id: &chat_id,
            project: &created.project_label,
            cwd: &cwd_text,
            agent: &created_agent,
            model: created.model.as_deref().unwrap_or(&follow_default),
            effort: created.effort.as_deref().unwrap_or(&follow_default),
        };
        self.cards.new_session_committed_error_card(&summary, error)
    }

    pub(super) async fn render_wizard_created_card(
        &self,
        created: &NewSessionCreated,
        locale: larkline_i18n::Localizer,
    ) -> RenderedCard {
        let cwd_text = created.cwd.to_string_lossy().to_string();
        let follow_default = locale.t("commands.session.follow_default", &[]);
        let created_agent = created.agent.display_name();
        let summary = NewSessionSummaryCardInput {
            locale,
            group_name: &created.group_name,
            chat_id: &created.chat_id,
            project: &created.project_label,
            cwd: &cwd_text,
            agent: &created_agent,
            model: created.model.as_deref().unwrap_or(&follow_default),
            effort: created.effort.as_deref().unwrap_or(&follow_default),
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
        locale: larkline_i18n::Localizer,
    ) {
        if let Ok(card) = self
            .render_wizard_step1_card(wizard, Some(error), locale)
            .await
        {
            self.update_wizard_card(wizard, card_context, card).await;
        }
    }

    pub(super) async fn show_step2_error(
        &self,
        wizard: &PendingWizard,
        card_context: Option<&CardActionContext>,
        error: &str,
        locale: larkline_i18n::Localizer,
    ) {
        if let Ok(card) = self
            .render_wizard_step2_card(wizard, Some(error), locale)
            .await
        {
            self.update_wizard_card(wizard, card_context, card).await;
        }
    }

    pub(super) async fn fail_wizard(
        &self,
        wizard: &PendingWizard,
        card_context: Option<&CardActionContext>,
        error: String,
        locale: larkline_i18n::Localizer,
    ) {
        let updated = self
            .new_session_broker()
            .mark_failed(&wizard.request_id, error.clone())
            .unwrap_or_else(|| wizard.clone());
        let text = larkline_i18n::tr!(locale, "commands.session.new.failed_reply", error = error);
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
        let card = self
            .render_wizard_error_card(&updated, &error, locale)
            .await;
        self.update_wizard_card(&updated, card_context, card).await;
    }

    pub(super) async fn handle_wizard_next(
        &self,
        context: &WizardActionContext<'_>,
        form_value: Option<&Value>,
    ) -> Option<String> {
        let WizardActionContext {
            request_id,
            operator,
            scope,
            snapshot,
            card_context,
            locale,
        } = *context;
        if snapshot.step != WizardStep::Step1 {
            return Some(locale.t("commands.session.new.action_invalid", &[]));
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
            Some(name) => match validate_group_name(name, locale) {
                Ok(name) => Some(name),
                Err(error) => {
                    self.show_step1_error(snapshot, card_context, &error, locale)
                        .await;
                    return Some(error);
                }
            },
            None => snapshot.group_name.clone(),
        };
        let resolved_project = match project_input.as_deref() {
            Some(project) => {
                match self
                    .resolve_project_input(locale, project, save_project_input.as_deref())
                    .await
                {
                    Ok(project) => project,
                    Err(error) => {
                        self.show_step1_error(snapshot, card_context, &error, locale)
                            .await;
                        return Some(error);
                    }
                }
            }
            None => match self.resolve_pending_project(locale, snapshot).await {
                Ok(project) => project,
                Err(error) => {
                    self.show_step1_error(snapshot, card_context, &error, locale)
                        .await;
                    return Some(error);
                }
            },
        };
        let caps = self
            .agent_registry()
            .capabilities(
                snapshot.selected_agent,
                Some(resolved_project.canonical.as_path()),
                locale,
            )
            .await;
        if !caps.available {
            let error = validate_selection(&caps, None, None)
                .err()
                .map(|error| error.localized(locale))
                .unwrap_or_else(|| {
                    larkline_i18n::tr!(
                        locale,
                        "commands.session.new.agent_unavailable",
                        agent = snapshot.selected_agent.display_name()
                    )
                });
            self.show_step1_error(snapshot, card_context, &error, locale)
                .await;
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
            Err(rejection) => return Some(broker_rejection_message(rejection, locale)),
        };
        match self.render_wizard_step2_card(&updated, None, locale).await {
            Ok(card) => self.update_wizard_card(&updated, card_context, card).await,
            Err(error) => {
                self.show_step1_error(snapshot, card_context, &error, locale)
                    .await;
                return Some(error);
            }
        }
        Some(locale.t("commands.session.new.select_model_effort", &[]))
    }

    pub(super) async fn handle_wizard_select_project(
        &self,
        context: &WizardActionContext<'_>,
        value: &str,
    ) -> Option<String> {
        let WizardActionContext {
            request_id,
            operator,
            scope,
            snapshot,
            card_context,
            locale,
        } = *context;
        if snapshot.step != WizardStep::Step1 {
            return Some(locale.t("commands.session.new.action_invalid", &[]));
        }
        let project = match self.resolve_project_input(locale, value, None).await {
            Ok(project) => project,
            Err(error) => {
                self.show_step1_error(snapshot, card_context, &error, locale)
                    .await;
                return Some(error);
            }
        };
        let caps = self
            .agent_registry()
            .capabilities(
                snapshot.selected_agent,
                Some(project.canonical.as_path()),
                locale,
            )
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
            Err(rejection) => return Some(broker_rejection_message(rejection, locale)),
        };
        match self.render_wizard_step1_card(&updated, None, locale).await {
            Ok(card) => self.update_wizard_card(&updated, card_context, card).await,
            Err(error) => return Some(error),
        }
        Some(larkline_i18n::tr!(
            locale,
            "commands.session.new.project_selected",
            project = updated.selected_project.as_deref().unwrap_or(value)
        ))
    }

    pub(super) async fn handle_wizard_select_agent(
        &self,
        context: &WizardActionContext<'_>,
        value: &str,
    ) -> Option<String> {
        let WizardActionContext {
            request_id,
            operator,
            scope,
            snapshot,
            card_context,
            locale,
        } = *context;
        if snapshot.step != WizardStep::Step1 {
            return Some(locale.t("commands.session.new.action_invalid", &[]));
        }
        let profile = self.live_profile();
        let Some(kind) = crate::commands::resolve_provider_for_profile(&profile, value) else {
            return Some(locale.t("commands.session.new.action_invalid", &[]));
        };
        if let Err(error) = ensure_agent_enabled(&profile, kind, locale) {
            self.show_step1_error(snapshot, card_context, &error, locale)
                .await;
            return Some(error);
        }
        let cwd_path = snapshot.selected_cwd.as_deref().map(PathBuf::from);
        let caps = self
            .agent_registry()
            .capabilities(kind, cwd_path.as_deref(), locale)
            .await;
        if !caps.available {
            let error = validate_selection(&caps, None, None)
                .err()
                .map(|error| error.localized(locale))
                .unwrap_or_else(|| {
                    larkline_i18n::tr!(
                        locale,
                        "commands.session.new.agent_unavailable",
                        agent = kind.display_name()
                    )
                });
            self.show_step1_error(snapshot, card_context, &error, locale)
                .await;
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
            Err(rejection) => return Some(broker_rejection_message(rejection, locale)),
        };
        match self.render_wizard_step1_card(&updated, None, locale).await {
            Ok(card) => self.update_wizard_card(&updated, card_context, card).await,
            Err(error) => return Some(error),
        }
        Some(larkline_i18n::tr!(
            locale,
            "commands.session.new.agent_selected",
            agent = kind.display_name()
        ))
    }

    pub(super) async fn handle_wizard_select_model(
        &self,
        context: &WizardActionContext<'_>,
        value: &str,
    ) -> Option<String> {
        let WizardActionContext {
            request_id,
            operator,
            scope,
            snapshot,
            card_context,
            locale,
        } = *context;
        if snapshot.step != WizardStep::Step2 {
            return Some(locale.t("commands.session.new.action_invalid", &[]));
        }
        let selected = if value == DEFAULT_OPTION_ACTION_VALUE {
            None
        } else {
            normalize_selection_value(value)
        };
        let cwd_path = snapshot.selected_cwd.as_deref().map(PathBuf::from);
        let caps = self
            .agent_registry()
            .capabilities(snapshot.selected_agent, cwd_path.as_deref(), locale)
            .await;
        if !caps.available {
            let error = validate_selection(&caps, None, None)
                .err()
                .map(|error| error.localized(locale))
                .unwrap_or_else(|| {
                    larkline_i18n::tr!(
                        locale,
                        "commands.session.new.agent_unavailable",
                        agent = snapshot.selected_agent.display_name()
                    )
                });
            self.show_step2_error(snapshot, card_context, &error, locale)
                .await;
            return Some(error);
        }
        if let Some(model) = selected.as_deref()
            && !caps.has_model(model)
        {
            let error = larkline_i18n::tr!(
                locale,
                "commands.session.new.model_unsupported",
                agent = snapshot.selected_agent.display_name(),
                model = model
            );
            self.show_step2_error(snapshot, card_context, &error, locale)
                .await;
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
            Err(rejection) => return Some(broker_rejection_message(rejection, locale)),
        };
        match self.render_wizard_step2_card(&updated, None, locale).await {
            Ok(card) => self.update_wizard_card(&updated, card_context, card).await,
            Err(error) => return Some(error),
        }
        Some(locale.t("commands.session.new.model_selected", &[]))
    }

    pub(super) async fn handle_wizard_select_effort(
        &self,
        context: &WizardActionContext<'_>,
        value: &str,
    ) -> Option<String> {
        let WizardActionContext {
            request_id,
            operator,
            scope,
            snapshot,
            card_context,
            locale,
        } = *context;
        if snapshot.step != WizardStep::Step2 {
            return Some(locale.t("commands.session.new.action_invalid", &[]));
        }
        let selected = if value == DEFAULT_OPTION_ACTION_VALUE {
            None
        } else {
            normalize_selection_value(value)
        };
        let cwd_path = snapshot.selected_cwd.as_deref().map(PathBuf::from);
        let caps = self
            .agent_registry()
            .capabilities(snapshot.selected_agent, cwd_path.as_deref(), locale)
            .await;
        if !caps.available {
            let error = validate_selection(&caps, None, None)
                .err()
                .map(|error| error.localized(locale))
                .unwrap_or_else(|| {
                    larkline_i18n::tr!(
                        locale,
                        "commands.session.new.agent_unavailable",
                        agent = snapshot.selected_agent.display_name()
                    )
                });
            self.show_step2_error(snapshot, card_context, &error, locale)
                .await;
            return Some(error);
        }
        if let Some(effort) = selected.as_deref()
            && !caps.has_effort(effort)
        {
            let error = larkline_i18n::tr!(
                locale,
                "commands.session.new.effort_unsupported",
                agent = snapshot.selected_agent.display_name(),
                effort = effort
            );
            self.show_step2_error(snapshot, card_context, &error, locale)
                .await;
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
            Err(rejection) => return Some(broker_rejection_message(rejection, locale)),
        };
        match self.render_wizard_step2_card(&updated, None, locale).await {
            Ok(card) => self.update_wizard_card(&updated, card_context, card).await,
            Err(error) => return Some(error),
        }
        Some(locale.t("commands.session.new.effort_selected", &[]))
    }

    pub(super) async fn handle_wizard_back(
        &self,
        context: &WizardActionContext<'_>,
    ) -> Option<String> {
        let WizardActionContext {
            request_id,
            operator,
            scope,
            snapshot,
            card_context,
            locale,
        } = *context;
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
            Err(rejection) => return Some(broker_rejection_message(rejection, locale)),
        };
        match self.render_wizard_step1_card(&updated, None, locale).await {
            Ok(card) => self.update_wizard_card(&updated, card_context, card).await,
            Err(error) => return Some(error),
        }
        Some(locale.t("commands.session.new.back_done", &[]))
    }

    pub(super) async fn handle_wizard_cancel(
        &self,
        context: &WizardActionContext<'_>,
    ) -> Option<String> {
        let WizardActionContext {
            request_id,
            operator,
            scope,
            snapshot,
            card_context,
            locale,
        } = *context;
        match self
            .new_session_broker()
            .cancel(request_id, operator, scope, &snapshot.chat_id)
        {
            Ok(removed) => {
                let detail = locale.t("commands.session.new.cancelled_detail", &[]);
                let card = self.cards.new_session_cancelled_card(locale, &detail);
                self.update_wizard_card(&removed, card_context, card).await;
                Some(locale.t("commands.session.new.cancelled", &[]))
            }
            Err(BrokerRejection::Creating) => Some(locale.t("commands.session.new.creating", &[])),
            Err(BrokerRejection::Done) => {
                Some(locale.t("commands.session.new.created_cannot_cancel", &[]))
            }
            Err(rejection) => Some(broker_rejection_message(rejection, locale)),
        }
    }

    pub(super) async fn handle_wizard_confirm(
        &self,
        request_id: &str,
        operator: &str,
        scope: &str,
        snapshot: &PendingWizard,
        card_context: Option<&CardActionContext>,
        locale: larkline_i18n::Localizer,
    ) -> Option<String> {
        let wizard = match self.new_session_broker().begin_create(
            request_id,
            operator,
            scope,
            &snapshot.chat_id,
        ) {
            Ok(wizard) => wizard,
            Err(rejection) => return Some(broker_rejection_message(rejection, locale)),
        };
        let resolved = match self.revalidate_wizard_selection(&wizard, locale).await {
            Ok(resolved) => resolved,
            Err(error) => {
                self.fail_wizard(&wizard, card_context, error.clone(), locale)
                    .await;
                return Some(larkline_i18n::tr!(
                    locale,
                    "commands.session.new.create_failed",
                    error = error
                ));
            }
        };
        let provisioned = match self.provision_new_session_group(&resolved, locale).await {
            Ok(created) => created,
            Err(error) => {
                self.fail_wizard(&wizard, card_context, error.clone(), locale)
                    .await;
                return Some(larkline_i18n::tr!(
                    locale,
                    "commands.session.new.create_failed",
                    error = error
                ));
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
            .persist_new_session_stores(&resolved, &created.chat_id, locale)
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
                let card = self.render_wizard_created_card(&created, locale).await;
                self.update_wizard_card(&updated, card_context, card).await;
                Some(locale.t("commands.session.new.created", &[]))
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
                let text = error.clone();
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
                    .render_wizard_committed_error_card(&created, &error, locale)
                    .await;
                self.update_wizard_card(&updated, card_context, card).await;
                Some(error)
            }
        }
    }
}
