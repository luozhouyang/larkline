use super::*;
use larkline_kernel::domain::interaction::{QuestionOption, UserQuestion};
use larkline_kernel::domain::permission::PermissionOptionKind;

fn elements(card: &Value) -> &Vec<Value> {
    card["body"]["elements"]
        .as_array()
        .expect("card body elements")
}

fn all_elements(card: &Value) -> Vec<&Value> {
    fn walk<'a>(items: &'a [Value], out: &mut Vec<&'a Value>) {
        for item in items {
            out.push(item);
            if let Some(children) = item.get("elements").and_then(Value::as_array) {
                walk(children, out);
            }
            if let Some(columns) = item.get("columns").and_then(Value::as_array) {
                walk(columns, out);
            }
        }
    }
    let mut out = Vec::new();
    walk(elements(card), &mut out);
    out
}

fn permission_options() -> Vec<PermissionCardOption> {
    vec![
        PermissionCardOption {
            option_index: 0,
            label: "Allow once".into(),
            kind: PermissionOptionKind::AllowOnce,
            action: "permission:0:7:req-1:ou_1".into(),
            token: "tok-0".into(),
        },
        PermissionCardOption {
            option_index: 2,
            label: "Reject always".into(),
            kind: PermissionOptionKind::RejectAlways,
            action: "permission:2:7:req-1:ou_1".into(),
            token: "tok-2".into(),
        },
        PermissionCardOption {
            option_index: 3,
            label: "Custom".into(),
            kind: PermissionOptionKind::Other,
            action: "permission:3:7:req-1:ou_1".into(),
            token: "tok-3".into(),
        },
    ]
}

#[test]
fn permission_card_maps_unified_options_masks_and_builds_callbacks() {
    let options = permission_options();
    let long_preview = format!(
        "curl -H 'Authorization: Bearer super-secret-token' https://example.com\n{}",
        "z".repeat(PERMISSION_PREVIEW_MAX_CHARS + 10)
    );
    let card = permission_card(&PermissionCardInput {
        locale: larkline_i18n::Localizer::zh(),
        scope: "oc_chat",
        operator: "ou_1",
        run_id: 7,
        request_id: "req-1",
        tool_title: "Run command for alice@example.com",
        tool_kind: Some("execute"),
        preview: &long_preview,
        context: Some("Claude Code · /work/repo · bob@example.com"),
        options: &options,
        timeout_minutes: 5,
    });
    assert_eq!(card["schema"], "2.0");
    let text = serde_json::to_string(&card).unwrap();
    assert!(
        text.contains("需要授权：Run command for a[at]example.com"),
        "{text}"
    );
    assert!(text.contains("工具类型：execute"), "{text}");
    assert!(
        text.contains("Claude Code · /work/repo · b[at]example.com"),
        "{text}"
    );
    assert!(!text.contains("alice@example.com"), "{text}");
    assert!(!text.contains("bob@example.com"), "{text}");
    assert!(!text.contains("super-secret-token"), "{text}");
    assert!(text.contains("[REDACTED]"), "{text}");
    assert!(text.contains("已截断显示"), "{text}");
    assert!(text.contains("5 分钟内未处理"), "{text}");

    let buttons: Vec<&Value> = elements(&card)
        .iter()
        .filter(|element| element["tag"] == "button")
        .collect();
    assert_eq!(buttons.len(), 3, "{text}");
    assert_eq!(buttons[0]["text"]["content"], "允许一次");
    assert_eq!(buttons[0]["type"], "primary");
    assert_eq!(buttons[1]["text"]["content"], "始终拒绝");
    assert_eq!(buttons[1]["type"], "danger");
    assert_eq!(buttons[2]["text"]["content"], "Custom");
    assert_eq!(buttons[2]["type"], "default");

    let value = &buttons[0]["behaviors"][0]["value"];
    assert_eq!(value["__bridge_cb"], true);
    assert_eq!(value["action"], "permission:0:7:req-1:ou_1");
    assert_eq!(value["scope"], "oc_chat");
    assert_eq!(value["operator"], "ou_1");
    assert_eq!(value["run_id"], 7);
    assert_eq!(value["request_id"], "req-1");
    assert_eq!(value["option_index"], 0);
    assert_eq!(value["token"], "tok-0");
    assert!(value.get("option_id").is_none());
    assert!(value.get("optionId").is_none());

    let other = &buttons[2]["behaviors"][0]["value"];
    assert_eq!(other["option_index"], 3);
    assert_eq!(other["token"], "tok-3");
}

#[test]
fn permission_decided_card_masks_text_and_has_no_controls() {
    let card = permission_decided_card(
        larkline_i18n::Localizer::zh(),
        "Run command for alice@example.com",
        "已选择：允许一次 · 操作人：ou_1",
    );
    assert_eq!(card["schema"], "2.0");
    let text = serde_json::to_string(&card).unwrap();
    assert!(text.contains("a[at]example.com"), "{text}");
    assert!(!text.contains("alice@example.com"), "{text}");
    assert!(!text.contains("__bridge_cb"), "{text}");
    assert!(!text.contains("button"), "{text}");
    assert!(text.contains("已选择"), "{text}");
}

fn question_input_fixture<'a>(
    questions: &'a [UserQuestion],
    selected: &'a [Vec<usize>],
    option_actions: &'a [Vec<(String, String)>],
) -> QuestionCardInput<'a> {
    QuestionCardInput {
        locale: larkline_i18n::Localizer::zh(),
        scope: "oc_chat",
        operator: "ou_1",
        run_id: 7,
        request_id: "req-1",
        title: "AskUserQuestion",
        questions,
        selected,
        option_actions,
        submit_action: "answer:req-1:0:0:submit:ou_1:7",
        submit_token: "tok-submit",
        timeout_minutes: 5,
    }
}

#[test]
fn question_card_renders_choices_and_top_level_submit() {
    let questions = vec![UserQuestion {
        id: "q0".into(),
        header: Some("Choice".into()),
        question: "Pick one for alice@example.com".into(),
        options: vec![
            QuestionOption {
                label: "A".into(),
                description: Some("first for bob@example.com".into()),
            },
            QuestionOption {
                label: "B".into(),
                description: Some("second".into()),
            },
        ],
        multi_select: true,
        is_other: false,
        is_secret: false,
    }];
    let selected = vec![vec![0usize]];
    let option_actions = vec![vec![
        (
            "answer:req-1:0:0:option:ou_1:7".to_string(),
            "tok-0".to_string(),
        ),
        (
            "answer:req-1:0:1:option:ou_1:7".to_string(),
            "tok-1".to_string(),
        ),
    ]];
    let input = question_input_fixture(&questions, &selected, &option_actions);
    let card = question_card(&input);
    assert_eq!(card["schema"], "2.0");
    let text = serde_json::to_string(&card).unwrap();
    assert!(text.contains("a[at]example.com"), "{text}");
    assert!(!text.contains("alice@example.com"), "{text}");
    assert!(!text.contains("bob@example.com"), "{text}");
    assert!(text.contains("first for b[at]example.com"), "{text}");

    assert!(
        elements(&card)
            .iter()
            .all(|element| element["tag"] != "form"),
        "choice-only card should keep submit top-level: {text}"
    );
    let buttons: Vec<&Value> = elements(&card)
        .iter()
        .filter(|element| element["tag"] == "button")
        .collect();
    assert_eq!(buttons.len(), 3, "{text}");

    assert_eq!(buttons[0]["text"]["content"], "A");
    assert_eq!(buttons[0]["type"], "primary");
    assert_eq!(buttons[0]["icon"]["tag"], "standard_icon");
    assert_eq!(buttons[0]["icon"]["token"], "check_outlined");
    let value = &buttons[0]["behaviors"][0]["value"];
    assert_eq!(value["__bridge_cb"], true);
    assert_eq!(value["action"], "answer:req-1:0:0:option:ou_1:7");
    assert_eq!(value["scope"], "oc_chat");
    assert_eq!(value["operator"], "ou_1");
    assert_eq!(value["run_id"], 7);
    assert_eq!(value["request_id"], "req-1");
    assert_eq!(value["question_index"], 0);
    assert_eq!(value["option_index"], 0);
    assert_eq!(value["submit"], false);
    assert_eq!(value["token"], "tok-0");

    assert_eq!(buttons[1]["text"]["content"], "B");
    assert_eq!(buttons[1]["type"], "default");
    assert_eq!(buttons[1]["icon"]["token"], "select_outlined");
    assert_eq!(buttons[1]["behaviors"][0]["value"]["option_index"], 1);
    assert_eq!(buttons[1]["behaviors"][0]["value"]["token"], "tok-1");

    let submit = &buttons[2]["behaviors"][0]["value"];
    assert_eq!(submit["action"], "answer:req-1:0:0:submit:ou_1:7");
    assert_eq!(submit["submit"], true);
    assert_eq!(submit["question_count"], 1);
    assert_eq!(submit["token"], "tok-submit");
}

#[test]
fn question_card_puts_free_text_and_other_inputs_in_a_form() {
    let questions = vec![
        UserQuestion {
            id: "q0".into(),
            header: Some("Name".into()),
            question: "What should I name it?".into(),
            options: Vec::new(),
            multi_select: false,
            is_other: false,
            is_secret: false,
        },
        UserQuestion {
            id: "q1".into(),
            header: Some("Mode".into()),
            question: "Pick or type".into(),
            options: vec![QuestionOption {
                label: "Fast".into(),
                description: None,
            }],
            multi_select: false,
            is_other: true,
            is_secret: false,
        },
    ];
    let selected = vec![Vec::new(), Vec::new()];
    let option_actions = vec![
        Vec::new(),
        vec![(
            "answer:req-1:1:0:option:ou_1:7".to_string(),
            "tok-mode".to_string(),
        )],
    ];
    let input = question_input_fixture(&questions, &selected, &option_actions);
    let card = question_card(&input);
    let form = elements(&card)
        .iter()
        .find(|element| element["tag"] == "form")
        .expect("question form");
    let form_elements = form["elements"].as_array().expect("form elements");
    let inputs: Vec<&Value> = form_elements
        .iter()
        .filter(|element| element["tag"] == "input")
        .collect();
    assert_eq!(inputs.len(), 2);
    assert_eq!(inputs[0]["name"], "q_0");
    assert_eq!(inputs[0]["required"], true);
    assert_eq!(inputs[1]["name"], "q_1");
    assert_eq!(inputs[1]["required"], false);
    assert_eq!(inputs[1]["label"]["content"], "Mode（其他回答，可选）");

    let submit = form_elements
        .iter()
        .find(|element| {
            element["tag"] == "button" && element["behaviors"][0]["value"]["submit"] == true
        })
        .expect("form submit");
    assert_eq!(submit["form_action_type"], "submit");
    assert_eq!(submit["behaviors"][0]["value"]["question_count"], 2);
    assert_eq!(submit["behaviors"][0]["value"]["token"], "tok-submit");
    assert!(
        elements(&card).iter().any(|element| {
            element["tag"] == "button"
                && element["behaviors"][0]["value"]["question_index"] == 1
                && element["behaviors"][0]["value"]["option_index"] == 0
        }),
        "option button alongside the form"
    );
}

#[test]
fn question_decided_card_masks_answers_and_has_no_buttons() {
    let card = question_decided_card(
        larkline_i18n::Localizer::zh(),
        "已回答",
        &[(
            "Mail alice@example.com?".into(),
            "yes for bob@example.com".into(),
        )],
    );
    assert_eq!(card["schema"], "2.0");
    let text = serde_json::to_string(&card).unwrap();
    assert!(text.contains("已") && text.contains("回答"), "{text}");
    assert!(text.contains("a[at]example.com"), "{text}");
    assert!(text.contains("b[at]example.com"), "{text}");
    assert!(!text.contains("alice@example.com"), "{text}");
    assert!(!text.contains("bob@example.com"), "{text}");
    assert!(!text.contains("__bridge_cb"), "{text}");
}

// ---- /new session wizard cards -------------------------------------------

fn button(label: &str, action: &str, selected: bool, disabled: bool) -> NewSessionCardButton {
    NewSessionCardButton::new(label, action, format!("tok-{action}"))
        .selected(selected)
        .disabled(disabled, disabled.then(|| "未安装".to_string()))
}

#[test]
fn step1_card_carries_signed_actions_forms_and_disabled_agents() {
    let projects = vec![button(
        "repo",
        "new_session:select_project:ns1:repo",
        true,
        false,
    )];
    let agents = vec![
        button(
            "Claude Code",
            "new_session:select_agent:ns1:claude",
            true,
            false,
        ),
        button(
            "OpenCode",
            "new_session:select_agent:ns1:opencode",
            false,
            true,
        ),
    ];
    let card = new_session_step1_card(&NewSessionStep1CardInput {
        locale: larkline_i18n::Localizer::zh(),
        scope: "oc_1",
        operator: "ou_1",
        request_id: "ns1",
        group_name: "",
        group_name_placeholder: "repo-claude",
        selected_project: Some("repo"),
        selected_cwd: Some("/work/repo"),
        projects: &projects,
        agents: &agents,
        next_action: "new_session:next:ns1",
        next_token: "tok-next",
        cancel_action: "new_session:cancel:ns1",
        cancel_token: "tok-cancel",
        error: Some("请选择项目"),
    });
    assert_eq!(card["schema"], "2.0");
    assert_eq!(card["config"]["update_multi"], true);
    let text = serde_json::to_string(&card).unwrap();
    assert!(text.contains("__bridge_cb"), "{text}");
    assert!(text.contains("tok-cancel"), "{text}");
    assert!(text.contains("\"disabled\":true"), "{text}");
    assert!(text.contains("未安装"), "{text}");
    assert!(text.contains("请选择项目"), "{text}");
    let form = elements(&card)
        .iter()
        .find(|element| element["tag"] == "form")
        .unwrap();
    let inputs: Vec<&str> = form["elements"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|element| element["tag"] == "input")
        .filter_map(|element| element["name"].as_str())
        .collect();
    assert_eq!(inputs, ["group_name", "project", "project_name"]);
    let submit = form["elements"]
        .as_array()
        .unwrap()
        .iter()
        .find(|element| element["tag"] == "button")
        .expect("form submit button");
    assert_eq!(submit["name"], "new_session_next");
    assert_eq!(submit["form_action_type"], "submit");
    assert!(submit.get("behaviors").is_none(), "{submit}");
    let callbacks: Vec<&Value> = all_elements(&card)
        .into_iter()
        .filter_map(|element| element.pointer("/behaviors/0/value"))
        .collect();
    assert!(callbacks.iter().all(|value| {
        value["__bridge_cb"] == true
            && value["scope"] == "oc_1"
            && value["operator"] == "ou_1"
            && value["request_id"] == "ns1"
            && value["token"]
                .as_str()
                .is_some_and(|token| token.starts_with("tok-"))
    }));
}

#[test]
fn step1_card_marks_the_selected_agent_from_input() {
    let agents = vec![
        button(
            "Claude Code",
            "new_session:select_agent:ns1:claude",
            false,
            false,
        ),
        button("Codex", "new_session:select_agent:ns1:codex", true, false),
    ];
    let card = new_session_step1_card(&NewSessionStep1CardInput {
        locale: larkline_i18n::Localizer::zh(),
        scope: "oc_1",
        operator: "ou_1",
        request_id: "ns1",
        group_name: "demo",
        group_name_placeholder: "repo-codex",
        selected_project: Some("repo"),
        selected_cwd: Some("/work/repo"),
        projects: &[],
        agents: &agents,
        next_action: "new_session:next:ns1",
        next_token: "tok-next",
        cancel_action: "new_session:cancel:ns1",
        cancel_token: "tok-cancel",
        error: None,
    });
    let text = serde_json::to_string(&card).unwrap();
    assert!(!text.contains('\u{2705}'), "{text}");
    let codex = all_elements(&card)
        .into_iter()
        .find(|element| element["tag"] == "button" && element["text"]["content"] == "Codex")
        .expect("selected Codex button");
    assert_eq!(codex["type"], "primary");
    assert_eq!(codex["icon"]["token"], "check_outlined");
    let claude = all_elements(&card)
        .into_iter()
        .find(|element| element["tag"] == "button" && element["text"]["content"] == "Claude Code")
        .expect("unselected Claude button");
    assert!(claude.get("icon").is_none());
}

#[test]
fn step1_card_lays_out_agents_two_per_row() {
    let agents: Vec<NewSessionCardButton> = ["Claude Code", "Codex", "OpenCode"]
        .into_iter()
        .enumerate()
        .map(|(index, label)| {
            button(
                label,
                &format!("new_session:select_agent:ns1:agent-{index}"),
                index == 0,
                false,
            )
        })
        .collect();
    let card = new_session_step1_card(&NewSessionStep1CardInput {
        locale: larkline_i18n::Localizer::zh(),
        scope: "oc_1",
        operator: "ou_1",
        request_id: "ns1",
        group_name: "",
        group_name_placeholder: "repo-claude",
        selected_project: Some("repo"),
        selected_cwd: Some("/work/repo"),
        projects: &[],
        agents: &agents,
        next_action: "new_session:next:ns1",
        next_token: "tok-next",
        cancel_action: "new_session:cancel:ns1",
        cancel_token: "tok-cancel",
        error: None,
    });
    let rows: Vec<&Value> = elements(&card)
        .iter()
        .filter(|element| element["tag"] == "column_set")
        .collect();
    assert_eq!(rows.len(), 2, "{card}");
    assert_eq!(rows[0]["columns"].as_array().unwrap().len(), 2);
    assert_eq!(rows[1]["columns"].as_array().unwrap().len(), 1);
    assert_eq!(
        rows[0]["columns"][0]["elements"][0]["text"]["content"],
        "Claude Code"
    );
    assert_eq!(
        rows[0]["columns"][1]["elements"][0]["text"]["content"],
        "Codex"
    );
    assert_eq!(
        rows[1]["columns"][0]["elements"][0]["text"]["content"],
        "OpenCode"
    );
}

#[test]
fn step2_card_renders_model_effort_and_confirm_back_cancel() {
    let models = vec![
        button(
            "跟随默认",
            "new_session:select_model:ns1:__default__",
            true,
            false,
        ),
        button(
            "Sonnet",
            "new_session:select_model:ns1:claude-sonnet-5",
            false,
            false,
        ),
    ];
    let efforts = vec![
        button(
            "跟随默认",
            "new_session:select_effort:ns1:__default__",
            true,
            false,
        ),
        button("High", "new_session:select_effort:ns1:high", false, false),
    ];
    let card = new_session_step2_card(&NewSessionStep2CardInput {
        locale: larkline_i18n::Localizer::zh(),
        scope: "oc_1",
        operator: "ou_1",
        request_id: "ns1",
        summary: "**摘要**：repo · Claude Code",
        models: &models,
        efforts: &efforts,
        confirm_action: "new_session:confirm:ns1",
        confirm_token: "tok-confirm",
        back_action: "new_session:back:ns1",
        back_token: "tok-back",
        cancel_action: "new_session:cancel:ns1",
        cancel_token: "tok-cancel",
        error: None,
    });
    let text = serde_json::to_string(&card).unwrap();
    assert_eq!(card["schema"], "2.0");
    assert!(text.contains("new_session:confirm:ns1"), "{text}");
    assert!(text.contains("new_session:back:ns1"), "{text}");
    assert!(text.contains("new_session:cancel:ns1"), "{text}");
    assert!(text.contains("tok-confirm"), "{text}");
    assert!(text.contains("tok-back"), "{text}");
    assert!(text.contains("tok-cancel"), "{text}");
    assert!(text.contains("claude-sonnet-5"), "{text}");
    assert_eq!(
        elements(&card)
            .iter()
            .filter(|element| element["tag"] == "button")
            .count(),
        7
    );
}

#[test]
fn error_created_welcome_and_cancelled_cards_have_expected_fields() {
    let error = new_session_error_card(&NewSessionErrorCardInput {
        locale: larkline_i18n::Localizer::zh(),
        scope: "oc_1",
        operator: "ou_1",
        request_id: "ns1",
        error: "缺少 im:chat 权限",
        retry_action: "new_session:retry:ns1",
        retry_token: "tok-retry",
        back_action: "new_session:back:ns1",
        back_token: "tok-back",
        cancel_action: "new_session:cancel:ns1",
        cancel_token: "tok-cancel",
    });
    let text = serde_json::to_string(&error).unwrap();
    assert_eq!(error["schema"], "2.0");
    assert!(text.contains("new_session:retry:ns1"), "{text}");
    assert!(text.contains("缺少 im:chat 权限"), "{text}");
    assert!(text.contains("__bridge_cb"), "{text}");

    let summary = NewSessionSummaryCardInput {
        locale: larkline_i18n::Localizer::zh(),
        group_name: "repo-claude",
        chat_id: "oc_new",
        project: "repo",
        cwd: "/work/repo",
        agent: "Claude Code",
        model: "默认",
        effort: "High",
    };
    let created = new_session_created_card(&summary);
    let created_text = serde_json::to_string(&created).unwrap();
    assert!(created_text.contains("oc_new"), "{created_text}");
    assert!(created_text.contains("repo-claude"), "{created_text}");
    let committed_error = new_session_committed_error_card(
        &summary,
        "群聊「repo-claude」已创建（群 ID：oc_new），但保存会话设置失败：写入工作目录失败。",
    );
    let committed_text = serde_json::to_string(&committed_error).unwrap();
    assert_eq!(committed_error["schema"], "2.0");
    assert!(committed_text.contains("群聊已创建"), "{committed_text}");
    assert!(committed_text.contains("oc_new"), "{committed_text}");
    assert!(committed_text.contains("保存失败"), "{committed_text}");
    assert!(committed_text.contains("不可重试创建"), "{committed_text}");
    assert!(!committed_text.contains("__bridge_cb"), "{committed_text}");
    assert!(
        !committed_text.contains("未写入任何会话设置"),
        "{committed_text}"
    );
    let welcome = new_session_welcome_card(&summary);
    let welcome_text = serde_json::to_string(&welcome).unwrap();
    assert!(welcome_text.contains("欢迎使用新会话"), "{welcome_text}");
    assert!(welcome_text.contains("/session show"), "{welcome_text}");
    let cancelled = new_session_cancelled_card(larkline_i18n::Localizer::zh(), "向导已取消。");
    assert_eq!(cancelled["schema"], "2.0");
    assert!(
        serde_json::to_string(&cancelled)
            .unwrap()
            .contains("已取消")
    );
}

#[test]
fn new_session_and_interaction_cards_mask_email_addresses() {
    let summary = NewSessionSummaryCardInput {
        locale: larkline_i18n::Localizer::zh(),
        group_name: "ops",
        chat_id: "oc_new",
        project: "alice@example.com",
        cwd: "/work/repo",
        agent: "Claude Code",
        model: "默认",
        effort: "High",
    };
    let text = serde_json::to_string(&new_session_created_card(&summary)).unwrap();
    assert!(!text.contains("alice@example.com"), "{text}");
    assert!(text.contains("[at]example.com"), "{text}");

    let card = permission_decided_card(
        larkline_i18n::Localizer::zh(),
        "title",
        "mail bob@example.org",
    );
    assert!(
        !serde_json::to_string(&card)
            .unwrap()
            .contains("bob@example.org")
    );
}

#[test]
fn panel_card_renders_markdown_and_callback_buttons() {
    use larkline_contract::presentation::cards::PanelCardButton;
    let buttons = vec![PanelCardButton::new(
        "取消任务",
        json!({
            "__bridge_cb": true,
            "action": "task_cancel",
            "scope": "oc_1",
            "token": "tok",
            "group_id": "task-1",
        }),
        "danger",
    )];
    let card = panel_card(&PanelCardInput {
        locale: larkline_i18n::Localizer::zh(),
        title: "任务进度",
        markdown: "**task-1** · running",
        buttons: &buttons,
    });
    let elements = elements(&card);
    assert_eq!(elements[0]["tag"], "markdown");
    assert_eq!(elements[0]["content"], "**task-1** · running");
    assert_eq!(elements[1]["tag"], "button");
    assert_eq!(elements[1]["type"], "danger");
    assert_eq!(
        elements[1]["behaviors"][0]["value"]["action"],
        "task_cancel"
    );
}

#[test]
fn help_card_renders_collapsible_sections_and_concise_entries() {
    use larkline_contract::presentation::cards::{HelpCardEntry, HelpCardInput, HelpCardSection};

    let input = HelpCardInput {
        locale: larkline_i18n::Localizer::zh(),
        title: "Larkline 命令帮助".into(),
        subtitle: "点击分类展开或收起。".into(),
        sections: vec![
            HelpCardSection {
                title: "常用".into(),
                icon: "list_outlined".into(),
                expanded: true,
                entries: vec![HelpCardEntry {
                    command: "/new".into(),
                    usage: "[群名]".into(),
                    description: "新建会话；无参数打开创建向导".into(),
                }],
            },
            HelpCardSection {
                title: "代码开发".into(),
                icon: "code_outlined".into(),
                expanded: false,
                entries: vec![HelpCardEntry {
                    command: "/diff".into(),
                    usage: "".into(),
                    description: "查看当前 Git diff 摘要".into(),
                }],
            },
        ],
        notes: vec!["OpenCode 登录请在终端执行 `opencode auth login`。".into()],
    };

    let card = help_card(&input);
    assert_eq!(card["schema"], "2.0");
    assert_eq!(card["header"]["title"]["content"], "Larkline 命令帮助");
    assert_eq!(card["header"]["icon"]["token"], "helpdesk_outlined");
    let els = elements(&card);
    assert_eq!(els[0]["tag"], "markdown");
    assert!(els[0]["content"].as_str().unwrap().contains("点击分类"));
    assert_eq!(els[1]["tag"], "collapsible_panel");
    assert_eq!(els[1]["expanded"], true);
    assert_eq!(els[1]["header"]["title"]["content"], "常用");
    assert_eq!(els[1]["header"]["icon"]["token"], "list_outlined");
    let common = els[1]["elements"][0]["content"].as_str().unwrap();
    assert!(
        common.contains("**`/new`** `[群名]` — 新建会话"),
        "{common}"
    );
    assert_eq!(els[2]["tag"], "collapsible_panel");
    assert_eq!(els[2]["expanded"], false);
    assert_eq!(els[2]["header"]["title"]["content"], "代码开发");
    assert_eq!(els[2]["header"]["icon"]["token"], "code_outlined");
    assert_eq!(els[2]["header"]["icon"]["color"], "green");
    let dev = els[2]["elements"][0]["content"].as_str().unwrap();
    assert!(
        dev.contains("**`/diff`** — 查看当前 Git diff 摘要"),
        "{dev}"
    );
    let notes = els[3]["content"].as_str().unwrap();
    assert!(notes.contains("opencode auth login"), "{notes}");
    assert_eq!(els[3]["text_size"], "notation");
    let text = serde_json::to_string(&card).unwrap();
    assert!(!text.contains("\"tag\":\"note\""), "{text}");
}

#[test]
fn command_card_formats_command_header_and_bullet_lists() {
    use larkline_contract::presentation::cards::CommandCardInput;

    let card = command_card(&CommandCardInput {
        locale: larkline_i18n::Localizer::zh(),
        command: "/status",
        title: "当前状态",
        body: "profile: test\nagent: Claude Code\ncwd: /work\n当前没有正在运行的任务。",
        icon_token: "command_outlined",
    });
    let els = elements(&card);
    assert_eq!(els[0]["tag"], "markdown");
    assert_eq!(els[0]["text_size"], "notation");
    assert!(els[0]["content"].as_str().unwrap().contains("/status"));
    assert_eq!(els[1]["tag"], "markdown");
    let body = els[1]["content"].as_str().unwrap();
    assert!(body.contains("- profile: test"), "{body}");
    assert!(body.contains("- agent: Claude Code"), "{body}");
    assert!(body.contains("- cwd: /work"), "{body}");
    assert!(body.contains("当前没有正在运行的任务。"), "{body}");
    assert_eq!(card["config"]["summary"]["content"], "当前状态");
    assert_eq!(card["header"]["title"]["content"], "当前状态");
    assert_eq!(card["header"]["icon"]["token"], "command_outlined");

    let short = command_card(&CommandCardInput {
        locale: larkline_i18n::Localizer::zh(),
        command: "/stop",
        title: "停止任务",
        body: "已停止当前任务。",
        icon_token: "command_outlined",
    });
    assert_eq!(
        elements(&short)[1]["content"],
        "已停止当前任务。",
        "single-line replies should stay concise"
    );
}

#[test]
fn long_command_cards_split_into_sequential_cards() {
    use larkline_contract::presentation::CARD_MAX_BYTES;
    use larkline_contract::presentation::cards::CommandCardInput;

    let body = (0..5000)
        .map(|index| format!("line-{index:04} {}", "x".repeat(40)))
        .collect::<Vec<_>>()
        .join("\n");
    let cards = command_cards(&CommandCardInput {
        locale: larkline_i18n::Localizer::zh(),
        command: "/long",
        title: "长输出",
        body: &body,
        icon_token: "command_outlined",
    });
    assert!(cards.len() >= 5, "expected 5+ continuation cards");
    let mut combined = String::new();
    for card in &cards {
        let text = serde_json::to_string(card).unwrap();
        assert!(text.len() <= CARD_MAX_BYTES, "{} bytes", text.len());
        assert!(!text.contains("内容过长"), "{text}");
        for element in elements(card) {
            if element["tag"] == "markdown"
                && element.get("text_size").is_none()
                && let Some(content) = element["content"].as_str()
            {
                combined.push_str(content);
            }
        }
    }
    for index in [0, 1000, 2500, 4000, 4999] {
        assert!(
            combined.contains(&format!("line-{index:04}")),
            "missing line {index}"
        );
    }
}

#[test]
fn undo_command_card_uses_standard_icon_without_emoji_title() {
    let title = larkline_i18n::Localizer::zh().t("commands.card_title.undo", &[]);
    let card = command_card(&CommandCardInput {
        locale: larkline_i18n::Localizer::zh(),
        command: "/undo",
        title: &title,
        body: "已撤销最近操作。",
        icon_token: "undo_outlined",
    });
    assert_eq!(card["config"]["summary"]["content"], "撤销");
    assert_eq!(card["header"]["title"]["content"], "撤销");
    assert_eq!(card["header"]["icon"]["tag"], "standard_icon");
    assert_eq!(card["header"]["icon"]["token"], "undo_outlined");
    let text = serde_json::to_string(&card).unwrap();
    assert!(!text.contains("↩"), "{text}");
    assert!(!text.contains("️"), "{text}");
}

#[test]
fn english_permission_question_and_wizard_labels_are_localized() {
    use larkline_i18n::Localizer;

    let options = permission_options();
    let permission = permission_card(&PermissionCardInput {
        locale: Localizer::en(),
        scope: "oc_chat",
        operator: "ou_1",
        run_id: 7,
        request_id: "req-1",
        tool_title: "Run command",
        tool_kind: Some("execute"),
        preview: "echo hi",
        context: Some("Claude Code · /work/repo"),
        options: &options,
        timeout_minutes: 5,
    });
    let text = serde_json::to_string(&permission).unwrap();
    assert!(text.contains("Permission required"), "{text}");
    assert!(text.contains("Tool type"), "{text}");
    assert!(text.contains("Allow once"), "{text}");
    assert!(text.contains("Always deny"), "{text}");
    assert!(text.contains("Waiting for approval"), "{text}");

    let questions = vec![UserQuestion {
        id: "q0".into(),
        header: Some("Choice".into()),
        question: "Pick one".into(),
        options: vec![QuestionOption {
            label: "Alpha".into(),
            description: Some("first".into()),
        }],
        multi_select: false,
        is_other: false,
        is_secret: false,
    }];
    let actions = vec![vec![(
        "answer:req-1:0:0:ou_1:7".to_string(),
        "tok".to_string(),
    )]];
    let selected = vec![vec![0usize]];
    let mut input = question_input_fixture(&questions, &selected, &actions);
    input.locale = Localizer::en();
    let question = question_card(&input);
    let text = serde_json::to_string(&question).unwrap();
    assert!(text.contains("Submit answer"), "{text}");
    assert!(text.contains("Waiting for your"), "{text}");
}

#[test]
fn english_session_wizard_buttons_and_summary_are_localized() {
    use larkline_i18n::Localizer;
    let agents = vec![button(
        "Claude Code",
        "new_session:select_agent:ns1:claude",
        true,
        false,
    )];
    let step1 = new_session_step1_card(&NewSessionStep1CardInput {
        locale: Localizer::en(),
        scope: "oc_1",
        operator: "ou_1",
        request_id: "ns1",
        group_name: "",
        group_name_placeholder: "repo-claude",
        selected_project: Some("repo"),
        selected_cwd: Some("/work/repo"),
        projects: &[],
        agents: &agents,
        next_action: "new_session:next:ns1",
        next_token: "tok-next",
        cancel_action: "new_session:cancel:ns1",
        cancel_token: "tok-cancel",
        error: None,
    });
    let text = serde_json::to_string(&step1).unwrap();
    assert!(text.contains("New session · Step 1"), "{text}");
    assert!(text.contains("Next →"), "{text}");
    assert!(text.contains("Cancel"), "{text}");
    assert!(!text.contains("取消"), "{text}");

    let summary = NewSessionSummaryCardInput {
        locale: Localizer::en(),
        group_name: "repo-claude",
        chat_id: "oc_new",
        project: "repo",
        cwd: "/work/repo",
        agent: "Claude Code",
        model: "default",
        effort: "High",
    };
    let welcome = new_session_welcome_card(&summary);
    let text = serde_json::to_string(&welcome).unwrap();
    assert!(text.contains("Welcome to the new session"), "{text}");
    assert!(text.contains("Group name"), "{text}");
    assert!(!text.contains("群名"), "{text}");
}
