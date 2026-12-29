use super::*;

fn wizard(request_id: &str, step: WizardStep) -> PendingWizard {
    PendingWizard {
        request_id: request_id.to_string(),
        operator: "ou_1".to_string(),
        scope: "oc_1".to_string(),
        chat_id: "oc_1".to_string(),
        source_message_id: Some("om_1".to_string()),
        step,
        selected_project: Some("/work/repo".to_string()),
        selected_cwd: Some("/work/repo".to_string()),
        save_project_name: None,
        selected_agent: ProviderId::new("claude"),
        selected_model: None,
        selected_effort: None,
        group_name: None,
        state: WizardState::Pending,
        error: None,
        created_chat: None,
        card_message_id: None,
    }
}

#[test]
fn parser_handles_quotes_paths_and_all_flags() {
    let args = parse_new_session_args(
            "  \"refactor chat\" --project \"/Users/me/My Repo\" --agent opencode --model anthropic/claude-sonnet-5 --effort high  ",
        )
        .expect("args");
    assert_eq!(
        args,
        NewSessionArgs {
            name: Some("refactor chat".to_string()),
            project: Some("/Users/me/My Repo".to_string()),
            agent: Some(ProviderId::new("opencode")),
            model: Some("anthropic/claude-sonnet-5".to_string()),
            effort: Some("high".to_string()),
        }
    );

    let inline =
        parse_new_session_args("ops --project='/tmp/a b' --agent=claude-code --model=default")
            .expect("inline args");
    assert_eq!(inline.name.as_deref(), Some("ops"));
    assert_eq!(inline.project.as_deref(), Some("/tmp/a b"));
    assert_eq!(inline.agent, Some(ProviderId::new("claude")));
    assert_eq!(inline.model.as_deref(), Some("default"));
    assert_eq!(inline.effort, None);

    assert_eq!(
        parse_new_session_args("   ").expect("defaults"),
        NewSessionArgs::default()
    );
    let quoted_join = parse_new_session_args("\"a b\"c").expect("joined token");
    assert_eq!(quoted_join.name.as_deref(), Some("a bc"));
    let single = parse_new_session_args("'single name'").expect("single quotes");
    assert_eq!(single.name.as_deref(), Some("single name"));
}

#[test]
fn parser_reports_missing_duplicate_and_invalid_arguments_with_usage() {
    let usage = larkline_i18n::Localizer::zh().t(NEW_SESSION_USAGE, &[]);
    for (input, needle) in [
        ("--project", "缺少值"),
        ("--project --agent claude", "缺少值"),
        ("--model", "缺少值"),
        ("--effort=", "不能为空"),
        ("--project a --project b", "不能重复"),
        ("--agent claude --agent codex", "不能重复"),
        ("--model a --model b", "不能重复"),
        ("--effort high --effort low", "不能重复"),
        ("--unknown x", "未知参数"),
        ("\"unterminated", "未闭合"),
        ("one two", "只能指定一个"),
        ("--agent nope", "未知的 agent"),
        ("\"\"", "群名不能为空"),
        ("--project \"\"", "不能为空"),
    ] {
        let error = parse_new_session_args(input).expect_err(input);
        assert!(error.contains(needle), "{input}: {error}");
        assert!(error.contains(&usage), "{input}: {error}");
    }
    let long = "x".repeat(MAX_GROUP_NAME_CHARS + 1);
    let error = parse_new_session_args(&long).expect_err("too long");
    assert!(error.contains("群名过长"), "{error}");
}

#[test]
fn wizard_actions_round_trip_and_reject_malformed_forms() {
    let actions = [
        WizardAction::Next {
            request_id: "ns1".into(),
        },
        WizardAction::Back {
            request_id: "ns1".into(),
        },
        WizardAction::Cancel {
            request_id: "ns1".into(),
        },
        WizardAction::Confirm {
            request_id: "ns1".into(),
        },
        WizardAction::Retry {
            request_id: "ns1".into(),
        },
        WizardAction::SelectProject {
            request_id: "ns1".into(),
            value: "repo".into(),
        },
        WizardAction::SelectAgent {
            request_id: "ns1".into(),
            value: "codex".into(),
        },
        WizardAction::SelectModel {
            request_id: "ns1".into(),
            value: "anthropic/claude-sonnet-5".into(),
        },
        WizardAction::SelectEffort {
            request_id: "ns1".into(),
            value: "high".into(),
        },
        WizardAction::SelectProject {
            request_id: "ns1".into(),
            value: "/tmp/a:b".into(),
        },
    ];
    for action in actions {
        let encoded = action.encode();
        assert!(is_new_session_action(&encoded), "{encoded}");
        assert_eq!(WizardAction::parse(&encoded), Some(action), "{encoded}");
    }
    for bad in [
        "",
        "other:next:ns1",
        "new_session:next",
        "new_session:next:",
        "new_session:next:ns1:extra",
        "new_session:select_model:ns1:",
        "new_session:unknown:ns1",
    ] {
        assert_eq!(WizardAction::parse(bad), None, "{bad}");
    }
}

#[test]
fn default_group_name_uses_project_basename_and_bounds_length() {
    let locale = larkline_i18n::Localizer::zh();
    assert_eq!(
        default_group_name("/Users/me/My Repo", ProviderId::new("claude"), locale),
        "My Repo-claude"
    );
    assert_eq!(
        default_group_name("saved", ProviderId::new("codex"), locale),
        "saved-codex"
    );
    assert_eq!(
        default_group_name("", ProviderId::new("opencode"), locale),
        "新会话-opencode"
    );
    let long = "a".repeat(200);
    let name = default_group_name(&long, ProviderId::new("claude"), locale);
    assert_eq!(name.chars().count(), MAX_GROUP_NAME_CHARS);
    assert!(validate_group_name("  ops  ", locale).unwrap() == "ops");
    assert!(validate_group_name("   ", locale).is_err());
    assert!(validate_group_name("bad\nname", locale).is_err());
}

#[test]
fn broker_transitions_are_atomic_and_single_winner() {
    let broker = NewSessionBroker::default();
    broker.insert(wizard("ns1", WizardStep::Step2));
    assert_eq!(broker.pending_len(), 1);
    assert!(matches!(
        broker.snapshot("ns1", "ou_other", "oc_1", "oc_1"),
        Err(BrokerRejection::Mismatch)
    ));
    assert!(matches!(
        broker.snapshot("missing", "ou_1", "oc_1", "oc_1"),
        Err(BrokerRejection::NotFound)
    ));

    let creating = broker
        .begin_create("ns1", "ou_1", "oc_1", "oc_1")
        .expect("first confirm wins");
    assert_eq!(creating.state, WizardState::Creating);
    assert!(matches!(
        broker.begin_create("ns1", "ou_1", "oc_1", "oc_1"),
        Err(BrokerRejection::Creating)
    ));
    assert!(matches!(
        broker.update_editable("ns1", "ou_1", "oc_1", "oc_1", |_| Ok(())),
        Err(BrokerRejection::Creating)
    ));
    assert!(matches!(
        broker.cancel("ns1", "ou_1", "oc_1", "oc_1"),
        Err(BrokerRejection::Creating)
    ));

    let failed = broker
        .mark_failed("ns1", "missing im:chat".to_string())
        .expect("creating -> failed");
    assert_eq!(failed.state, WizardState::Failed);
    assert_eq!(failed.error.as_deref(), Some("missing im:chat"));
    assert!(broker.mark_failed("ns1", "again".to_string()).is_none());

    let retried = broker
        .begin_create("ns1", "ou_1", "oc_1", "oc_1")
        .expect("failed -> creating retry");
    assert_eq!(retried.state, WizardState::Creating);
    let done = broker
        .mark_done(
            "ns1",
            CreatedChat {
                chat_id: "oc_new".to_string(),
                name: "repo-claude".to_string(),
            },
        )
        .expect("creating -> done");
    assert_eq!(done.state, WizardState::Done);
    assert!(done.created_chat.is_some());
    assert!(matches!(
        broker.begin_create("ns1", "ou_1", "oc_1", "oc_1"),
        Err(BrokerRejection::Done)
    ));
    assert!(matches!(
        broker.cancel("ns1", "ou_1", "oc_1", "oc_1"),
        Err(BrokerRejection::Done)
    ));

    broker.insert(wizard("ns3", WizardStep::Step2));
    assert!(
        broker
            .mark_committed(
                "ns3",
                CreatedChat {
                    chat_id: "oc_pre".to_string(),
                    name: "pre".to_string(),
                }
            )
            .is_none(),
        "pending wizard cannot be committed before creating"
    );
    let creating3 = broker
        .begin_create("ns3", "ou_1", "oc_1", "oc_1")
        .expect("creating");
    assert_eq!(creating3.state, WizardState::Creating);
    let committed = broker
        .mark_committed(
            "ns3",
            CreatedChat {
                chat_id: "oc_committed".to_string(),
                name: "committed".to_string(),
            },
        )
        .expect("creating -> committed");
    assert_eq!(committed.state, WizardState::Committed);
    assert_eq!(
        committed
            .created_chat
            .as_ref()
            .map(|chat| chat.chat_id.as_str()),
        Some("oc_committed")
    );
    assert!(broker.mark_failed("ns3", "late".to_string()).is_none());
    assert!(matches!(
        broker.begin_create("ns3", "ou_1", "oc_1", "oc_1"),
        Err(BrokerRejection::Done)
    ));
    assert!(matches!(
        broker.update_editable("ns3", "ou_1", "oc_1", "oc_1", |_| Ok(())),
        Err(BrokerRejection::Done)
    ));
    assert!(matches!(
        broker.cancel("ns3", "ou_1", "oc_1", "oc_1"),
        Err(BrokerRejection::Done)
    ));
    let committed_error = broker
        .set_committed_error("ns3", "persist failed".to_string())
        .expect("committed error recorded");
    assert_eq!(committed_error.state, WizardState::Committed);
    assert_eq!(committed_error.error.as_deref(), Some("persist failed"));
    let done3 = broker
        .mark_done(
            "ns3",
            CreatedChat {
                chat_id: "oc_committed".to_string(),
                name: "committed".to_string(),
            },
        )
        .expect("committed -> done when persistence succeeds");
    assert_eq!(done3.state, WizardState::Done);

    broker.insert(wizard("ns2", WizardStep::Step1));
    assert!(matches!(
        broker.begin_create("ns2", "ou_1", "oc_1", "oc_1"),
        Err(BrokerRejection::WrongStep)
    ));
    let cancelled = broker
        .cancel("ns2", "ou_1", "oc_1", "oc_1")
        .expect("pending cancel");
    assert_eq!(cancelled.request_id, "ns2");
    assert_eq!(broker.pending_len(), 2);
    assert!(matches!(
        broker.cancel("ns2", "ou_1", "oc_1", "oc_1"),
        Err(BrokerRejection::NotFound)
    ));
}
