use super::*;

#[tokio::test]
async fn resume_uses_the_effective_agent_for_use_and_list() {
    let root = tempfile::tempdir().unwrap();
    let bridge = test_bridge(root.path(), admin_profile());
    let cwd = root.path().join("resume-eff");
    fs::create_dir_all(&cwd).unwrap();
    let cwd_text = cwd.canonicalize().unwrap().to_string_lossy().to_string();
    bridge
        .scope_settings_store()
        .lock()
        .await
        .set(
            "oc_1",
            ScopeSettings {
                project_name: None,
                cwd: Some(cwd_text.clone()),
                agent_id: Some(ProviderId::new("codex")),
                model: None,
                effort: None,
                ..Default::default()
            },
        )
        .unwrap();
    let codex = dispatch(
        &bridge,
        &group("/resume use thread-1"),
        "/resume use thread-1",
    )
    .await;
    assert_eq!(
        codex.reply,
        larkline_i18n::Localizer::zh().t(crate::commands::RESUME_APPLIED_KEY, &[])
    );
    assert!(matches!(
        codex.effect,
        CommandEffect::SessionResumed { ref session_id, .. } if session_id == "thread-1"
    ));
    let codex_list = dispatch(&bridge, &p2p("/resume"), "/resume").await;
    assert!(codex_list.reply.contains("Codex"), "{}", codex_list.reply);

    {
        let settings_store = bridge.scope_settings_store();
        let mut store = settings_store.lock().await;
        let mut settings = store.get("oc_1").cloned().expect("settings");
        settings.agent_id = Some(ProviderId::new("claude"));
        store.set("oc_1", settings).unwrap();
    }
    let claude = dispatch(
        &bridge,
        &group("/resume use sess-claude"),
        "/resume use sess-claude",
    )
    .await;
    assert_eq!(
        claude.reply,
        larkline_i18n::Localizer::zh().t(crate::commands::RESUME_APPLIED_KEY, &[])
    );
    assert!(matches!(
        claude.effect,
        CommandEffect::SessionResumed { ref scope, ref session_id, ref cwd }
            if scope == "oc_1" && session_id == "sess-claude" && cwd == &cwd_text
    ));
    {
        let sessions = bridge.sessions.lock().await;
        assert_eq!(
            sessions.raw("oc_1").and_then(|entry| entry.agent_id),
            Some(ProviderId::new("claude"))
        );
        assert_eq!(
            sessions.resume_for_agent("oc_1", ProviderId::new("claude"), &cwd_text),
            Some("sess-claude")
        );
    }
    let claude_list = dispatch(&bridge, &p2p("/resume 3"), "/resume 3").await;
    assert!(
        claude_list.reply.contains("当前 agent：Claude Code"),
        "{}",
        claude_list.reply
    );
    assert!(
        claude_list.reply.contains("无法列出历史会话"),
        "{}",
        claude_list.reply
    );
}

#[tokio::test]
async fn new_session_wizard_next_form_callback_advances_to_step2() {
    use larkline_contract::model::action::{
        CardActionContext, CardActionEvent, CardActionOperator, CardActionPayload,
    };

    let root = tempfile::tempdir().unwrap();
    fake_executable(&root.path().join("nonexistent-agent"));
    let bridge = test_bridge(root.path(), plain_profile());
    let mentioned = with_mentions(group("@Larkline /new"), &[("ou_bot", "Larkline", true)]);
    let context = crate::commands::session::new::new_session_context_from_message(&mentioned);
    let opened = bridge
        .core
        .open_new_session_wizard(context)
        .await
        .expect("wizard opens");
    // CardKit 2.0 form submit buttons have no behaviors; Feishu sends only
    // action.name + form_value, not the button's old action value.
    let value = json!({});
    let action = CardActionEvent {
        operator: CardActionOperator {
            open_id: Some("ou_admin".into()),
            ..CardActionOperator::default()
        },
        action: CardActionPayload {
            value,
            form_value: Some(json!({
                "group_name": "wizard-test",
                "project": root.path().to_string_lossy(),
                "project_name": "",
            })),
            raw: json!({
                "name": "new_session_next",
                "tag": "button",
                "form_value": {
                    "group_name": "wizard-test",
                    "project": root.path().to_string_lossy(),
                    "project_name": "",
                },
            }),
        },
        card_context: Some(CardActionContext {
            open_chat_id: Some("oc_1".into()),
            open_message_id: Some(opened.message_id.clone()),
            ..CardActionContext::default()
        }),
        raw: json!({}),
    };
    let status = bridge.core.handle_card_action(&action).await;
    assert!(
        status
            .as_deref()
            .is_some_and(|text| text.contains("模型与思考强度")),
        "unexpected status: {status:?}"
    );
    {
        let updated = bridge
            .platform
            .updated_cards
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        assert!(
            updated.iter().any(|id| id == &opened.message_id),
            "wizard card should be updated, got {updated:?}"
        );
    }
    let wizard = bridge
        .core
        .new_session_broker()
        .get(&opened.request_id)
        .expect("wizard remains tracked");
    assert_eq!(
        wizard.step,
        crate::commands::session::new::WizardStep::Step2
    );
    let _followup = bridge
        .core
        .followup_card_for_form_submit(&action)
        .await
        .expect("callback ack should carry followup card");
}

#[tokio::test]
async fn at_bot_new_sends_wizard_card() {
    let root = tempfile::tempdir().unwrap();
    let bridge = test_bridge(root.path(), plain_profile());
    let mentioned = with_mentions(group("@Larkline /new"), &[("ou_bot", "Larkline", true)]);
    bridge.core.handle_message(mentioned).await;
    let cards = bridge
        .platform
        .sent_cards
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    assert_eq!(cards.len(), 1, "expected one wizard card, got {cards:?}");
    let sent = bridge
        .platform
        .sent_text
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    assert!(
        sent.is_empty(),
        "wizard command should not send text: {sent:?}"
    );
}

#[tokio::test]
async fn new_session_wizard_agent_callback_switches_agent_and_returns_updated_card() {
    use larkline_contract::model::action::{
        CardActionContext, CardActionEvent, CardActionOperator, CardActionPayload,
    };

    let root = tempfile::tempdir().unwrap();
    let claude_binary = root.path().join("claude-fake");
    let codex_binary = root.path().join("codex-fake");
    fake_executable(&claude_binary);
    fake_executable(&codex_binary);
    let mut profile = plain_profile();
    profile.agents = Some(crate::config::AgentsConfig {
        enabled: Some(vec![ProviderId::new("claude"), ProviderId::new("codex")]),
        binaries: Some(BTreeMap::from([
            (
                ProviderId::new("claude"),
                claude_binary.to_string_lossy().to_string(),
            ),
            (
                ProviderId::new("codex"),
                codex_binary.to_string_lossy().to_string(),
            ),
        ])),
        ..Default::default()
    });
    let bridge = test_bridge(root.path(), profile);
    let mentioned = with_mentions(group("@Larkline /new"), &[("ou_bot", "Larkline", true)]);
    let scope = crate::chat::scope_key(&mentioned);
    let context = crate::commands::session::new::new_session_context_from_message(&mentioned);
    let opened = bridge
        .core
        .open_new_session_wizard(context)
        .await
        .expect("wizard opens");
    let action_name = crate::commands::session::new::WizardAction::SelectAgent {
        request_id: opened.request_id.clone(),
        value: "codex".to_string(),
    }
    .encode();
    let token = bridge.callback_token_for(&scope, &action_name);
    let value = json!({
        "__bridge_cb": true,
        "action": action_name,
        "scope": scope,
        "operator": "ou_admin",
        "request_id": opened.request_id,
        "token": token,
    });
    let action = CardActionEvent {
        operator: CardActionOperator {
            open_id: Some("ou_admin".into()),
            ..CardActionOperator::default()
        },
        action: CardActionPayload {
            value,
            form_value: None,
            raw: json!({}),
        },
        card_context: Some(CardActionContext {
            open_chat_id: Some("oc_1".into()),
            open_message_id: Some(opened.message_id.clone()),
            ..CardActionContext::default()
        }),
        raw: json!({}),
    };
    let status = bridge.core.handle_card_action(&action).await;
    assert!(
        status.as_deref().is_some_and(|text| text.contains("Codex")),
        "unexpected status: {status:?}"
    );
    let wizard = bridge
        .core
        .new_session_broker()
        .get(&opened.request_id)
        .expect("wizard remains tracked");
    assert_eq!(wizard.selected_agent, ProviderId::new("codex"));
    assert!(
        bridge
            .core
            .followup_card_for_wizard_callback(&action)
            .await
            .is_some(),
        "callback ack must carry the updated step 1 card"
    );
}

#[tokio::test]
async fn new_session_wizard_refreshes_agent_list_when_new_agent_added() {
    use larkline_contract::model::action::{
        CardActionContext, CardActionEvent, CardActionOperator, CardActionPayload,
    };

    let root = tempfile::tempdir().unwrap();
    let late_binary = root.path().join("late-agent-fake");
    fake_executable(&late_binary);
    let bridge = test_bridge(root.path(), plain_profile());
    let mentioned = with_mentions(group("@Larkline /new"), &[("ou_bot", "Larkline", true)]);
    let scope = crate::chat::scope_key(&mentioned);
    let context = crate::commands::session::new::new_session_context_from_message(&mentioned);
    let opened = bridge
        .core
        .open_new_session_wizard(context)
        .await
        .expect("wizard opens");

    bridge
        .core
        .profile_repo
        .with_config_lock(&mut |root| {
            let profile = root.profiles.get_mut("test").expect("test profile");
            let agents = profile.agents.get_or_insert_with(Default::default);
            agents
                .providers
                .get_or_insert_with(Default::default)
                .insert(
                    ProviderId::new("late-agent"),
                    crate::config::ProviderConfig {
                        display_name: Some("Late Agent".into()),
                        binary: Some(late_binary.to_string_lossy().to_string()),
                        ..Default::default()
                    },
                );
            agents.binaries.get_or_insert_with(Default::default).insert(
                ProviderId::new("late-agent"),
                late_binary.to_string_lossy().to_string(),
            );
            Ok(())
        })
        .expect("profile updated");

    let action_name = crate::commands::session::new::WizardAction::SelectAgent {
        request_id: opened.request_id.clone(),
        value: "claude".into(),
    }
    .encode();
    let token = bridge.callback_token_for(&scope, &action_name);
    let action = CardActionEvent {
        operator: CardActionOperator {
            open_id: Some("ou_admin".into()),
            ..CardActionOperator::default()
        },
        action: CardActionPayload {
            value: json!({
                "__bridge_cb": true,
                "action": action_name,
                "scope": scope,
                "operator": "ou_admin",
                "request_id": opened.request_id,
                "token": token,
            }),
            form_value: None,
            raw: json!({}),
        },
        card_context: Some(CardActionContext {
            open_chat_id: Some("oc_1".into()),
            open_message_id: Some(opened.message_id.clone()),
            ..CardActionContext::default()
        }),
        raw: json!({}),
    };
    let card = bridge
        .core
        .followup_card_for_wizard_callback(&action)
        .await
        .expect("refreshed card");
    let text = serde_json::to_string(card.as_value()).unwrap();
    assert!(text.contains("Late Agent"), "{text}");

    let select_name = crate::commands::session::new::WizardAction::SelectAgent {
        request_id: opened.request_id.clone(),
        value: "late-agent".into(),
    }
    .encode();
    let select_token = bridge.callback_token_for(&scope, &select_name);
    let select_action = CardActionEvent {
        operator: action.operator.clone(),
        action: CardActionPayload {
            value: json!({
                "__bridge_cb": true,
                "action": select_name,
                "scope": scope,
                "operator": "ou_admin",
                "request_id": opened.request_id,
                "token": select_token,
            }),
            form_value: None,
            raw: json!({}),
        },
        card_context: action.card_context.clone(),
        raw: json!({}),
    };
    let status = bridge.core.handle_card_action(&select_action).await;
    assert!(
        status
            .as_deref()
            .is_some_and(|text| !text.contains("不可用") && !text.contains("未启用")),
        "unexpected status: {status:?}"
    );
    let wizard = bridge
        .core
        .new_session_broker()
        .get(&opened.request_id)
        .expect("wizard remains tracked");
    assert_eq!(wizard.selected_agent, ProviderId::new("late-agent"));
}

#[tokio::test]
async fn at_bot_slash_command_is_dispatched_instead_of_agent_prompt() {
    let root = tempfile::tempdir().unwrap();
    let bridge = test_bridge(root.path(), plain_profile());
    let mentioned = with_mentions(
        group("@Larkline /new --nope"),
        &[("ou_bot", "Larkline", true)],
    );
    bridge.core.handle_message(mentioned).await;
    let sent = bridge
        .platform
        .sent_text
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    assert!(
        sent.iter().any(|(_, text)| text.contains("未知参数")),
        "{sent:?}"
    );
}

#[tokio::test]
async fn new_chat_alias_and_parse_errors_are_reported_without_network() {
    let root = tempfile::tempdir().unwrap();
    let bridge = test_bridge(root.path(), plain_profile());
    let plain = dispatch(&bridge, &group("/new --nope"), "/new --nope").await;
    assert!(plain.reply.contains("未知参数"), "{}", plain.reply);
    assert!(!plain.reply.contains("迁移"), "{}", plain.reply);
    assert_eq!(plain.effect, CommandEffect::None);
    let alias = dispatch(&bridge, &group("/new chat --nope"), "/new chat --nope").await;
    assert!(alias.reply.contains("未知参数"), "{}", alias.reply);
    assert!(alias.reply.contains("迁移"), "{}", alias.reply);
    assert!(alias.reply.contains("/new"), "{}", alias.reply);
    assert_eq!(alias.effect, CommandEffect::None);
}
